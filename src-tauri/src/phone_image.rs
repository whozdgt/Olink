//! Phone clipboard images and ColorOS MaterialFlow screenshot previews.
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

pub fn material(value: &serde_json::Value) {
    // fileuri is an Android content URI. Never open a path or URL from the wire.
    if !crate::settings::get().share_clipboard { return; }
    if let Some(bytes) = preview(value) {
        receive(bytes, true);
    } else {
        tracing::debug!("MaterialFlow did not include a supported image preview");
    }
}

fn copy(bytes: &[u8]) -> anyhow::Result<()> {
    let mime = clipboard::image_type(bytes).ok_or_else(|| anyhow::anyhow!("unsupported image"))?;
    pcclip::note_clip(bytes);
    clipboard::write_bytes(&clipboard::detect(), mime, bytes).map_err(anyhow::Error::msg)?;
    Ok(())
}

pub fn receive(bytes: Vec<u8>, is_preview: bool) {
    if !crate::settings::get().share_clipboard || bytes.len() > clipboard::MAX_CLIP { return; }
    if !is_preview {
        let image = bytes.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = copy(&image) { tracing::warn!("Image clipboard: {e}"); }
        });
    }
    notify(bytes, is_preview);
}

pub fn received_file(path: &Path) -> bool {
    if !crate::settings::get().share_clipboard || !crate::settings::get().desktop_notifications { return false; }
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let mut header = [0; 12];
    if file.read_exact(&mut header).is_err() || clipboard::image_type(&header).is_none() { return false; }
    let mut data = header.to_vec();
    if file.take(clipboard::MAX_CLIP as u64).read_to_end(&mut data).is_err() || data.len() > clipboard::MAX_CLIP {
        return false;
    }
    notify(data, false);
    true
}

fn notify(bytes: Vec<u8>, is_preview: bool) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LATEST: AtomicU64 = AtomicU64::new(0);
    if !crate::settings::get().desktop_notifications || std::env::var("OPLUS_NOTIFY").as_deref() == Ok("0") { return; }
    let generation = LATEST.fetch_add(1, Ordering::Relaxed) + 1;
    tokio::spawn(async move {
        let title = if is_preview { "notify.preview" } else { "notify.image" };
        let mut cmd = tokio::process::Command::new("notify-send");
        cmd.args(["--app-name=Olink", "--icon=olink", "--expire-time=20000"])
            .arg(format!("--action=copy={}", crate::i18n::t("notify.copy", &[])))
            .arg(format!("--action=open={}", crate::i18n::t("notify.open", &[])))
            .arg("--").arg(crate::i18n::t(title, &[])).arg(crate::i18n::t("notify.copy_open", &[]))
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
    fn preview_ignores_paths_and_non_images() {
        assert!(preview(&serde_json::json!({"fileuri":"file:///etc/passwd","thumbnail":"YWJj"})).is_none());
        let value = serde_json::json!({"thumbnail":"data:image/png;base64,iVBORw0KGgo="});
        assert_eq!(preview(&value).unwrap(), b"\x89PNG\r\n\x1a\n");
    }
}
