//! PC → phone clipboard: the PC plays the role the phone plays for phone → PC.
//!
//! 1. Follow the desktop clipboard (see [`crate::clipboard`]), ignoring text
//!    we just received from the phone.
//! 2. Learn the phone's `app:clipboardservice` *provider* agent via CapEx.
//! 3. Tell the phone via the CastMaterial relay (`IcdfStatus=Init`); it answers
//!    `IcdfStatus=Ready` on `Oplus_PcConnect` (we also proceed after a timeout).
//! 4. Open a service connection (session 1, type 1) to that agent for channels
//!    104/110, then on the 104 session act as the ICDF/gRPC *client*:
//!    config(15) → head(7, "ClipBoardService/copyToClip") → data(8, ClipData) → half-close(9).
//!    The phone (ClipBoardServiceImpl) answers data(2, Result) + close(3) and
//!    puts `ClipData.data` (feature 0 = UTF-8 text) on its clipboard.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use super::icdf;
use sha2::{Digest, Sha256};
use crate::clipboard::{self, Tool, Unwatchable, Watch};

pub const METHOD: &str = "ClipBoardService/copyToClip";
pub const PROFILE: &str = "app:clipboardservice";

// Keep a fingerprint only, never a copy of the user's clipboard.
static LAST_CLIP: Mutex<Option<[u8; 32]>> = Mutex::new(None);

pub fn note_clip(bytes: &[u8]) -> bool {
    let hash: [u8; 32] = Sha256::digest(bytes).into();
    LAST_CLIP.lock().unwrap_or_else(|p| p.into_inner()).replace(hash) != Some(hash)
}

pub async fn receive_text(text: String) {
    if text.is_empty() || !crate::settings::get().share_clipboard { return; }
    note_clip(text.as_bytes());
    if !matches!(tokio::task::spawn_blocking(move || clipboard::write(&clipboard::detect(), &text)).await, Ok(Ok(_))) {
        warn_no_tool();
    }
}

/// The phone advertises two generations of clipboard support on DataBus.
pub fn activation() -> [String; 3] {
    std::array::from_fn(|index| {
        let version = ["1200", "1000", "1200"][index];
        let value = serde_json::json!({"crossdeviceClipboardVersion": version, "source":"windows", "state":1});
        let mut msg = serde_json::json!({"key":"clipboard_state_first_time", "value":value.to_string()});
        if index == 2 {
            msg["key"] = "clipboard_state_active".into();
            msg["type"] = 20.into();
        }
        msg.to_string()
    })
}

pub fn text_message(text: &str) -> String {
    let value = serde_json::json!({
        "data":{"text":{"content":text,"encoding":"UTF-8"},"image":null,"files":null,"html":null,"htmlData":null},
        "source":"windows","crossdeviceClipboardVersion":"1000"
    });
    serde_json::json!({"key":"clipboard_data","value":value.to_string()}).to_string()
}

/// How often to look at the clipboard where changes can't be watched.
const POLL: Duration = Duration::from_millis(700);

/// Watch the desktop clipboard while a phone is connected; send new text
/// (not from the phone) on `tx`. Skipped: passwords from password managers,
/// and everything while clipboard sharing is off in the settings.
///
/// Event-driven where the compositor allows it (`wl-paste --watch`, so we
/// wake only when something is copied), else polling through xclip (GNOME,
/// KDE Plasma 6.5+, X11). With neither, the user is told once instead of
/// it failing silently. Ends, and stops any helper, when the phone
/// disconnects (`tx` closes).
pub fn spawn_watcher(tx: tokio::sync::mpsc::Sender<Vec<u8>>) {
    tokio::spawn(async move {
        let tools = tokio::task::spawn_blocking(clipboard::detect).await.unwrap_or_default();
        match clipboard::watch(&tools).await {
            Ok(Watch::Events { child, mut lines, tool }) => {
                println!("  watching the clipboard ({})", tool.name());
                note_current(&tool).await; // don't send whatever was there before we connected
                loop {
                    tokio::select! {
                        line = lines.next_line() => match line {
                            Ok(Some(_)) => {
                                if !check_clipboard(&tx, &tool).await {
                                    return;
                                }
                            }
                            _ => break, // wl-paste stopped (compositor restarted?)
                        },
                        _ = tx.closed() => return, // phone gone: `child` is dropped and killed
                    }
                }
                drop(child);
                match tools.iter().find(|t| matches!(t, Tool::Xclip(_))) {
                    Some(xclip) => {
                        println!("  wl-paste --watch stopped; polling the clipboard with xclip instead");
                        poll(&tx, xclip).await;
                    }
                    None => println!("  ! wl-paste --watch stopped; no longer sending what you copy"),
                }
            }
            Ok(Watch::Poll(tool)) => {
                println!("  polling the clipboard ({})", tool.name());
                note_current(&tool).await;
                poll(&tx, &tool).await;
            }
            Err(Unwatchable::NoTool) => {
                println!("  ! no clipboard tool for this session (install wl-clipboard and xclip); not sending what you copy");
                warn_no_tool();
            }
            Err(Unwatchable::NeedsXclip(why)) => {
                println!("  ! can't watch the clipboard ({why}); install xclip to send what you copy");
                warn_needs_xclip();
            }
        }
    });
}

/// Check the clipboard every [`POLL`] until the phone disconnects.
async fn poll(tx: &tokio::sync::mpsc::Sender<Vec<u8>>, tool: &Tool) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(POLL) => {}
            _ = tx.closed() => return,
        }
        if !check_clipboard(tx, tool).await {
            return;
        }
    }
}

/// The clipboard's text, read off the async threads.
async fn read_with(tool: &Tool) -> Option<Vec<u8>> {
    let tool = tool.clone();
    tokio::task::spawn_blocking(move || clipboard::read_clip(&tool)).await.ok().flatten()
}

/// Remember what's on the clipboard now, without sending it.
async fn note_current(tool: &Tool) {
    if let Some(cur) = read_with(tool).await {
        note_clip(&cur);
    }
}

/// Read the clipboard and send it if it's new and may go to the phone.
/// Returns false once the phone connection is gone.
async fn check_clipboard(tx: &tokio::sync::mpsc::Sender<Vec<u8>>, tool: &Tool) -> bool {
    let Some(cur) = read_with(tool).await else { return true };
    let changed = note_clip(&cur);
    // Noted above either way, so turning sharing back on later doesn't send
    // what was copied while it was off.
    if !changed || !crate::settings::get().share_clipboard {
        return true;
    }
    let t = tool.clone();
    if tokio::task::spawn_blocking(move || clipboard::is_secret(&t)).await.unwrap_or(true) {
        println!("  (clipboard holds a password-manager secret; not sent to the phone)");
        return true;
    }
    tx.send(cur).await.is_ok()
}

static WARNED_NO_TOOL: AtomicBool = AtomicBool::new(false);
static WARNED_NEEDS_XCLIP: AtomicBool = AtomicBool::new(false);

/// Tell the user (once per run) that no clipboard tool works, so clipboard
/// sharing doesn't just silently do nothing.
pub fn warn_no_tool() {
    warn_once(&WARNED_NO_TOOL, "notify.clip_tools", "notify.clip_tools_body");
}

/// Tell the user (once per run) that this desktop needs xclip for what they
/// copy to reach the phone.
fn warn_needs_xclip() {
    warn_once(&WARNED_NEEDS_XCLIP, "notify.clip_watch", "notify.clip_watch_body");
}

fn warn_once(flag: &AtomicBool, summary: &str, body: &str) {
    if !crate::settings::get().share_clipboard || flag.swap(true, Ordering::Relaxed) {
        return;
    }
    crate::util::desktop_notify(&crate::i18n::t(summary, &[]), &crate::i18n::t(body, &[]));
}

/// CapEx query for specific profiles (type 1, queryType 3, u32 0, count, "id;"...).
pub fn capex_query_for(profiles: &[&str]) -> Vec<u8> {
    super::epi::capex_sync_query(profiles)
}

/// Parse a CapEx response body: (appName, agentId, profileId, role) for each agent.
pub fn parse_capex_response(b: &[u8]) -> Vec<(String, u16, String, u8)> {
    let mut out = vec![];
    if b.len() < 4 || b[0] != 2 {
        return out;
    }
    let mut i = 2 + if b[1] == 2 || b[1] == 3 { 4 } else { 0 };
    let rd16 = |i: usize| b.get(i..i + 2).map(|x| u16::from_be_bytes([x[0], x[1]]));
    let rdstr = |i: &mut usize| -> Option<String> {
        let end = b.get(*i..)?.iter().position(|&c| c == b';')? + *i;
        let s = String::from_utf8_lossy(&b[*i..end]).to_string();
        *i = end + 1;
        Some(s)
    };
    let Some(n) = rd16(i) else { return out };
    i += 2;
    for _ in 0..n {
        let Some(app) = rdstr(&mut i) else { return out };
        let Some(_app2) = rdstr(&mut i) else { return out };
        let Some(na) = rd16(i) else { return out };
        i += 2;
        for _ in 0..na {
            let Some(agent) = rd16(i) else { return out };
            i += 2;
            if b.get(i) == Some(&b'=') {
                // compact 17-byte profile form; not expected from phones
                return out;
            }
            let Some(profile) = rdstr(&mut i) else { return out };
            let role = b.get(i + 2).copied().unwrap_or(0);
            i += 2 + 1 + 2; // version, role, connTimeout
            out.push((app.clone(), agent, profile, role));
        }
    }
    out
}

/// Service connection REQUEST from us (sender view: remote = phone, local = us).
pub fn service_conn_request(phone_agent: u16, our_agent: u16, sessions: &[u16], channels: &[u16]) -> Vec<u8> {
    service_conn_request_for(PROFILE, phone_agent, our_agent, sessions, channels)
}

pub fn service_conn_request_for(profile: &str, phone_agent: u16, our_agent: u16, sessions: &[u16], channels: &[u16]) -> Vec<u8> {
    let mut b = vec![1];
    b.extend_from_slice(&phone_agent.to_be_bytes());
    b.extend_from_slice(&our_agent.to_be_bytes());
    b.extend_from_slice(profile.as_bytes());
    b.push(b';');
    b.extend_from_slice(&(sessions.len() as u16).to_be_bytes());
    for s in sessions {
        b.extend_from_slice(&s.to_be_bytes());
    }
    for c in channels {
        b.extend_from_slice(&c.to_be_bytes());
    }
    // qos (type, class) per channel, as the phone sends for 104/110
    for (k, _) in channels.iter().enumerate() {
        b.extend_from_slice(if k == 0 { &[5, 1] } else { &[4, 1] });
    }
    for _ in channels {
        b.push(0); // payloadType
    }
    b
}

fn lenpref(s: &[u8]) -> Vec<u8> {
    let mut v = (s.len() as u32).to_be_bytes().to_vec();
    v.extend_from_slice(s);
    v
}

/// ICDF rpc-method config (stream 0, cmd 15), like `GrpcClientAdapter` sends.
pub fn icdf_config() -> Vec<u8> {
    icdf_config_for(METHOD)
}

pub fn icdf_config_for(method: &str) -> Vec<u8> {
    let mut p = 1u32.to_be_bytes().to_vec();
    p.extend_from_slice(&lenpref(method.as_bytes()));
    p.extend_from_slice(&1u16.to_be_bytes()); // type
    p.extend_from_slice(&104u16.to_be_bytes()); // channel
    p.extend_from_slice(&2u32.to_be_bytes()); // flags: encrypt
    p.extend_from_slice(&0u32.to_be_bytes());
    icdf::frame(0, icdf::CMD_RPC_CONFIG, &p)
}

/// Stream head (cmd 7): method, metadata (count 0), authority ("").
pub fn icdf_head(stream: u16) -> Vec<u8> {
    icdf_head_for(METHOD, stream)
}

pub fn icdf_head_for(method: &str, stream: u16) -> Vec<u8> {
    let mut p = lenpref(method.as_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    icdf::frame(stream, icdf::CMD_HEAD, &p)
}

/// `ClipData { data = 1; feature = 2; uri_raw_info = 3 }` with plain text.
///
/// `feature` stays 0. 1 doesn't mean "picture": it tells the phone that `data`
/// is a marshalled Android `ClipData` parcel (`ClipBoardServiceManager.
/// processCompleteClipData`), with any pictures left behind as URIs to fetch
/// over `app:clipboardfileservice`. That is how phone and tablet share them;
/// to a PC the phone itself only ever sends text.
pub fn clip_data_proto(text: &[u8]) -> Vec<u8> {
    use prost::Message;
    #[derive(Clone, PartialEq, Message)]
    struct ClipData {
        #[prost(bytes, tag = "1")]
        data: Vec<u8>,
    }
    ClipData { data: text.to_vec() }.encode_to_vec()
}

/// Relay list telling the phone the PC has clipboard data (mirror of its Init).
pub fn clipboard_init_relay(our_id: &str) -> String {
    serde_json::json!([
        {"key": "TaskType", "value": "ACROSS_DEVICE_CLIPBOARD"},
        {"key": "IcdfStatus", "value": "Init"},
        {"key": "RemoteDvd", "value": our_id}
    ])
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capex_response_roundtrip() {
        let agents = super::super::epi::our_agents();
        let r = super::super::epi::capex_response(3, "app.x", "app.x", &agents);
        let got = parse_capex_response(&r);
        assert_eq!(got.len(), agents.len());
        assert_eq!(got[0].1, 4101);
        assert_eq!(got[0].2, "app:clipboardservice");
    }

    #[test]
    fn request_matches_phone_layout() {
        // Same shape as the phone's real request (agents swapped, our sessions).
        let b = service_conn_request(0xb369, 0x1005, &[0x00d4, 0x00b8], &[104, 110]);
        assert_eq!(hex::encode(b), "01b36910056170703a636c6970626f617264736572766963653b000200d400b80068006e050104010000");
    }

    #[test]
    fn clip_proto_long_text() {
        let t = "x".repeat(300);
        let p = clip_data_proto(t.as_bytes());
        let (d, f, _) = icdf::parse_clip_data(&p);
        assert_eq!((d.len(), f), (300, 0));
    }
}
