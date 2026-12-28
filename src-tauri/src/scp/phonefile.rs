//! Fetching one file from the phone by its path, over the phone's
//! `app:fileservice` (com.oplus.linker, `FileServiceImpl.readFile`).
//!
//! Used for screenshots: the phone announces each one on the DataBus
//! (`MaterialFlow`: name, size, path, small preview) and leaves it to the PC to
//! ask for the file. Same machinery as the outgoing clipboard (`pcclip`):
//! CapEx query for the provider → service connection → ICDF config, then per
//! file head("FileService/readFile") → data(FileInfo) → half-close. The phone
//! streams `FileData` (400 KB `buffer` each) and closes.
//!
//! `FileServiceUtils.readFileFormPath` takes the path from `FileInfo.uri` (not
//! `filepath`), and always sends its whole buffer, so the last piece ends in
//! leftovers: the file must be cut at the announced size.
//!
//! The phone's file service accepts the connection either way, but only reads
//! files once its `FileTransferScene` exists (`FileServiceImpl` has no callback
//! before that, so a request just hangs). The PC creates it with a relay list
//! on `Oplus_HeySynergy_PadConnect_CastMaterial` saying it is on the same
//! Wi-Fi ([`ready_relay`]; `FileShareEngineService.initMaterialICDF`), and the
//! phone answers `MaterialFlow_InitIcdf` on `Oplus_PcConnect`. The linker app
//! can restart under a live connection, so this is asked before every file.

use std::collections::HashMap;

use tokio::time::{Duration, Instant};

use super::epi::{self, AppCipher};
use super::icdf::{self, SessionState};
use super::pcclip;

pub const PROFILE: &str = "app:fileservice";
const METHOD: &str = "FileService/readFile";
/// Largest file we ask for (it's kept in memory).
pub const MAX_SIZE: u64 = 32 << 20;
/// Give up when nothing has happened for this long.
const STALL: Duration = Duration::from_secs(15);

/// A file the phone told us about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    pub path: String,
    pub size: u64,
    /// The small preview, for when the file itself can't be had.
    pub preview: Option<Vec<u8>>,
}

struct Receiving {
    stream: u16,
    wanted: Wanted,
    buf: Vec<u8>,
}

/// How a fetch ended: the file, or what was wanted and why it failed.
pub type Outcome = Result<Vec<u8>, (Wanted, String)>;

/// One connection's file fetches, one at a time. A newer request replaces one
/// that is still waiting: only the latest screenshot belongs on the clipboard.
#[derive(Default)]
pub struct PhoneFiles {
    waiting: Option<Wanted>,
    receiving: Option<Receiving>,
    provider: Option<u16>,
    session: Option<u16>,
    accepted: bool,
    configured: bool,
    /// [`ready_relay`] sent, `MaterialFlow_InitIcdf` not yet back.
    asked_ready: bool,
    /// The phone said its file service is ready for the waiting file.
    ready: bool,
    stream: u16,
    pub deadline: Option<Instant>,
}

impl PhoneFiles {
    /// Note a file to fetch. True when the phone must first be sent
    /// [`ready_relay`] (not already asked and still unanswered).
    pub fn want(&mut self, w: Wanted) -> bool {
        self.waiting = Some(w);
        self.deadline = Some(Instant::now() + STALL);
        self.ready = false;
        !std::mem::replace(&mut self.asked_ready, true)
    }

    /// The phone's `MaterialFlow_InitIcdf`: its file service can read files now.
    pub fn phone_ready(&mut self) {
        if std::mem::take(&mut self.asked_ready) {
            self.ready = true;
        }
    }

    /// Why the clock ran out, for the log.
    pub fn stalled(&self) -> &'static str {
        if self.asked_ready { "the phone's file service never got ready" } else { "no answer from the phone" }
    }

    /// Something is waiting, the phone is ready for it and nothing is on its way.
    pub fn can_start(&self) -> bool {
        self.waiting.is_some() && self.ready && self.receiving.is_none()
    }

    pub fn is_session(&self, sid: u16) -> bool {
        self.session == Some(sid)
    }

    /// Note the provider if it's among the phone's agents.
    pub fn note_agents(&mut self, agents: &[(String, u16, String, u8)]) {
        if let Some((_, id, ..)) = agents.iter().find(|(_, _, profile, role)| profile == PROFILE && role & 3 == 0) {
            self.provider = Some(*id);
        }
    }

    /// The phone's answer to our service connection request.
    pub fn answered(&mut self, status: u8) -> Option<Outcome> {
        if status == 0 {
            self.accepted = true;
            return None;
        }
        self.fail(&format!("the phone refused the file service (status {status})"))
    }

    /// Move the next fetch as far along as currently possible.
    pub async fn advance(
        &mut self,
        s: &mut (impl tokio::io::AsyncWrite + Unpin),
        c: &AppCipher,
        svc: &mut HashMap<u16, SessionState>,
    ) -> anyhow::Result<()> {
        if !self.can_start() {
            return Ok(());
        }
        let Some(provider) = self.provider else {
            println!("  → CapEx query for the phone's file service");
            return epi::write_msg(s, &epi::session_frame(epi::CAPEX_SESSION, &pcclip::capex_query_for(&[PROFILE]))).await;
        };
        let Some(sid) = self.session else {
            // Apart from OPPO Share's (600+) and the clipboard's (700+).
            let a = 500 + (rand::random::<u16>() % 90);
            let sessions = [a, a + 1];
            let req = pcclip::service_conn_request_for(PROFILE, provider, epi::FILE_AGENT_ID, &sessions, &[104, 110]);
            println!("  → connecting to the phone's file service {provider}: sessions {sessions:?}");
            self.session = Some(a);
            self.accepted = false;
            self.configured = false;
            svc.insert(a, SessionState::new(c.fresh()));
            return epi::write_msg(s, &epi::session_frame(epi::SERVICE_SESSION, &req)).await;
        };
        if !self.accepted {
            return Ok(());
        }
        let Some(wanted) = self.waiting.take() else { return Ok(()) };
        self.ready = false;
        let st = svc.entry(sid).or_insert_with(|| SessionState::new(c.fresh()));
        if !self.configured {
            let f = st.wrap(sid, &pcclip::icdf_config_for(METHOD))?;
            epi::write_msg(s, &f).await?;
            self.configured = true;
        }
        self.stream = self.stream.wrapping_add(1).max(1);
        let stream = self.stream;
        for frame in [
            pcclip::icdf_head_for(METHOD, stream),
            icdf::data_frame(stream, icdf::CMD_DATA_TO_SERVER, 0, &file_info(&wanted)),
            icdf::frame(stream, icdf::CMD_HALF_CLOSE, &[]),
        ] {
            let f = st.wrap(sid, &frame)?;
            epi::write_msg(s, &f).await?;
        }
        println!("  → asked the phone for a file ({} bytes) on session {sid} stream {stream}", wanted.size);
        self.receiving = Some(Receiving { stream, wanted, buf: vec![] });
        self.deadline = Some(Instant::now() + STALL);
        Ok(())
    }

    /// A frame from the phone on our session.
    pub fn on_frame(&mut self, stream: u16, cmd: u8, body: &[u8]) -> Option<Outcome> {
        let r = self.receiving.as_mut().filter(|r| r.stream == stream)?;
        match cmd {
            icdf::CMD_SERVER_DATA_TO_CLIENT => {
                let n = body.get(4..8).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
                let data = icdf::parse_file_data(body.get(8..8usize.saturating_add(n)).unwrap_or_default());
                let left = (r.wanted.size as usize).saturating_sub(r.buf.len());
                r.buf.extend_from_slice(&data.buffer[..data.buffer.len().min(left)]);
                self.deadline = Some(Instant::now() + STALL);
                if (r.buf.len() as u64) < r.wanted.size {
                    return None;
                }
                let done = self.receiving.take()?;
                self.rest();
                Some(Ok(done.buf))
            }
            // Closed before all of it came.
            icdf::CMD_CLOSE_TO_CLIENT | icdf::CMD_CANCEL_TO_CLIENT => {
                let done = self.receiving.take()?;
                self.rest();
                let status = body.first().copied().unwrap_or(0);
                let why = format!("got {} of {} bytes (status {status})", done.buf.len(), done.wanted.size);
                Some(Err((done.wanted, why)))
            }
            _ => None,
        }
    }

    /// After a fetch: the clock only runs while something is waiting.
    fn rest(&mut self) {
        self.deadline = self.waiting.is_some().then(|| Instant::now() + STALL);
    }

    /// Drop everything, so that the next file starts with a new connection.
    pub fn fail(&mut self, why: &str) -> Option<Outcome> {
        let wanted = self.waiting.take().or_else(|| self.receiving.take().map(|r| r.wanted));
        let stream = self.stream;
        *self = PhoneFiles { stream, ..Default::default() };
        wanted.map(|w| Err((w, why.to_string())))
    }
}

/// "The PC is on the same Wi-Fi for material flow": the relay list the phone's
/// `CastMaterialReadRunnable` turns into `WlanStatus=Connected` +
/// `WLAN_CONNECT_BY_MATERIAL_FLOW`, which sets up its file service.
pub fn ready_relay(our_id: &str) -> String {
    serde_json::json!([
        {"key": "TaskType", "value": "WLAN_CONNECT_BY_MATERIAL_FLOW"},
        {"key": "WlanStatus", "value": "Connected"},
        {"key": "RemoteDvd", "value": our_id}
    ])
    .to_string()
}

/// `FileInfo { filepath = 1; sint64 length = 2; int64 flags = 3; uri = 4; … }`
fn file_info(w: &Wanted) -> Vec<u8> {
    use prost::Message;
    #[derive(Clone, PartialEq, Message)]
    struct FileInfo {
        #[prost(string, tag = "1")]
        filepath: String,
        #[prost(sint64, tag = "2")]
        length: i64,
        #[prost(string, tag = "4")]
        uri: String,
    }
    FileInfo { filepath: w.path.clone(), length: w.size as i64, uri: w.path.clone() }.encode_to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted(size: u64) -> Wanted {
        Wanted { path: "/sdcard/Pictures/Screenshots/a.jpg".into(), size, preview: None }
    }

    /// A `FileData { info; buffer }` message in a server → client data frame.
    fn data(buffer: &[u8]) -> Vec<u8> {
        let mut m = vec![0x0a, 1, b'a', 0x1a, buffer.len() as u8];
        m.extend_from_slice(buffer);
        let mut b = 0u32.to_be_bytes().to_vec();
        b.extend_from_slice(&(m.len() as u32).to_be_bytes());
        b.extend_from_slice(&m);
        b
    }

    fn receiving(size: u64) -> PhoneFiles {
        PhoneFiles { receiving: Some(Receiving { stream: 1, wanted: wanted(size), buf: vec![] }), stream: 1, session: Some(500), accepted: true, ..Default::default() }
    }

    #[test]
    fn the_padded_last_piece_is_cut() {
        let mut f = receiving(6);
        assert_eq!(f.on_frame(1, icdf::CMD_SERVER_DATA_TO_CLIENT, &data(b"abcd")), None);
        assert_eq!(f.on_frame(9, icdf::CMD_SERVER_DATA_TO_CLIENT, &data(b"zz")), None, "another stream");
        assert_eq!(f.on_frame(1, icdf::CMD_SERVER_DATA_TO_CLIENT, &data(b"efcd")), Some(Ok(b"abcdef".to_vec())));
        assert!(f.deadline.is_none() && f.is_session(500), "the connection is kept for the next one");
        assert_eq!(f.on_frame(1, icdf::CMD_CLOSE_TO_CLIENT, &[0]), None, "its close afterwards is fine");
    }

    #[test]
    fn a_short_file_is_a_failure() {
        let mut f = receiving(6);
        f.on_frame(1, icdf::CMD_SERVER_DATA_TO_CLIENT, &data(b"abcd"));
        assert!(matches!(f.on_frame(1, icdf::CMD_CLOSE_TO_CLIENT, &[0]), Some(Err((w, _))) if w == wanted(6)));
    }

    #[test]
    fn the_ready_relay_says_wifi_material_flow() {
        let v: serde_json::Value = serde_json::from_str(&ready_relay("4C494E555801")).unwrap();
        let get = |k: &str| v.as_array().unwrap().iter().find(|e| e["key"] == k).map(|e| e["value"].clone());
        assert_eq!(get("TaskType").unwrap(), "WLAN_CONNECT_BY_MATERIAL_FLOW");
        assert_eq!(get("WlanStatus").unwrap(), "Connected");
        assert_eq!(get("RemoteDvd").unwrap(), "4C494E555801");
        assert!(get("path").is_none() && get("P2PStatus").is_none(), "either would send the phone down another branch");
    }

    #[test]
    fn the_path_goes_in_the_uri_field() {
        let m = file_info(&wanted(3));
        let path = b"/sdcard/Pictures/Screenshots/a.jpg";
        let mut want = vec![0x0a, path.len() as u8];
        want.extend_from_slice(path);
        want.extend_from_slice(&[0x10, 6, 0x22, path.len() as u8]);
        want.extend_from_slice(path);
        assert_eq!(m, want);
    }

    #[tokio::test]
    async fn a_fetch_goes_step_by_step() {
        let c = AppCipher::new(&[7; 16], [1; 8], [2; 8]);
        let (mut svc, mut wire, mut f) = (HashMap::new(), Vec::new(), PhoneFiles::default());
        assert!(f.want(wanted(3)), "the phone is told to get ready");
        assert!(!f.want(wanted(3)), "only once while it hasn't answered");
        f.advance(&mut wire, &c, &mut svc).await.unwrap();
        assert!(wire.is_empty() && !f.can_start(), "nothing is asked before the phone is ready");
        f.phone_ready();
        f.advance(&mut wire, &c, &mut svc).await.unwrap();
        assert!(f.session.is_none(), "first ask who provides it");
        f.note_agents(&[("x".into(), 9, PROFILE.into(), 1), ("x".into(), 7, PROFILE.into(), 0)]);
        assert_eq!(f.provider, Some(7), "the provider, not the consumer");
        f.advance(&mut wire, &c, &mut svc).await.unwrap();
        assert!(f.session.is_some() && f.can_start(), "waits for the phone's answer");
        assert_eq!(f.answered(0), None);
        f.advance(&mut wire, &c, &mut svc).await.unwrap();
        assert!(f.receiving.is_some() && !f.can_start());
        // Newer ones replace each other while this one is on its way.
        assert!(f.want(wanted(4)), "each file asks again: the phone's app may have restarted");
        assert!(!f.want(wanted(5)));
        assert_eq!(f.on_frame(1, icdf::CMD_SERVER_DATA_TO_CLIENT, &data(b"abc")), Some(Ok(b"abc".to_vec())));
        assert!(!f.can_start(), "the next one waits for the phone again");
        f.phone_ready();
        assert!(f.can_start());
        assert!(matches!(f.fail("stalled"), Some(Err((w, _))) if w.size == 5));
        assert!(f.session.is_none() && f.deadline.is_none());
    }
}
