//! Pictures from the phone: screenshots go onto the desktop clipboard
//! (`scp::phonefile` fetches them), others are offered in a notification.
//!
//! ColorOS announces new screenshots and photos on the DataBus (`MaterialFlow`)
//! with a tiny preview. A picture *copied* on the phone isn't sent to a PC.
use crate::scp::phonefile::{self, Outcome, Wanted};
use crate::{clipboard, scp::pcclip};
use base64::Engine;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Stdio;

fn preview(value: &serde_json::Value) -> Option<Vec<u8>> {
    let raw = value["thumbnail"].as_str()?;
    let raw = raw.split_once(";base64,").map_or(raw, |(_, data)| data);
    if raw.len() > 256 * 1024 { return None; }
    let encoded: String = raw.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).ok()?;
    clipboard::image_type(&bytes)?;
    Some(bytes)
}

/// A `MaterialFlow` message: the screenshot to fetch, if it's one. Other
/// pictures (new photos) only get the preview notification.
pub fn material(value: &serde_json::Value) -> Option<Wanted> {
    let settings = crate::settings::get();
    if !settings.share_clipboard { return None; }
    if settings.copy_screenshots {
        if let Some(wanted) = screenshot(value) { return Some(wanted); }
    }
    show_preview(preview(value));
    None
}

fn show_preview(bytes: Option<Vec<u8>>) {
    match bytes {
        Some(bytes) => receive(bytes, true),
        None => tracing::debug!("MaterialFlow did not include a supported image preview"),
    }
}

/// The path is only ever sent back to the phone, never opened here.
fn screenshot(value: &serde_json::Value) -> Option<Wanted> {
    let path = value["fileuri"].as_str()?;
    let size = value["filesize"].as_u64()?;
    let ok = value["type"] == 0 && path.starts_with('/') && path.contains("/Screenshots/") && path.len() < 1024;
    (ok && (1..=phonefile::MAX_SIZE).contains(&size)).then(|| Wanted { path: path.to_string(), size, preview: preview(value) })
}

/// A screenshot came (or didn't: then its preview is better than nothing).
pub fn fetched(outcome: Outcome) {
    let settings = crate::settings::get();
    if !settings.share_clipboard || !settings.copy_screenshots { return; }
    match outcome {
        Ok(bytes) => {
            println!("  ★ screenshot received ({} bytes)", bytes.len());
            tokio::spawn(async move {
                let image = bytes.clone();
                match tokio::task::spawn_blocking(move || copy(&image)).await {
                    Ok(Ok(())) => {
                        println!("  ★ screenshot copied to the Linux clipboard");
                        notify(bytes, Kind::Copied);
                    }
                    Ok(Err(e)) => {
                        println!("  ! could not copy the screenshot: {e:#}");
                        notify(bytes, Kind::Image);
                    }
                    Err(e) => println!("  ! could not copy the screenshot: {e}"),
                }
            });
        }
        Err((wanted, why)) => {
            println!("  ! could not fetch the screenshot: {why}");
            show_preview(wanted.preview);
        }
    }
}

/// As PNG, which is all many Linux apps can paste. None if it can't be read.
fn to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    use gtk::gdk_pixbuf::{prelude::*, PixbufLoader};
    let loader = PixbufLoader::new();
    let written = loader.write(bytes);
    // Always closed: dropping an open loader makes it complain.
    let closed = loader.close();
    written.ok()?;
    closed.ok()?;
    loader.pixbuf()?.save_to_bufferv("png", &[("compression", "3")]).ok()
}

fn copy(bytes: &[u8]) -> anyhow::Result<()> {
    let mime = clipboard::image_type(bytes).ok_or_else(|| anyhow::anyhow!("unsupported image"))?;
    let png = if mime == "image/png" { None } else { to_png(bytes) };
    let (mime, bytes) = png.as_deref().map_or((mime, bytes), |p| ("image/png", p));
    pcclip::note_clip(bytes);
    clipboard::write_bytes(&clipboard::detect(), mime, bytes).map_err(anyhow::Error::msg)?;
    Ok(())
}

/// What a picture's notification says.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Preview,
    Image,
    /// A screenshot, already on the clipboard.
    Copied,
    /// A picture sent from the phone, already on the clipboard.
    Sent,
}

pub fn receive(bytes: Vec<u8>, is_preview: bool) {
    if !crate::settings::get().share_clipboard || bytes.len() > clipboard::MAX_CLIP { return; }
    if !is_preview {
        let image = bytes.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = copy(&image) { tracing::warn!("Image clipboard: {e}"); }
        });
    }
    notify(bytes, if is_preview { Kind::Preview } else { Kind::Image });
}

/// A single file arrived from the phone. A picture goes on the clipboard
/// (if that's on) and gets its own notification: true when that notification
/// replaces the plain "file received" one.
pub fn received_file(path: &Path) -> bool {
    let settings = crate::settings::get();
    let copy_it = settings.copy_received_pictures;
    if !settings.share_clipboard || !(copy_it || settings.desktop_notifications) { return false; }
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let mut header = [0; 12];
    if file.read_exact(&mut header).is_err() || clipboard::image_type(&header).is_none() { return false; }
    let mut data = header.to_vec();
    if file.take(clipboard::MAX_CLIP as u64).read_to_end(&mut data).is_err() || data.len() > clipboard::MAX_CLIP {
        return false;
    }
    if !copy_it {
        notify(data, Kind::Image);
        return settings.desktop_notifications;
    }
    tokio::spawn(async move {
        let image = data.clone();
        match tokio::task::spawn_blocking(move || copy(&image)).await {
            Ok(Ok(())) => {
                println!("  ★ received picture copied to the Linux clipboard");
                notify(data, Kind::Sent);
            }
            Ok(Err(e)) => {
                println!("  ! could not copy the received picture: {e:#}");
                notify(data, Kind::Image);
            }
            Err(e) => println!("  ! could not copy the received picture: {e}"),
        }
    });
    settings.desktop_notifications
}

fn notify(bytes: Vec<u8>, kind: Kind) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LATEST: AtomicU64 = AtomicU64::new(0);
    if !crate::settings::get().desktop_notifications || std::env::var("OPLUS_NOTIFY").as_deref() == Ok("0") { return; }
    let generation = LATEST.fetch_add(1, Ordering::Relaxed) + 1;
    tokio::spawn(async move {
        let (title, body) = match kind {
            Kind::Preview => ("notify.preview", "notify.copy_open"),
            Kind::Image => ("notify.image", "notify.copy_open"),
            Kind::Copied => ("notify.screenshot", "notify.screenshot_body"),
            Kind::Sent => ("notify.picture", "notify.picture_body"),
        };
        let mut cmd = tokio::process::Command::new("notify-send");
        cmd.args(["--app-name=Olink", "--icon=olink", "--expire-time=20000"]);
        if matches!(kind, Kind::Preview | Kind::Image) {
            cmd.arg(format!("--action=copy={}", crate::i18n::t("notify.copy", &[])));
        }
        cmd.arg(format!("--action=open={}", crate::i18n::t("notify.open", &[])))
            .arg("--").arg(crate::i18n::t(title, &[])).arg(crate::i18n::t(body, &[]))
            .stdin(Stdio::null()).kill_on_drop(true);
        let Ok(Ok(out)) = tokio::time::timeout(std::time::Duration::from_secs(60), cmd.output()).await else { return };
        if !out.status.success() || !crate::settings::get().share_clipboard { return; }
        let action = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if action.is_empty() { return; }
        tracing::debug!("Phone image action for notification {generation}");
        tokio::task::spawn_blocking(move || {
            let result = match action.as_str() {
                "copy" => copy(&bytes),
                "open" => open(&bytes),
                _ => return,
            };
            if let Err(e) = result { tracing::warn!("Phone image action failed: {e}"); }
        });
    });
}

fn open(bytes: &[u8]) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let ext = match clipboard::image_type(bytes) {
        Some("image/png") => "png",
        Some("image/jpeg") => "jpg",
        Some("image/webp") => "webp",
        _ => anyhow::bail!("unknown image type"),
    };
    let path = crate::util::private_dir()?.join(format!("phone-{}.{}", uuid::Uuid::new_v4(), ext));
    let mut file = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&path)?;
    file.write_all(bytes)?;
    drop(file);
    std::process::Command::new("xdg-open").arg(&path).status()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn screenshots_are_fetched_and_photos_are_not() {
        let msg = |kind: u8, path: &str, size: u64| serde_json::json!({"type": kind, "filename": "a.jpg", "filesize": size, "fileuri": path, "thumbnail": ""});
        let shot = "/sdcard/Pictures/Screenshots/Screenshot_1.jpg";
        assert_eq!(screenshot(&msg(0, shot, 206735)), Some(Wanted { path: shot.into(), size: 206735, preview: None }));
        assert!(screenshot(&msg(0, "/sdcard/DCIM/Camera/IMG.jpg", 5)).is_none(), "a photo");
        assert!(screenshot(&msg(1, "/sdcard/Movies/Screenshots/rec.mp4", 5)).is_none(), "a recording");
        assert!(screenshot(&msg(0, shot, 0)).is_none() && screenshot(&msg(0, shot, u64::MAX)).is_none());
    }

    #[test]
    fn pictures_become_png() {
        let bmp = [
            b"BM".as_slice(), &58u32.to_le_bytes(), &[0; 4], &54u32.to_le_bytes(), &40u32.to_le_bytes(), &1u32.to_le_bytes(),
            &1u32.to_le_bytes(), &1u16.to_le_bytes(), &24u16.to_le_bytes(), &[0; 24], &[10, 20, 30, 0],
        ].concat();
        assert_eq!(clipboard::image_type(&to_png(&bmp).unwrap()), Some("image/png"));
        assert!(to_png(b"not a picture").is_none());
    }

    #[test]
    fn preview_ignores_paths_and_non_images() {
        assert!(preview(&serde_json::json!({"fileuri":"file:///etc/passwd","thumbnail":"YWJj"})).is_none());
        let value = serde_json::json!({"thumbnail":"data:image/png;base64,iVBORw0KGgo="});
        assert_eq!(preview(&value).unwrap(), b"\x89PNG\r\n\x1a\n");
    }
}
