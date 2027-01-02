//! The phone connection: the pairing QR, the SCP server and what runs after it.
//!
//! ```text
//!   olink net-probe pair [ip]   # run the phone server in a terminal
//!   olink net-probe qr [ip]     # print the QR and only log what arrives
//! ```
//!
//! `pair` is what the app runs in the background (`main.rs`): it shows an
//! O+ Connect pairing QR for this machine (the same `oconn` shape the Windows
//! app builds, see PAIRING.md) and serves the phone's connection: SCP on TCP
//! 10152 (`scp::server`, spec in SCP.md), the data channel on TCP 46888
//! (`scp::epi`), and the services on top of it.
//!
//! `qr` prints the same code but never replies, so it only observes the
//! phone's opening move without committing it to anything.
//!
//! (The module name is historical: this started out as the QR probe.)

use std::time::Instant;

use qrcode::render::unicode;
use qrcode::QrCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

pub const ONET_PORT: u16 = 46888;
pub const SDP_PORT: u16 = 10150;
pub const SDP_SOURCE_PORT: u16 = 10151;
pub const DEVICE_ID: &str = "4C494E555801"; // "LINUX" + 01
const SDP_MULTICAST: std::net::Ipv4Addr = std::net::Ipv4Addr::new(239, 255, 255, 250);
const SDP_BROADCAST: std::net::Ipv4Addr = std::net::Ipv4Addr::new(255, 255, 255, 250);

static CURRENT_IP: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
static NEXT_CONN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static ACTIVE_CONN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ACTIVE_CONN_CANCEL: std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>> = std::sync::Mutex::new(None);
static RECONNECT_WAKE: std::sync::LazyLock<tokio::sync::Notify> = std::sync::LazyLock::new(tokio::sync::Notify::new);
/// The user pressed Connect: an automatic attempt still waiting makes way.
static MANUAL_CONNECT: std::sync::LazyLock<tokio::sync::Notify> = std::sync::LazyLock::new(tokio::sync::Notify::new);
static ANNOUNCE_WAKE: std::sync::LazyLock<tokio::sync::Notify> = std::sync::LazyLock::new(tokio::sync::Notify::new);

struct ShutdownGuard(Option<tokio::sync::watch::Sender<bool>>);
impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(true);
        }
    }
}

fn cached_ip() -> String {
    if let Ok(ip) = local_ip() {
        *CURRENT_IP.lock().unwrap_or_else(|p| p.into_inner()) = Some(ip.clone());
        return ip;
    }
    CURRENT_IP.lock().unwrap_or_else(|p| p.into_inner()).clone().unwrap_or_default()
}

fn emit_qr_for_ip(ip: &str, device_id: &str, bt_mac: &str) {
    let url = qr_url(ip, device_id, bt_mac, &crate::settings::pc_name());
    let Ok(code) = QrCode::new(url.as_bytes()) else { return };
    let img = code
        .render::<unicode::Dense1x2>()
        .dark_color(unicode::Dense1x2::Light)
        .light_color(unicode::Dense1x2::Dark)
        .quiet_zone(true)
        .build();
    println!("{img}");
    let svg = code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(480, 480)
        .quiet_zone(true)
        .build();
    match save_qr(&svg) {
        Ok(p) => println!("QR image saved to {}", p.display()),
        Err(e) => println!("  ! could not save the QR image: {e:#}"),
    }
    crate::events::emit(crate::events::Event::Qr { svg, addr: format!("{ip}:{ONET_PORT}") });
    println!("QR → {url}\n");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PairingTrust {
    New,
    ExactKsc,
}

fn pairing_trust_in_dir(dir: &std::path::Path, p: &crate::scp::server::Paired) -> PairingTrust {
    if !(1..=32).contains(&p.peer_device_id.len()) || !p.peer_device_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return PairingTrust::New;
    }
    let path = dir.join(format!("pairing-{}.json", p.peer_device_id));
    let Ok(bytes) = std::fs::read(&path) else { return PairingTrust::New };
    let Ok(rec) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return PairingTrust::New };
    let Ok(saved_ksc) = hex::decode(rec["ksc"].as_str().unwrap_or_default()) else { return PairingTrust::New };
    if saved_ksc.is_empty() || p.ksc.is_empty() {
        return PairingTrust::New;
    }
    if saved_ksc.len() == p.ksc.len()
        && saved_ksc.iter().zip(p.ksc.iter()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
    {
        return PairingTrust::ExactKsc;
    }
    // A model and device ID alone cannot authorize a replacement key.
    PairingTrust::New
}

fn pairing_trust(p: &crate::scp::server::Paired) -> PairingTrust {
    let Ok(dir) = pairing_dir() else { return PairingTrust::New };
    pairing_trust_in_dir(&dir, p)
}

/// Build the QR URL exactly as the Windows app does (raw JSON in `param`).
pub fn qr_url(ip: &str, device_id: &str, bt_mac: &str, name: &str) -> String {
    let oconn = serde_json::json!({ "oconn": {
        "bm": bt_mac,
        "dvd": device_id,
        "name": name,
        "model": "B5339A",
        "addr": format!("{ip}:{ONET_PORT}"),
        "d_type": 6,
        "ver": 2,
        "acc": "",
        "pm": bt_mac,
        "cp": "win",
        "lang": "en-GB",
    }});
    format!(
        "https://pc-assistant-eu.allawnofs.com/h5/index.html?param={}",
        serde_json::to_string(&oconn).unwrap()
    )
}

fn dump(prefix: &str, data: &[u8]) {
    for chunk in data.chunks(32) {
        let ascii: String = chunk
            .iter()
            .map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' })
            .collect();
        println!("{prefix} {:<64} {ascii}", hex::encode(chunk));
    }
}

pub async fn run(args: &[String]) -> anyhow::Result<()> {
    let mode = args.first().map(String::as_str);
    if !matches!(mode, Some("qr") | Some("pair")) {
        eprintln!("usage: net-probe qr [ip]   (log only) | net-probe pair [ip]   (run the SCP server)");
        return Ok(());
    }
    let pair_mode = mode == Some("pair");
    let pinned_ip = args.get(1).cloned();
    // A fresh identity, so the phone treats us as a NEW PC (first-time pair),
    // not as the Windows install it already trusts.
    let device_id = DEVICE_ID;
    if pair_mode {
        ensure_primary_device();
        emit_paired_devices();
    }

    // Bind all sockets BEFORE spawning tasks and BEFORE requiring a default route,
    // so booting before Wi-Fi associates never kills the listener.
    let udp = UdpSocket::bind(("0.0.0.0", ONET_PORT)).await?;
    let sdp_sockets = if pair_mode {
        let src = std::net::UdpSocket::bind(("0.0.0.0", SDP_SOURCE_PORT))?;
        src.set_broadcast(true)?;
        src.set_nonblocking(true)?;
        let qry = UdpSocket::bind(("0.0.0.0", SDP_PORT)).await?;
        let _ = qry.join_multicast_v4(SDP_MULTICAST, std::net::Ipv4Addr::UNSPECIFIED);
        for (ip, _) in private_ipv4_interfaces() {
            let _ = qry.join_multicast_v4(SDP_MULTICAST, ip);
        }
        Some((std::sync::Arc::new(UdpSocket::from_std(src)?), qry))
    } else {
        None
    };
    let ports = vec![ONET_PORT, SDP_PORT, SDP_SOURCE_PORT, crate::scp::SCP_PORT];
    let mut bound_ports = Vec::with_capacity(ports.len());
    for port in ports {
        bound_ports.push((port, TcpListener::bind(("0.0.0.0", port)).await?));
    }

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let _shutdown = ShutdownGuard(Some(shutdown_tx));

    if pair_mode {
        let mut stop = shutdown_rx.clone();
        tokio::spawn(async move {
            use std::time::Duration;
            let mut delay = 2;
            // Each request can pop up a prompt on the phone, so once it has
            // been asked, don't ask again by ourselves until something
            // changes: a connection came and went, a new network address,
            // or another main phone.
            let mut asked = false;
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = RECONNECT_WAKE.notified() => { delay = 2; asked = false; }
                    _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
                }
                if crate::events::connected() {
                    delay = 2;
                    asked = false;
                    continue;
                }
                if cached_ip().is_empty() {
                    delay = 2;
                    continue;
                }
                if asked {
                    continue;
                }
                let Some(id) = crate::settings::get().primary_device_id else { continue };
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = MANUAL_CONNECT.notified() => { delay = 2; asked = true; }
                    // Every step inside has its own deadline.
                    result = connect_device(Some(&id)) => match result {
                        Ok(()) => { delay = 2; asked = true; }
                        Err(e) => {
                            tracing::debug!("Saved phone reconnect: {e}");
                            asked = !nobody_was_asked(&e);
                            delay = if asked { 2 } else { (delay * 2).min(60) };
                        }
                    }
                }
            }
        });
    }

    let ip = pinned_ip.clone().or_else(|| local_ip().ok());
    *CURRENT_IP.lock().unwrap_or_else(|p| p.into_inner()) = ip.clone();
    if let Some(ip) = &ip {
        emit_qr_for_ip(ip, device_id, NO_BT_MAC);
        println!("listening on TCP {ONET_PORT}, 10150-10152 and UDP {ONET_PORT} at {ip} — scan the QR now…");
    } else {
        println!("listening on TCP {ONET_PORT}, 10150-10152 and UDP {ONET_PORT} — waiting for network IP…");
    }

    tokio::spawn(refresh_pairing_qr(ip, pinned_ip.is_some(), device_id, shutdown_rx.clone()));

    if let Some((sdp_src, sdp_qry)) = sdp_sockets {
        let src_reply = sdp_src.clone();
        let mut srx_qry = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let mut joined_ifaces: std::collections::HashSet<std::net::Ipv4Addr> =
                private_ipv4_interfaces().into_iter().map(|(ip, _)| ip).collect();
            let mut refresh = tokio::time::interval(std::time::Duration::from_secs(10));
            refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = refresh.tick() => {
                        for (ip, _) in private_ipv4_interfaces() {
                            if joined_ifaces.insert(ip) {
                                let _ = sdp_qry.join_multicast_v4(SDP_MULTICAST, ip);
                            }
                        }
                    }
                    r = sdp_qry.recv_from(&mut buf) => match r {
                        Ok((n, peer)) => {
                            let raw = &buf[..n];
                            if raw.starts_with(b"QUERY ") && raw.windows(b"NS: scp.device".len()).any(|w| w == b"NS: scp.device") {
                                let text = String::from_utf8_lossy(raw);
                                let vip = local_ip_for(peer.ip()).unwrap_or_else(cached_ip);
                                if !vip.is_empty() {
                                    let reply = sdp_announce(&text, &vip);
                                    if let Err(e) = src_reply.send_to(reply.as_bytes(), peer).await {
                                        tracing::debug!("UDP SDP reply to {peer} failed: {e}");
                                    } else {
                                        tracing::trace!("SDP reply to {peer}");
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!("UDP SDP query recv error: {e}");
                            break;
                        }
                    },
                    _ = srx_qry.changed() => break,
                }
            }
        });

        let mut srx_ann = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                if !crate::events::connected() {
                    send_sdp_announcements(&sdp_src).await;
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                    _ = ANNOUNCE_WAKE.notified() => {}
                    _ = srx_ann.changed() => break,
                }
                if *srx_ann.borrow() {
                    break;
                }
            }
        });
    }

    for (port, tcp) in bound_ports {
        let mut srx = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    r = tcp.accept() => match r {
                        Ok(pair) => pair,
                        Err(_) => break,
                    },
                    _ = srx.changed() => break,
                };
                let (mut s, peer) = accepted;
                let Some(slot) = ConnSlot::take() else {
                    println!("  ! too many connections; dropping {peer}");
                    continue;
                };
                println!("[{:>7.3}s] TCP CONNECT :{port} from {peer}", t0().elapsed().as_secs_f32());
                tokio::spawn(async move {
                    let _slot = slot;
                    if pair_mode && matches!(port, SDP_PORT | crate::scp::SCP_PORT) {
                        serve_control(s, peer).await;
                        return;
                    }
                    if port == ONET_PORT {
                        // Data channel: we must send the PD OFFER first (scp/epi.rs).
                        use crate::scp::epi;
                        let offer = epi::build_offer("4C494E555801-4c69-6e75-7800-000000000001", &crate::settings::pc_name());
                        println!("  → EPI {} ", epi::describe(&offer));
                        if let Err(e) = epi::write_msg(&mut s, &offer).await {
                            println!("  ! EPI write: {e}");
                            return;
                        }
                        // A paired phone may stay quiet for hours: let the kernel's
                        // keepalive notice a phone that's really gone instead.
                        enable_keepalive(&s);
                        let (mut rd, mut s) = s.into_split();
                        let (msg_tx, mut msg_rx) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<Vec<u8>>>();
                        tokio::spawn(async move {
                            loop {
                                let r = epi::read_msg(&mut rd).await;
                                let stop = r.is_err();
                                if msg_tx.send(r).is_err() || stop {
                                    break;
                                }
                            }
                        });
                        let (clip_tx, mut clip_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(2);
                        let mut clip_tx = Some(clip_tx);
                        let (fsend_tx, mut fsend_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                        let mut fsend_tx = Some(fsend_tx);
                        // Screen cast (OPLUS_CAST set): ODMF signalling, announce pcAbility so
                        // the phone offers Screencast, start on its phone_start_mirror.
                        // OPLUS_CAST=1 also starts the cast by itself 8 s after connecting;
                        // OPLUS_CAST=manual waits for Screencast to be tapped on the phone.
                        let (cast_tx, mut cast_rx) = tokio::sync::mpsc::unbounded_channel::<CastEv>();
                        let (input_mode, input_rx) = tokio::sync::watch::channel(CastInputMode::default());
                        let mut input_window = None;
                        let notif_tx = cast_tx.clone();
                        let mut cast_tx = std::env::var_os("OPLUS_CAST").is_some().then_some(cast_tx);
                        let cast_mirror_tx = cast_tx.clone();
                        // Reports Connected/Disconnected to the app for this data channel.
                        let conn_id = NEXT_CONN_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
                        let mut conn = ConnGuard { id: conn_id, peer: peer.ip().to_string(), up: false };
                        let cast_auto = std::env::var("OPLUS_CAST").map_or(false, |v| v != "manual");
                        let cast_auth = std::sync::Arc::new(crate::scp::odmf::AuthInfo::generate());
                        let mut authed = false;
                        // Set only after a valid AUTH_REQUEST; CONFIRM must carry this MAC.
                        let mut expected_confirm: Option<[u8; 8]> = None;
                        let mut auth_dev: Option<String> = None;
                        let mut cipher: Option<epi::AppCipher> = None;
                        let mut dbr_msg_id: u16 = 0;
                        let mut svc: std::collections::HashMap<u16, crate::scp::icdf::SessionState> = Default::default();
                        let mut phone_id: [u8; 6] = [0; 6];
                        let mut out = OutClip::default();
                        let mut files = crate::scp::phonefile::PhoneFiles::default();
                        let mut win = WinChan::default();
                        loop {
                            let deadline = out.deadline;
                            let files_deadline = files.deadline;
                            tokio::select! {
                                _ = cancel_rx.changed() => {
                                    if *cancel_rx.borrow() {
                                        println!("  :{port} {peer} closed (replaced by newer phone connection)");
                                        return;
                                    }
                                }
                                r = async {
                                    // Strangers get 30 s to authenticate; once the phone has,
                                    // silence is normal (it only talks when something happens).
                                    if authed {
                                        Ok(msg_rx.recv().await)
                                    } else {
                                        tokio::time::timeout(std::time::Duration::from_secs(30), msg_rx.recv()).await
                                    }
                                } => {
                                    let m = match r {
                                        Ok(Some(Ok(m))) => m,
                                        Ok(Some(Err(e))) => { println!("[{:>7.3}s] :{port} {peer} ended: {e}", t0().elapsed().as_secs_f32()); return; }
                                        Ok(None) => return,
                                        Err(_) => { println!("  :{port} not authenticated within 30 s, closing"); return; }
                                    };
                                    println!("[{:>7.3}s] :{port} ← msg {} bytes: {}", t0().elapsed().as_secs_f32(), m.len(), epi::describe(&m));
                                    if crate::util::debug() {
                                        dump("   ", &m);
                                    }
                                    if !authed && m.first() == Some(&epi::AUTH_REQUEST) {
                                        if let Ok(r) = epi::parse_auth_request(&m) {
                                            phone_id = r.device_id;
                                        }
                                        match answer_auth(&mut s, &m).await {
                                            Ok((c, confirm, dev)) => {
                                                cipher = Some(c);
                                                expected_confirm = Some(confirm);
                                                auth_dev = Some(dev);
                                            }
                                            Err(e) => {
                                                println!("  ! auth: {e:#} — closing");
                                                return;
                                            }
                                        }
                                    } else if !authed && m.first() == Some(&epi::AUTH_CONFIRM) {
                                        // 0x12 CONFIRM: type, ver, status, Rc2 = H(qs‖tc)[8].
                                        let ok = match (expected_confirm, m.get(3..11)) {
                                            // Constant-time compare (no early exit on the first bad byte).
                                            (Some(want), Some(got)) => want.iter().zip(got).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0 && m.get(2) == Some(&0),
                                            _ => false,
                                        };
                                        if !ok {
                                            println!("  ! AUTH_CONFIRM without a valid key exchange — closing");
                                            return;
                                        }
                                        authed = true;
                                        println!("     AUTH_CONFIRM received — data channel authenticated");
                                        if let Some(dev) = auth_dev.take() {
                                            let _ = touch_paired_peer(&dev, peer.ip());
                                        }
                                        if let Some(old_tx) = ACTIVE_CONN_CANCEL.lock().unwrap_or_else(|p| p.into_inner()).replace(cancel_tx.clone()) {
                                            let _ = old_tx.send(true);
                                        }
                                        ACTIVE_CONN_ID.store(conn_id, std::sync::atomic::Ordering::SeqCst);
                                        conn.up = true;
                                        *BACKLOG.lock().unwrap_or_else(|p| p.into_inner()) = Backlog::new();
                                        crate::events::emit(crate::events::Event::Connected { peer: conn.peer.clone() });
                                        // The app's "Start screen cast" button goes through the same path.
                                        *CAST_REQ.lock().unwrap() = cast_mirror_tx.clone();
                                        // Ask System UI to forward new notifications to us.
                                        let tx = notif_tx.clone();
                                        tokio::spawn(async move {
                                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                                            let _ = tx.send(CastEv::Notifications);
                                        });
                                        let q = epi::session_frame(epi::CAPEX_SESSION, &epi::capex_sync_query(&[]));
                                        println!("  → CapEx sync query {}", hex::encode(&q));
                                        if let Err(e) = epi::write_msg(&mut s, &q).await {
                                            println!("  ! write: {e}");
                                        }
                                        if let Some(tx) = cast_tx.take() {
                                            // Peer-message log (SDP, ICE addresses) only when debugging.
                                            let dir = crate::util::debug().then(|| crate::util::private_dir().ok()).flatten();
                                            let input = CastInput { tx: tx.clone(), mode: input_rx.clone() };
                                            match crate::scp::odmf::start(cast_auth.clone(), peer.ip(), dir, input).await {
                                                Ok(()) => {
                                                    tokio::spawn(async move {
                                                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                                                        let _ = tx.send(CastEv::Ability);
                                                        if cast_auto {
                                                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                                                            let _ = tx.send(CastEv::Start);
                                                        }
                                                    });
                                                }
                                                Err(e) => println!("  ! ODMF server: {e:#}"),
                                            }
                                        }
                                        if let Some(tx) = clip_tx.take() {
                                            crate::scp::pcclip::spawn_watcher(tx);
                                            println!("     watching the desktop clipboard (PC → phone)");
                                        }
                                    } else if authed {
                                        if let Some((sid, ctrl, frag, body)) = epi::parse_session_frame(&m) {
                                            if crate::util::debug() {
                                                println!("     session {sid} ctrl {ctrl} frag {frag} body {} bytes: {:?}", body.len(), String::from_utf8_lossy(body));
                                            }
                                            if sid == epi::CAPEX_SESSION && body.first() == Some(&1) && body.len() >= 2 {
                                                let r = epi::session_frame(sid, &epi::capex_response(body[1], epi::OUR_APP_NAME, epi::OUR_APP_NAME, &epi::agents_for_query(body)));
                                                println!("  → CapEx response for {:?}: {}", epi::capex_query_profiles(body), hex::encode(&r));
                                                if let Err(e) = epi::write_msg(&mut s, &r).await {
                                                    println!("  ! write: {e}");
                                                }
                                            }
                                            if sid == epi::CAPEX_SESSION && body.first() == Some(&4) && !win.queried {
                                                win.queried = true;
                                                let q = epi::session_frame(epi::CAPEX_SESSION, &crate::scp::pcclip::capex_query_for(&[epi::OSHARE_WIN_PROFILE]));
                                                println!("  → CapEx query for the phone's OPPO Share (win) provider");
                                                if let Err(e) = epi::write_msg(&mut s, &q).await { println!("  ! write: {e}"); }
                                            }
                                            if sid == epi::CAPEX_SESSION && body.first() == Some(&2) {
                                                let agents = crate::scp::pcclip::parse_capex_response(body);
                                                if !agents.is_empty() {
                                                    println!("     phone CapEx agents: {agents:?}");
                                                }
                                                for (_, id, profile, role) in &agents {
                                                    if profile == epi::OSHARE_WIN_PROFILE && role & 3 == 0 && win.session.is_none() {
                                                        let a = 600 + (rand::random::<u16>() % 90);
                                                        let sessions = [a, a + 1];
                                                        let req = crate::scp::pcclip::service_conn_request_for(epi::OSHARE_WIN_PROFILE, *id, epi::OSHARE_WIN_AGENT_ID, &sessions, &[104, 110]);
                                                        println!("  → connecting to phone's OPPO Share win agent {id}: sessions {sessions:?}");
                                                        win.session = Some(sessions[0]);
                                                        win.sessions = sessions.to_vec();
                                                        if let Err(e) = epi::write_msg(&mut s, &epi::session_frame(epi::SERVICE_SESSION, &req)).await { println!("  ! write: {e}"); }
                                                    }
                                                }
                                                files.note_agents(&agents);
                                                if agents.iter().any(|a| a.2 == crate::scp::phonefile::PROFILE) {
                                                    if let Some(c) = cipher.as_ref() {
                                                        if let Err(e) = files.advance(&mut s, c, &mut svc).await { println!("  ! file from the phone: {e:#}"); }
                                                    }
                                                }
                                                for (_, id, profile, role) in &agents {
                                                    // The consumer (45929) is the one that connected to us; any other is the provider.
                                                    if profile == crate::scp::pcclip::PROFILE && role & 3 == 0 && Some(*id) != out.phone_consumer {
                                                        out.phone_provider = Some(*id);
                                                    }
                                                }
                                                if out.pending.is_some() && out.deadline.is_none() {
                                                    if let Some(c) = cipher.as_ref() {
                                                        if let Err(e) = out.advance(&mut s, c, &mut svc).await { println!("  ! pc→phone: {e:#}"); }
                                                    }
                                                }
                                            }
                                            if sid == epi::SERVICE_SESSION && body.first() == Some(&1) {
                                                match epi::parse_service_conn_request(body) {
                                                    Ok(req) => {
                                                        println!("     SERVICE CONNECT {req:?}");
                                                        out.phone_consumer = Some(req.local_agent);
                                                        let r = epi::session_frame(sid, &epi::service_conn_response(&req, 0));
                                                        println!("  → service connection ACCEPT {}", hex::encode(&r));
                                                        if let Err(e) = epi::write_msg(&mut s, &r).await {
                                                            println!("  ! write: {e}");
                                                        }
                                                    }
                                                    Err(e) => println!("  ! service request: {e:#}"),
                                                }
                                            }
                                            if sid == epi::SERVICE_SESSION && body.first() == Some(&5) {
                                                if let Some(r) = epi::agent_auth_response(body) {
                                                    println!("  → agent authenticate answer (no-cert, trusted): {}", hex::encode(&r));
                                                    if let Err(e) = epi::write_msg(&mut s, &epi::session_frame(sid, &r)).await { println!("  ! write: {e}"); }
                                                }
                                            }
                                            if sid == epi::SERVICE_SESSION && body.first() == Some(&2) {
                                                // Phone's answer to OUR service connection request.
                                                let semi = body.iter().position(|&c| c == b';').unwrap_or(body.len().saturating_sub(1));
                                                let status = body.get(semi + 1).copied().unwrap_or(0xff);
                                                let profile = String::from_utf8_lossy(body.get(5..semi).unwrap_or_default()).to_string();
                                                println!("     phone answered our service connection for {profile:?}: status {status}");
                                                if profile == epi::OSHARE_WIN_PROFILE {
                                                    if status == 0 {
                                                        println!("  ★ connected to OPPO Share's win agent — the PC should now appear in the share sheet");
                                                        win.accepted = true;
                                                        if let Some(tx) = fsend_tx.take() {
                                                            match crate::scp::pcsend::start(tx, peer.ip()).await {
                                                                Ok(port) => { win.server_port = Some(port); println!("     drop files into {} to send them", crate::scp::pcsend::send_dir().display()); }
                                                                Err(e) => println!("  ! file server: {e:#}"),
                                                            }
                                                        }
                                                    } else {
                                                        win.session = None;
                                                    }
                                                } else if profile == crate::scp::phonefile::PROFILE {
                                                    if let Some(o) = files.answered(status) { crate::phone_image::fetched(o); }
                                                    if let Some(c) = cipher.as_ref() {
                                                        if let Err(e) = files.advance(&mut s, c, &mut svc).await { println!("  ! file from the phone: {e:#}"); }
                                                    }
                                                } else if status == 0 {
                                                    out.accepted = true;
                                                    if let Some(c) = cipher.as_ref() {
                                                        if let Err(e) = out.advance(&mut s, c, &mut svc).await { println!("  ! pc→phone: {e:#}"); }
                                                    }
                                                } else {
                                                    out.session = None;
                                                }
                                            }
                                            if sid >= 32 && sid < 1024 && ctrl == 0 {
                                                if let Some(c) = cipher.as_ref() {
                                                    let st = svc.entry(sid).or_insert_with(|| crate::scp::icdf::SessionState::new(c.fresh()));
                                                    if let Err(e) = handle_service_frame(&mut s, sid, st, body, peer.ip(), &mut files).await {
                                                        println!("  ! session {sid}: {e:#}");
                                                    }
                                                    if files.is_session(sid) && files.can_start() {
                                                        if let Err(e) = files.advance(&mut s, c, &mut svc).await { println!("  ! file from the phone: {e:#}"); }
                                                    }
                                                }
                                            }
                                            if sid == crate::scp::dbr::DATABUS_SESSION {
                                                if let Some(c) = cipher.as_mut() {
                                                    match handle_databus(&mut s, c, &mut dbr_msg_id, body).await {
                                                        Ok(DbEv::StartMirror) => {
                                                            println!("  ★ phone asked to start screen cast (phone_start_mirror)");
                                                            match &cast_mirror_tx {
                                                                Some(tx) => { let _ = tx.send(CastEv::Start); }
                                                                None => println!("     (OPLUS_CAST not set — ignoring)"),
                                                            }
                                                        }
                                                        Ok(DbEv::AppServer(port)) => {
                                                            // Only ever the connected phone's own address.
                                                            let ip = peer.ip();
                                                            println!("  ★ phone app-list server on port {port} → fetching apps");
                                                            tokio::spawn(async move {
                                                                match crate::scp::phoneapps::fetch_all_apps(ip, port).await {
                                                                    Ok(apps) => {
                                                                        println!("  ★ phone has {} apps that can be cast on their own", apps.len());
                                                                        update_apps(move |k| k.all = apps);
                                                                    }
                                                                    Err(e) => println!("  ! app list: {e:#}"),
                                                                }
                                                            });
                                                        }
                                                        Ok(DbEv::DirectClip) => out.direct = true,
                                                        Ok(DbEv::CastInput(ready)) if input_window.is_some() => {
                                                            input_mode.send_modify(|mode| mode.set_ready(ready));
                                                        }
                                                        Ok(DbEv::Screenshot(wanted)) => {
                                                            println!("  ★ new screenshot on the phone ({} bytes)", wanted.size);
                                                            if files.want(wanted) {
                                                                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
                                                                let relay = crate::scp::phonefile::ready_relay("4C494E555801");
                                                                let payload = crate::scp::dbr::topic_data("Oplus_HeySynergy_PadConnect_CastMaterial", &relay, now);
                                                                match send_dbr(&mut s, c, &mut dbr_msg_id, phone_id, 82, payload).await {
                                                                    Ok(()) => println!("  → asked the phone to get its file service ready"),
                                                                    Err(e) => println!("  ! file from the phone: {e:#}"),
                                                                }
                                                            }
                                                        }
                                                        Ok(DbEv::FilesReady) => {
                                                            println!("  ★ the phone's file service is ready");
                                                            files.phone_ready();
                                                            let fresh = c.fresh();
                                                            if let Err(e) = files.advance(&mut s, &fresh, &mut svc).await { println!("  ! file from the phone: {e:#}"); }
                                                        }
                                                        Ok(DbEv::ClipState(enabled)) => {
                                                            tracing::info!("Phone clipboard enabled: {enabled}");
                                                            out.phone_enabled = Some(enabled);
                                                            if !enabled { out.pending = None; out.deadline = None; }
                                                        }
                                                        Ok(DbEv::ClipReady) if out.pending.is_some() => {
                                                            println!("  ★ phone is Ready for our clipboard");
                                                            out.deadline = None;
                                                            let fresh = c.fresh();
                                                            if let Err(e) = out.advance(&mut s, &fresh, &mut svc).await { println!("  ! pc→phone: {e:#}"); }
                                                        }
                                                        Ok(_) => {}
                                                        Err(e) => println!("  ! databus: {e:#}"),
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                Some(_task_id) = fsend_rx.recv() => {
                                    if let (Some(sid), Some(port), Some(c)) = (win.session, win.server_port, cipher.as_ref()) {
                                        let ip = cached_ip();
                                        let msg = crate::scp::pcsend::serverstart_json(&ip, port);
                                        let st = svc.entry(sid).or_insert_with(|| crate::scp::icdf::SessionState::new(c.fresh()));
                                        // Plain UTF-8 JSON: the phone's PtcDataSocket.onReceive does
                                        // `new String(bytes, UTF_8)` with no gunzip (it rejected gzip).
                                        match st.wrap(sid, msg.as_bytes()) {
                                            Ok(frame) => {
                                                if let Err(e) = epi::write_msg(&mut s, &frame).await { println!("  ! serverstart: {e}"); }
                                                else { println!("  → win-channel serverstart ({ip}:{port})"); }
                                            }
                                            Err(e) => println!("  ! serverstart wrap: {e:#}"),
                                        }
                                    } else {
                                        println!("  ! file queued but win channel/server not ready");
                                    }
                                }
                                Some(ev) = cast_rx.recv() => {
                                    if let Some(c) = cipher.as_mut() {
                                        let ip = cached_ip();
                                        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
                                        if matches!(ev, CastEv::Notifications) {
                                            BACKLOG.lock().unwrap_or_else(|p| p.into_inner()).asked = Some(std::time::Instant::now());
                                            let p = serde_json::json!({"key": "HeySynergy_Notification_Add", "value": ""}).to_string();
                                            let payload = crate::scp::dbr::topic_data("Oplus_HeySynergy_PcConnect_SyncNotification_Subscriber", &p, now);
                                            match send_dbr(&mut s, c, &mut dbr_msg_id, phone_id, 82, payload).await {
                                                Ok(()) => println!("  → asked the phone to forward notifications"),
                                                Err(e) => println!("  ! publish notification request: {e:#}"),
                                            }
                                        } else if matches!(ev, CastEv::Ability) {
                                            let p = crate::scp::odmf::pc_ability_payload();
                                            let payload = crate::scp::dbr::topic_data("Oplus_MacConnect", &p, now);
                                            match send_dbr(&mut s, c, &mut dbr_msg_id, phone_id, 82, payload).await {
                                                Ok(()) => println!("  → published pcAbility on Oplus_MacConnect: {p}"),
                                                Err(e) => println!("  ! publish pcAbility: {e:#}"),
                                            }
                                            if crate::settings::get().share_clipboard {
                                                for state in crate::scp::pcclip::activation() {
                                                    let payload = crate::scp::dbr::topic_data("Oplus_MacConnect", &state, now);
                                                    if let Err(e) = send_dbr(&mut s, c, &mut dbr_msg_id, phone_id, 82, payload).await {
                                                        tracing::warn!("Clipboard activation failed: {e}");
                                                    }
                                                }
                                            }
                                            // Makes the phone start its app-list server and send http_msg.
                                            let v = crate::scp::phoneapps::client_version_payload();
                                            let payload = crate::scp::dbr::topic_data("Oplus_MacConnect", &v, now);
                                            match send_dbr(&mut s, c, &mut dbr_msg_id, phone_id, 82, payload).await {
                                                Ok(()) => println!("  → published MacClientVersion on Oplus_MacConnect"),
                                                Err(e) => println!("  ! publish MacClientVersion: {e:#}"),
                                            }
                                        } else if let CastEv::OpenInput(id) = ev {
                                            input_window = Some(id);
                                            input_mode.send_modify(|mode| mode.set_ready(false));
                                            if let Err(e) = publish_cast_input(&mut s, c, &mut dbr_msg_id, phone_id, now, None).await {
                                                tracing::warn!("Could not register native cast input: {e:#}");
                                            }
                                        } else if let CastEv::CloseInput(id) = ev {
                                            if input_window == Some(id) {
                                                input_window = None;
                                                input_mode.send_modify(|mode| mode.set_ready(false));
                                            }
                                        } else if let CastEv::CommitInput(id, mode, live, text) = ev {
                                            use std::sync::atomic::Ordering;
                                            if ACTIVE_CONN_ID.load(Ordering::SeqCst) == conn_id
                                                && live.load(Ordering::Acquire)
                                                && input_window == Some(id) && mode.ready && *input_mode.borrow() == mode
                                            {
                                                if let Err(e) = publish_cast_input(&mut s, c, &mut dbr_msg_id, phone_id, now, Some(&text)).await {
                                                    tracing::warn!("Could not send native cast text: {e:#}");
                                                }
                                            }
                                        } else {
                                        let app = match &ev { CastEv::StartApp(a) => Some(a.as_str()), _ => None };
                                        match crate::scp::odmf::rsp_odmf_key_payload(&cast_auth, &ip, 1, app) {
                                            Ok(p) => {
                                                let payload = crate::scp::dbr::topic_data("Oplus_Cast", &p, now);
                                                match send_dbr(&mut s, c, &mut dbr_msg_id, phone_id, 82, payload).await {
                                                    Ok(()) => println!("  → published rsp_odmf_key on Oplus_Cast (signalling {ip}:{}, {})", crate::scp::odmf::SIGNAL_PORT, app.unwrap_or("whole screen")),
                                                    Err(e) => println!("  ! publish rsp_odmf_key: {e:#}"),
                                                }
                                            }
                                            Err(e) => println!("  ! rsp_odmf_key: {e:#}"),
                                        } }
                                    }
                                }
                                Some(clip) = clip_rx.recv() => {
                                    if !crate::settings::get().share_clipboard || out.phone_enabled == Some(false) { continue; }
                                    if let (true, Ok(text), Some(c)) = (out.direct, std::str::from_utf8(&clip), cipher.as_mut()) {
                                        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
                                        let message = crate::scp::pcclip::text_message(text);
                                        let payload = crate::scp::dbr::topic_data("Oplus_MacConnect", &message, now);
                                        if payload.len() < 60_000 && send_dbr(&mut s, c, &mut dbr_msg_id, phone_id, 82, payload).await.is_ok() {
                                            out.pending = None;
                                            out.deadline = None;
                                            continue;
                                        }
                                    }
                                    out.pending = Some(clip);
                                    // Give the phone up to 5 s to wake Wi-Fi and publish IcdfStatus=Ready;
                                    // 1.5 s was losing the race (~1.6-2.0 s) and sending before Ready arrived.
                                    out.deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_millis(5000));
                                    if let Some(c) = cipher.as_mut() {
                                        let relay = crate::scp::pcclip::clipboard_init_relay("4C494E555801");
                                        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
                                        let payload = crate::scp::dbr::topic_data("Oplus_HeySynergy_PadConnect_CastMaterial", &relay, now);
                                        if let Err(e) = send_dbr(&mut s, c, &mut dbr_msg_id, phone_id, 82, payload).await {
                                            println!("  ! publish Init: {e:#}");
                                        } else {
                                            println!("  → published clipboard Init relay");
                                        }
                                    }
                                }
                                _ = async { tokio::time::sleep_until(files_deadline.unwrap()).await }, if files_deadline.is_some() => {
                                    let why = files.stalled();
                                    if let Some(o) = files.fail(why) { crate::phone_image::fetched(o); }
                                }
                                _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                                    out.deadline = None;
                                    println!("     (no Ready from phone within 5 s; proceeding anyway)");
                                    if let Some(c) = cipher.as_ref() {
                                        if let Err(e) = out.advance(&mut s, c, &mut svc).await { println!("  ! pc→phone: {e:#}"); }
                                    }
                                }
                            }
                        }
                    }
                    let mut buf = vec![0u8; 65536];
                    loop {
                        // Probe ports: nothing legitimate idles here for long.
                        let Ok(r) = tokio::time::timeout(std::time::Duration::from_secs(30), s.read(&mut buf)).await else { break };
                        match r {
                            Ok(0) => { println!("[{:>7.3}s] TCP :{port} {peer} closed", t0().elapsed().as_secs_f32()); break; }
                            Ok(n) => {
                                println!("[{:>7.3}s] TCP :{port} {peer} -> {n} bytes", t0().elapsed().as_secs_f32());
                                if crate::util::debug() {
                                    dump("   ", &buf[..n]);
                                }
                                // SDP probe (`QUERY * HTTP/1.1`, MAN "sdp/1"): answer like the phone's
                                // own probe server does, with an ANNOUNCE describing us.
                                if port == 10150 && buf[..n].starts_with(b"QUERY * HTTP/1.1") {
                                    let vip = local_ip_for(peer.ip()).unwrap_or_else(cached_ip);
                                    let reply = sdp_announce(&String::from_utf8_lossy(&buf[..n]), &vip);
                                    println!("  → SDP ANNOUNCE ({} bytes)", reply.len());
                                    if let Err(e) = s.write_all(reply.as_bytes()).await {
                                        println!("  ! write: {e}");
                                    }
                                }
                            }
                            Err(e) => { println!("TCP :{port} {peer} error: {e}"); break; }
                        }
                    }
                });
            }
        });
    }
    let _ = t0();

    let mut ubuf = vec![0u8; 65536];
    let mut srx = shutdown_rx;
    loop {
        tokio::select! {
            r = udp.recv_from(&mut ubuf) => {
                let (n, peer) = r?;
                println!("[{:>7.3}s] UDP {peer} -> {n} bytes", t0().elapsed().as_secs_f32());
                if crate::util::debug() {
                    dump("   ", &ubuf[..n]);
                }
            }
            _ = srx.changed() => break,
        }
    }
    Ok(())
}

/// TCP keepalive on the phone's data channel: probes after 45 s of silence,
/// every 10 s, 5 misses = gone (~95 s, tolerating Android Wi-Fi power-save).
fn enable_keepalive(s: &tokio::net::TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = s.as_raw_fd();
    let set = |level: libc::c_int, opt: libc::c_int, v: libc::c_int| {
        // SAFETY: setsockopt on our own socket with a valid int option.
        unsafe { libc::setsockopt(fd, level, opt, (&v as *const libc::c_int).cast(), std::mem::size_of::<libc::c_int>() as libc::socklen_t) }
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 45);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 10);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 5);
}

/// Bounds how many connections (paired or not) we serve at once, so a flood
/// of idle connections can't exhaust memory or file descriptors.
struct ConnSlot;

static OPEN_CONNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const MAX_CONNS: usize = 64;

impl ConnSlot {
    fn take() -> Option<Self> {
        use std::sync::atomic::Ordering;
        let n = OPEN_CONNS.fetch_add(1, Ordering::SeqCst);
        if n >= MAX_CONNS {
            OPEN_CONNS.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(ConnSlot)
    }
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        OPEN_CONNS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn t0() -> &'static Instant {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    T0.get_or_init(Instant::now)
}

/// Private IPv4 `(addr, broadcast)` pairs across active non-loopback interfaces.
fn private_ipv4_interfaces() -> Vec<(std::net::Ipv4Addr, std::net::Ipv4Addr)> {
    use std::net::Ipv4Addr;
    let mut out = Vec::new();
    let mut ptr: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs populates `ptr` and is paired with freeifaddrs below.
    if unsafe { libc::getifaddrs(&mut ptr) } != 0 || ptr.is_null() {
        return out;
    }
    struct Guard(*mut libc::ifaddrs);
    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: freeing the list returned by getifaddrs.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
    let _guard = Guard(ptr);
    let mut cur = ptr;
    while !cur.is_null() {
        // SAFETY: walking non-null linked list entries from getifaddrs.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let flags = ifa.ifa_flags as i32;
        if (flags & libc::IFF_UP) == 0 || (flags & libc::IFF_LOOPBACK) != 0 || ifa.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: checking sa_family before casting to sockaddr_in.
        let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
        if family != libc::AF_INET {
            continue;
        }
        // SAFETY: family == AF_INET guarantees sockaddr_in layout.
        let addr_in = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
        let ip = Ipv4Addr::from(u32::from_be(addr_in.sin_addr.s_addr));
        if !ip.is_private() {
            continue;
        }
        let bcast = if !ifa.ifa_netmask.is_null()
            && unsafe { (*ifa.ifa_netmask).sa_family } as i32 == libc::AF_INET
        {
            // SAFETY: family == AF_INET guarantees sockaddr_in layout.
            let mask_in = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
            let mask = u32::from_be(mask_in.sin_addr.s_addr);
            Ipv4Addr::from((u32::from(ip) & mask) | !mask)
        } else {
            Ipv4Addr::new(ip.octets()[0], ip.octets()[1], ip.octets()[2], 255)
        };
        if !out.iter().any(|(existing, _)| *existing == ip) {
            out.push((ip, bcast));
        }
    }
    out
}

/// The local IPv4 address used to reach `target`.
fn local_ip_for(target: std::net::IpAddr) -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect(std::net::SocketAddr::new(target, 9)).ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then(|| ip.to_string())
}

/// Best local private IPv4 address for the pairing QR / SDP announcements.
fn local_ip() -> anyhow::Result<String> {
    if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if s.connect("192.0.2.1:9").is_ok() {
            if let Ok(addr) = s.local_addr() {
                if let std::net::IpAddr::V4(v4) = addr.ip() {
                    if v4.is_private() {
                        return Ok(v4.to_string());
                    }
                }
            }
        }
    }
    if let Some((ip, _)) = private_ipv4_interfaces().into_iter().next() {
        return Ok(ip.to_string());
    }
    let s = std::net::UdpSocket::bind("0.0.0.0:0")?;
    s.connect("192.0.2.1:9")?;
    Ok(s.local_addr()?.ip().to_string())
}

/// Whether a failed reconnect ended before the phone was contacted.
fn nobody_was_asked(e: &anyhow::Error) -> bool {
    e.is::<crate::scp::reverse::Unreachable>()
}

/// Tell saved phones where this PC is. Quiet until a phone has been paired:
/// the announcement carries the PC's name.
async fn send_sdp_announcements(sock: &UdpSocket) {
    let saved = list_paired_devices();
    if saved.is_empty() {
        return;
    }
    let default_ip = cached_ip();
    if !default_ip.is_empty() {
        let payload = sdp_announce("", &default_ip);
        for port in [SDP_PORT, SDP_SOURCE_PORT] {
            let _ = sock.send_to(payload.as_bytes(), (SDP_BROADCAST, port)).await;
        }
    }
    for (ip, bcast) in private_ipv4_interfaces() {
        let payload = sdp_announce("", &ip.to_string());
        for port in [SDP_PORT, SDP_SOURCE_PORT] {
            let _ = sock.send_to(payload.as_bytes(), (bcast, port)).await;
        }
    }
    for dev in saved {
        if let Ok(ip) = dev.peer_ip.parse::<std::net::IpAddr>() {
            let vip = local_ip_for(ip).unwrap_or_else(|| default_ip.clone());
            if !vip.is_empty() {
                let payload = sdp_announce("", &vip);
                for port in [SDP_PORT, SDP_SOURCE_PORT] {
                    let _ = sock.send_to(payload.as_bytes(), (ip, port)).await;
                }
            }
        }
    }
}

const NO_BT_MAC: &str = "00:00:00:00:00:00";

async fn refresh_pairing_qr(
    mut advertised_ip: Option<String>,
    pinned: bool,
    device_id: &str,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    use std::time::Duration;
    const BT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);
    let mut bt = NO_BT_MAC.to_owned();
    let mut pending_bt = true;
    // BlueZ can take a full D-Bus timeout at login. Wi-Fi pairing already
    // works with the placeholder; only enrich the QR if BlueZ replies.
    let lookup = tokio::time::timeout(BT_LOOKUP_TIMEOUT, bt_mac());
    tokio::pin!(lookup);
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            result = &mut lookup, if pending_bt => {
                pending_bt = false;
                match result {
                    Ok(Ok(mac)) if mac != NO_BT_MAC => {
                        bt = mac;
                        if let Some(ip) = &advertised_ip {
                            emit_qr_for_ip(ip, device_id, &bt);
                        }
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => tracing::debug!("Bluetooth address unavailable; using Wi-Fi pairing: {e}"),
                    Err(e) => tracing::debug!("Bluetooth address lookup timed out; using Wi-Fi pairing: {e}"),
                }
                if pinned {
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(2)), if !pinned => {
                if let Ok(ip) = local_ip() {
                    if advertised_ip.as_deref() != Some(ip.as_str()) {
                        *CURRENT_IP.lock().unwrap_or_else(|p| p.into_inner()) = Some(ip.clone());
                        println!("  ★ network address updated to {ip} — refreshing QR");
                        emit_qr_for_ip(&ip, device_id, &bt);
                        advertised_ip = Some(ip);
                        RECONNECT_WAKE.notify_one();
                        ANNOUNCE_WAKE.notify_one();
                        if !pending_bt && bt == NO_BT_MAC {
                            lookup.set(tokio::time::timeout(BT_LOOKUP_TIMEOUT, bt_mac()));
                            pending_bt = true;
                        }
                    }
                }
            }
        }
    }
}

async fn bt_mac() -> anyhow::Result<String> {
    let session = bluer::Session::new().await?;
    Ok(session.default_adapter().await?.address().await?.to_string())
}

/// The pairing QR as an SVG file in the private runtime dir (for the CLI).
fn save_qr(svg: &str) -> anyhow::Result<std::path::PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = crate::util::private_dir()?.join("pairing-qr.svg");
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(svg.as_bytes())?;
    Ok(path)
}

/// Answer the data channel's KSC AUTH_REQUEST using the key saved at pairing.
async fn answer_auth(s: &mut (impl tokio::io::AsyncWrite + Unpin), m: &[u8]) -> anyhow::Result<(crate::scp::epi::AppCipher, [u8; 8], String)> {
    use crate::scp::epi;
    let r = epi::parse_auth_request(m)?;
    let dev = hex::encode_upper(r.device_id);
    let path = pairing_dir()?.join(format!("pairing-{dev}.json"));
    let rec: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let ksc = hex::decode(rec["ksc"].as_str().unwrap_or_default())?;
    println!("     AUTH_REQUEST from {dev} alias {} tc {}", hex::encode(r.ksc_alias), r.tc);
    anyhow::ensure!(epi::check_auth_request(&ksc, &r), "phone's MAC does not match our KSC ({})", path.display());
    println!("     phone MAC ok (KSC matches)");
    let qs: [u8; 8] = rand::random();
    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64;
    let (resp, confirm, _session) = epi::build_auth_response(&ksc, &r, qs, ts);
    println!("  → AUTH_RESPONSE {} (expect CONFIRM mac {})", hex::encode(&resp), hex::encode(confirm));
    epi::write_msg(s, &resp).await?;
    Ok((epi::AppCipher::new(&ksc, r.qc, qs), confirm, dev))
}

/// One frame on a service data session (e.g. clipboard channel 104):
/// ACK it, decrypt, reassemble ICDF frames and answer `copyToClip`.
async fn handle_service_frame(
    s: &mut (impl tokio::io::AsyncWrite + Unpin),
    sid: u16,
    st: &mut crate::scp::icdf::SessionState,
    body: &[u8],
    peer: std::net::IpAddr,
    files: &mut crate::scp::phonefile::PhoneFiles,
) -> anyhow::Result<()> {
    use crate::scp::{epi, icdf};
    anyhow::ensure!(body.len() >= 3, "short service frame");
    let tl_seq = u16::from_be_bytes([body[0], body[1]]);
    let flags = body[2];
    // The phone always encrypts service data; plaintext would be injected.
    anyhow::ensure!(flags & 4 != 0, "unencrypted frame on session {sid}; dropped");
    epi::write_msg(s, &icdf::ack_frame(sid, tl_seq)).await?;
    let plain = st.cipher.decrypt(&body[3..])?.1;
    println!("     ↳ session {sid} tlSeq {tl_seq} flags {flags:#04x} (ACKed) plain {} bytes", plain.len());
    for f in st.feed(&plain) {
        match icdf::parse_frame(&f) {
            None => {
                // OPPO Share's win channel: gzip-compressed UTF-8 text messages.
                let text = if f.starts_with(&[0x1f, 0x8b]) {
                    use std::io::Read;
                    let mut out = String::new();
                    // Cap the inflated size: a tiny gzip can expand to gigabytes.
                    match flate2::read::GzDecoder::new(&f[..]).take(8 << 20).read_to_string(&mut out) {
                        Ok(_) => out,
                        Err(e) => format!("<gunzip failed: {e}>"),
                    }
                } else {
                    String::from_utf8_lossy(&f).to_string()
                };
                // Can carry the phone-issued TLS client key: summary only unless debugging.
                if crate::util::debug() {
                    println!("  ★ OSHARE msg ({} bytes): {}", f.len(), text.chars().take(400).collect::<String>());
                } else {
                    let api = serde_json::from_str::<serde_json::Value>(&text).ok().and_then(|v| v["api"].as_str().map(str::to_string));
                    println!("  ★ OSHARE msg ({} bytes) {}", f.len(), api.unwrap_or_default());
                }
                if let Some(answer) = crate::scp::oshare::on_win_message(&text, peer) {
                    // Plain UTF-8, like serverstart: the phone doesn't gunzip.
                    let frame = st.wrap(sid, answer.as_bytes())?;
                    epi::write_msg(s, &frame).await?;
                    println!("  → told OPPO Share that we take whole folders");
                }
            }
            Some(ev) => {
                if crate::util::debug() {
                    println!("     ↳ ICDF {ev:?}");
                }
                match ev {
                    icdf::Event::Other { stream, cmd, body } if files.is_session(sid) => {
                        if let Some(o) = files.on_frame(stream, cmd, &body) {
                            crate::phone_image::fetched(o);
                        }
                    }
                    icdf::Event::Head { stream, method } => {
                        st.methods.insert(stream, method);
                    }
                    icdf::Event::Data { stream, msg, .. } if st.methods.get(&stream).is_some_and(|m| m.contains("writeFile")) => {
                        let fd = icdf::parse_file_data(&msg);
                        if !st.files.contains_key(&stream) {
                            let dir = icdf::download_dir();
                            std::fs::create_dir_all(&dir)?;
                            let path = icdf::target_path(&dir, &fd.info);
                            println!("  ★ FILE from phone: info {:?} length {} flag {} uri {:?} → {}", fd.info, fd.length, fd.flag, fd.uri, path.display());
                            // create_new = O_EXCL: never follow a planted symlink or overwrite.
                            let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
                            st.files.insert(stream, icdf::FileRecv { path, file, total: fd.length, written: 0 });
                        }
                        let fr = st.files.get_mut(&stream).unwrap();
                        // The phone always sends its whole 400 KB buffer; cut at the declared length.
                        let want = if fr.total > 0 { (fr.total - fr.written).clamp(0, fd.buffer.len() as i64) as usize } else { fd.buffer.len() };
                        use std::io::Write;
                        fr.file.write_all(&fd.buffer[..want])?;
                        fr.written += want as i64;
                        println!("     ↳ file chunk {} bytes (kept {want}), {}/{}", fd.buffer.len(), fr.written, fr.total);
                    }
                    icdf::Event::Data { stream, msg, .. } => {
                        let method = st.methods.get(&stream).cloned().unwrap_or_default();
                        if method.contains("copyToClip") || method.is_empty() {
                            let (data, feature, uris) = icdf::parse_clip_data(&msg);
                            tracing::debug!("Phone clipboard: feature {feature}, {uris} URIs, {} bytes", data.len());
                            if crate::clipboard::image_type(&data).is_some() {
                                crate::phone_image::receive(data, false);
                            } else if feature == 0 && uris == 0 {
                                if let Ok(text) = String::from_utf8(data) {
                                    crate::scp::pcclip::receive_text(text).await;
                                }
                            }
                        }
                    }
                    icdf::Event::HalfClose { stream } if st.files.contains_key(&stream) => {
                        let fr = st.files.remove(&stream).unwrap();
                        println!("  ★ FILE saved: {} ({} of {} bytes)", fr.path.display(), fr.written, fr.total);
                        let image = fr.total == fr.written && crate::phone_image::received_file(&fr.path);
                        if !image && !crate::desktop::window_open() {
                            let name = fr.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            crate::util::desktop_notify(
                                &crate::i18n::t("notify.received", &[]),
                                &crate::i18n::t("notify.received_body", &[("what", &name)]),
                            );
                        }
                        let d = st.wrap(sid, &icdf::data_frame(stream, icdf::CMD_SERVER_DATA_TO_CLIENT, 0, &icdf::file_status_proto(0, fr.written)))?;
                        epi::write_msg(s, &d).await?;
                        let c = st.wrap(sid, &icdf::frame(stream, icdf::CMD_CLOSE_TO_CLIENT, &[0, 0, 0, 0, 0]))?;
                        epi::write_msg(s, &c).await?;
                    }
                    icdf::Event::HalfClose { stream } => {
                        // Reply: Result { status: 0 } (empty proto3 message), then close OK.
                        let d = st.wrap(sid, &icdf::data_frame(stream, icdf::CMD_SERVER_DATA_TO_CLIENT, 0, &[]))?;
                        epi::write_msg(s, &d).await?;
                        let c = st.wrap(sid, &icdf::frame(stream, icdf::CMD_CLOSE_TO_CLIENT, &[0, 0, 0, 0, 0]))?;
                        epi::write_msg(s, &c).await?;
                        println!("  → ICDF Result + close on stream {stream}");
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// The connected phone's cast trigger, for the app's "Start screen cast".
static CAST_REQ: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<CastEv>>> = std::sync::Mutex::new(None);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CastInputMode {
    pub ready: bool,
    generation: u64,
}

impl CastInputMode {
    fn set_ready(&mut self, ready: bool) {
        if self.ready != ready {
            self.ready = ready;
            self.generation = self.generation.wrapping_add(1);
        }
    }
}

#[derive(Clone)]
pub struct CastInput {
    tx: tokio::sync::mpsc::UnboundedSender<CastEv>,
    pub mode: tokio::sync::watch::Receiver<CastInputMode>,
}

impl CastInput {
    pub fn open(&self, id: u64) {
        if self.tx.send(CastEv::OpenInput(id)).is_err() {
            tracing::warn!("Could not register native cast input: phone disconnected");
        }
    }

    pub fn close(&self, id: u64) {
        let _ = self.tx.send(CastEv::CloseInput(id));
    }

    pub fn commit(&self, id: u64, mode: CastInputMode, live: std::sync::Arc<std::sync::atomic::AtomicBool>, text: &str) {
        if text.is_empty() {
            return;
        }
        if text.len() > 4096 {
            tracing::warn!("Native cast input exceeds 4096 UTF-8 bytes");
        } else if self.tx.send(CastEv::CommitInput(id, mode, live, text.into())).is_err() {
            tracing::warn!("Could not send native cast text: phone disconnected");
        }
    }
}

fn cast_input_payload(text: Option<&str>) -> String {
    use serde_json::json;
    let (key, message) = match text {
        Some(text) => ("key_events", json!({"msg_type": 23, "msg_body": text})),
        None => ("input_service", json!({})),
    };
    json!({"key": key, "value": message.to_string()}).to_string()
}

async fn publish_cast_input(
    s: &mut (impl tokio::io::AsyncWrite + Unpin),
    cipher: &mut crate::scp::epi::AppCipher,
    msg_id: &mut u16,
    phone: [u8; 6],
    now: u64,
    text: Option<&str>,
) -> anyhow::Result<()> {
    let payload = crate::scp::dbr::topic_data("Oplus_Cast", &cast_input_payload(text), now);
    send_dbr(s, cipher, msg_id, phone, 82, payload).await
}

fn cast_input_ready(topic: &str, message: &serde_json::Value) -> Option<bool> {
    if topic != "Oplus_Cast" || message["key"] != "input_service" {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(message["value"].as_str()?).ok()?;
    match value["msg_cmd"].as_str()? {
        "synergy_pc_input_mode_start" => Some(true),
        "synergy_pc_input_mode_stop" => Some(false),
        _ => None,
    }
}

/// Ask the connected phone to start casting (as if Screencast was tapped on it).
/// `app`: a package name to cast just that app; `None` for the whole screen.
pub fn request_cast(app: Option<String>) -> anyhow::Result<()> {
    let tx = CAST_REQ.lock().unwrap().clone().ok_or_else(|| anyhow::anyhow!("{}", crate::i18n::t("error.no_phone", &[])))?;
    let ev = match app {
        Some(a) => {
            // Package names only (letters, digits, '_' and '.'); this goes to the phone.
            anyhow::ensure!(crate::scp::phoneapps::valid_package(&a), "{}", crate::i18n::t("error.bad_package", &[("name", &a)]));
            CastEv::StartApp(a)
        }
        None => CastEv::Start,
    };
    tx.send(ev).map_err(|_| anyhow::anyhow!("{}", crate::i18n::t("error.cast_closed", &[])))
}

/// Emits Disconnected when the active authenticated data channel goes away.
struct ConnGuard {
    id: u64,
    peer: String,
    up: bool,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        if self.up
            && ACTIVE_CONN_ID
                .compare_exchange(
                    self.id,
                    0,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_ok()
        {
            *CAST_REQ.lock().unwrap_or_else(|p| p.into_inner()) = None;
            crate::events::emit(crate::events::Event::Disconnected);
        }
    }
}

/// `batteryInfo` (Oplus_MacConnect): `{"batteryLevel":31,"batteryCharging":1}`.
fn parse_battery(payload: &str) -> Option<(u8, bool)> {
    let outer: serde_json::Value = serde_json::from_str(payload).ok()?;
    let msg: serde_json::Value = serde_json::from_str(outer["dbs_msg_payload"].as_str()?).ok()?;
    if msg["key"] != "batteryInfo" {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(msg["value"].as_str()?).ok()?;
    Some((v["batteryLevel"].as_u64()?.min(100) as u8, v["batteryCharging"].as_u64() == Some(1)))
}

/// Apps the app can offer for single-app casting (see `events::Event::Apps`).
#[derive(Default)]
struct KnownApps {
    /// From the phone's `all_recent_app`, most recent first.
    recent: Vec<String>,
    /// Package → label, and order of first sight, from notifications.
    names: std::collections::HashMap<String, String>,
    notified: Vec<String>,
    /// The phone's full list of apps that can be cast on their own (names,
    /// icons), sorted by name; empty until the phone's app server answers.
    all: Vec<crate::scp::phoneapps::AppInfo>,
}

static KNOWN_APPS: std::sync::Mutex<Option<KnownApps>> = std::sync::Mutex::new(None);

impl KnownApps {
    /// Recent apps first, then the rest. With the phone's full list, only
    /// apps on it (the others can't be cast alone) and all of them, by name;
    /// without it, apps seen in notifications.
    fn list(&self) -> Vec<crate::events::PhoneApp> {
        use crate::events::PhoneApp;
        let mut seen = std::collections::HashSet::new();
        if !self.all.is_empty() {
            let by_pkg: std::collections::HashMap<&str, &crate::scp::phoneapps::AppInfo> =
                self.all.iter().map(|a| (a.pkg.as_str(), a)).collect();
            let recent = self.recent.iter().filter_map(|p| by_pkg.get(p.as_str()).copied()).map(|a| (a, true));
            let rest = self.all.iter().map(|a| (a, false));
            return recent
                .chain(rest)
                .filter(|(a, _)| seen.insert(a.pkg.as_str()))
                .map(|(a, recent)| PhoneApp { pkg: a.pkg.clone(), name: a.name.clone(), icon: a.icon.clone(), recent })
                .collect();
        }
        let recent: std::collections::HashSet<&str> = self.recent.iter().map(String::as_str).collect();
        self.recent
            .iter()
            .chain(self.notified.iter())
            .filter(|p| seen.insert(p.as_str()))
            .map(|p| PhoneApp {
                pkg: p.clone(),
                name: self.names.get(p).cloned().unwrap_or_default(),
                icon: String::new(),
                recent: recent.contains(p.as_str()),
            })
            .collect()
    }
}

/// Update the known apps and tell the app window if the list changed.
fn update_apps(f: impl FnOnce(&mut KnownApps)) {
    let mut g = KNOWN_APPS.lock().unwrap_or_else(|p| p.into_inner());
    let k = g.get_or_insert_with(Default::default);
    let before = k.list();
    f(k);
    let after = k.list();
    if after != before {
        crate::events::emit(crate::events::Event::Apps { apps: after });
    }
}

/// `all_recent_app` (Oplus_MacConnect): `{"all_recent_app_list":["pkg", …]}`.
fn parse_recent_apps(payload: &str) -> Option<Vec<String>> {
    let outer: serde_json::Value = serde_json::from_str(payload).ok()?;
    let msg: serde_json::Value = serde_json::from_str(outer["dbs_msg_payload"].as_str()?).ok()?;
    if msg["key"] != "all_recent_app" {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(msg["value"].as_str()?).ok()?;
    Some(v["all_recent_app_list"].as_array()?.iter().filter_map(|p| p.as_str().map(str::to_string)).collect())
}

/// `HeySynergy_Notification_Add` from System UI: (app, title, text, package).
fn parse_notification(payload: &str) -> Option<(String, String, String, String)> {
    let outer: serde_json::Value = serde_json::from_str(payload).ok()?;
    let msg: serde_json::Value = serde_json::from_str(outer["dbs_msg_payload"].as_str()?).ok()?;
    if msg["key"] != "HeySynergy_Notification_Add" {
        return None;
    }
    let n: serde_json::Value = serde_json::from_str(msg["value"].as_str()?).ok()?;
    let s = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    let app = Some(s(&n["headerView"]["label"])).filter(|a| !a.is_empty()).unwrap_or_else(|| s(&n["pkgName"]));
    let title = s(&n["contractedChild"]["contractedTitle"]);
    let text = s(&n["contractedChild"]["contractedContent"]);
    (!title.is_empty() || !text.is_empty()).then_some((app, title, text, s(&n["pkgName"])))
}

/// Tells new notifications from old ones. When it connects, the phone sends
/// everything already in its notification shade in one go; that burst is
/// skipped, and what comes after it is shown.
struct Backlog {
    /// When we asked for notifications on this connection.
    asked: Option<std::time::Instant>,
    /// The last one that belonged to the burst.
    last: Option<std::time::Instant>,
    over: bool,
}

static BACKLOG: std::sync::Mutex<Backlog> = std::sync::Mutex::new(Backlog::new());

impl Backlog {
    /// The burst starts within this long of asking…
    const START: std::time::Duration = std::time::Duration::from_secs(4);
    /// …ends at the first pause this long…
    const PAUSE: std::time::Duration = std::time::Duration::from_secs(2);
    /// …and never hides anything for longer than this.
    const MAX: std::time::Duration = std::time::Duration::from_secs(20);

    const fn new() -> Self {
        Self { asked: None, last: None, over: false }
    }

    /// Whether a notification arriving `now` is a new one.
    fn is_new(&mut self, now: std::time::Instant) -> bool {
        if self.over {
            return true;
        }
        let Some(asked) = self.asked else { return false };
        let quiet = (asked + Self::START).max(self.last.map_or(asked, |l| l + Self::PAUSE));
        if now >= quiet.min(asked + Self::MAX) {
            self.over = true;
            return true;
        }
        self.last = Some(now);
        false
    }
}

/// Pop the phone's notification up on the Linux desktop.
fn show_desktop_notification(app: &str, title: &str, text: &str) {
    let summary = if title.is_empty() { app.to_string() } else { format!("{app}: {title}") };
    crate::util::desktop_notify(&summary, text);
}

/// Screen-cast steps for the connection loop.
#[derive(Clone)]
enum CastEv {
    /// Publish pcAbility (phone then offers Screencast for this PC).
    Ability,
    /// Publish rsp_odmf_key (phone starts casting the whole screen).
    Start,
    /// Publish rsp_odmf_key with component_name: cast just this app (package).
    StartApp(String),
    /// Ask System UI to forward notifications (not cast-related, same queue).
    Notifications,
    OpenInput(u64),
    CloseInput(u64),
    CommitInput(u64, CastInputMode, std::sync::Arc<std::sync::atomic::AtomicBool>, String),
}

/// What a DataBus message asks the connection loop to do.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DbEv {
    None,
    /// Phone is Ready for our clipboard.
    ClipReady,
    ClipState(bool),
    DirectClip,
    /// A screenshot was taken on the phone: fetch it.
    Screenshot(crate::scp::phonefile::Wanted),
    /// `MaterialFlow_InitIcdf`: the phone's file service can read files now.
    FilesReady,
    /// Screencast tapped on the phone (`phone_start_mirror`).
    StartMirror,
    /// The phone's app-list HTTP server is up on this port (`http_msg`).
    AppServer(u16),
    CastInput(bool),
}

/// Decrypt + log a DataBus (session 8) message; answer a router HELLO with ours.
async fn handle_databus(
    s: &mut (impl tokio::io::AsyncWrite + Unpin),
    c: &mut crate::scp::epi::AppCipher,
    next_id: &mut u16,
    body: &[u8],
) -> anyhow::Result<DbEv> {
    use crate::scp::{dbr, epi};
    anyhow::ensure!(body.len() > 3, "short databus frame");
    let (flags, id) = (body[0], u16::from_be_bytes([body[1], body[2]]));
    // The phone encrypts DataBus traffic; a plaintext frame is never acted
    // on (it could be injected). Say what it was, to learn if one matters.
    if flags & 4 == 0 {
        let what = dbr::RouterMsg::parse(&body[3..]).map(|m| {
            let v: serde_json::Value = serde_json::from_slice(&m.payload).unwrap_or_default();
            format!("router type {}, {}", m.msg_type, v["dbs_msg_topic"]["dbs_topic_name"].as_str().or(v["dbs_msg_type"].as_str()).unwrap_or("?"))
        });
        println!("  ! unencrypted DataBus frame ({}), {} bytes; dropped", what.unwrap_or_else(|e| format!("unparsed: {e}")), body.len());
        return Ok(DbEv::None);
    }
    let plain = c.decrypt(&body[3..])?.1;
    let m = dbr::RouterMsg::parse(&plain)?;
    if crate::util::debug() {
        println!(
            "     DBR id {id} flags {flags:#04x}: type {} v{} {} -> {} route {:?} payload {}",
            m.msg_type, m.version, dbr::hex_id(&m.source), dbr::hex_id(&m.destination),
            m.route.iter().map(dbr::hex_id).collect::<Vec<_>>(), String::from_utf8_lossy(&m.payload)
        );
    } else {
        // Payloads carry notification text etc.: just say what kind it is.
        let v: serde_json::Value = serde_json::from_slice(&m.payload).unwrap_or_default();
        let key = databus_message(&String::from_utf8_lossy(&m.payload)).and_then(|d| d["key"].as_str().map(str::to_string));
        println!(
            "     DBR id {id} type {} {} {}",
            m.msg_type,
            v["dbs_msg_topic"]["dbs_topic_name"].as_str().or(v["dbs_msg_type"].as_str()).unwrap_or(""),
            key.unwrap_or_default()
        );
    }
    // Clipboard handshake: phone publishes IcdfStatus=Init on Oplus_PcConnect;
    // the receiver answers IcdfStatus=Ready, then the phone calls copyToClip.
    let text = String::from_utf8_lossy(&m.payload).to_string();
    if let Some(recent) = parse_recent_apps(&text) {
        update_apps(|k| k.recent = recent);
    }
    if let Some((app, title, body, pkg)) = parse_notification(&text) {
        println!("  ★ phone notification from {app}");
        if !pkg.is_empty() {
            let (pkg2, app2) = (pkg.clone(), app.clone());
            update_apps(move |k| {
                if !k.notified.contains(&pkg2) {
                    k.notified.push(pkg2.clone());
                }
                if !app2.is_empty() && app2 != pkg2 {
                    k.names.insert(pkg2, app2);
                }
            });
        }
        if BACKLOG.lock().unwrap_or_else(|p| p.into_inner()).is_new(std::time::Instant::now()) {
            show_desktop_notification(&app, &title, &body);
            crate::events::emit(crate::events::Event::Notification { app, title, text: body });
        } else {
            println!("     (was already on the phone; not shown)");
        }
    }
    if let Some((level, charging)) = parse_battery(&text) {
        println!("  ★ phone battery {level}%{}", if charging { " (charging)" } else { "" });
        crate::events::emit(crate::events::Event::Battery { level, charging });
    }
    // Matched on the parsed message key, never on substrings: notification
    // text (which anyone can send to the phone) is in these payloads too.
    let inner = databus_message(&text);
    if let Some(msg) = inner.as_ref() {
        let outer: serde_json::Value = serde_json::from_str(&text)?;
        let topic = outer["dbs_msg_topic"]["dbs_topic_name"].as_str().unwrap_or_default();
        if let Some(ready) = cast_input_ready(topic, msg) {
            return Ok(DbEv::CastInput(ready));
        }
        if matches!(topic, "Oplus_MacConnect" | "Oplus_PcConnect") {
            // Its value is the bare word "InitIcdf", not JSON.
            if msg["key"] == "MaterialFlow_InitIcdf" {
                return Ok(DbEv::FilesReady);
            }
            if let Some(value) = msg["value"].as_str().and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok()) {
                match msg["key"].as_str() {
                    Some("switchStatus" | "clipboard_state_active") => {
                        let flag = if msg["key"] == "switchStatus" { &value["Notice_ClipBoard"] } else { &value["state"] };
                        if !flag.is_null() {
                            return Ok(DbEv::ClipState(flag == 1 || flag == "1" || flag == true));
                        }
                    }
                    Some("clipboard_data") if crate::settings::get().share_clipboard => {
                        if let Some(text) = value["data"]["text"]["content"].as_str() {
                            crate::scp::pcclip::receive_text(text.to_owned()).await;
                            return Ok(DbEv::DirectClip);
                        }
                    }
                    Some("MaterialFlow") => {
                        if let Some(wanted) = crate::phone_image::material(&value) {
                            return Ok(DbEv::Screenshot(wanted));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let status = inner.as_ref().and_then(icdf_status);
    let ready = status.as_deref() == Some("Ready");
    if status.as_deref() == Some("Init") {
        let me6: [u8; 6] = hex::decode("4C494E555801")?.try_into().unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64;
        let relay = dbr::clipboard_ready_relay("4C494E555801");
        let reply = dbr::RouterMsg {
            sender: me6,
            seq: now,
            source: me6,
            destination: m.source,
            route: vec![m.source],
            payload: dbr::topic_data("Oplus_HeySynergy_PadConnect_CastMaterial", &relay, now),
            ..m.clone()
        };
        *next_id = next_id.wrapping_add(1).max(1);
        let mut frame = dbr::databus_header(*next_id).to_vec();
        frame.extend_from_slice(&c.encrypt(&reply.encode())?);
        epi::write_msg(s, &epi::session_frame(dbr::DATABUS_SESSION, &frame)).await?;
        println!("  ★ clipboard Init seen → published Ready relay on CastMaterial: {relay}");
    }
    if m.msg_type == dbr::MSG_HELLO {
        let me: [u8; 6] = hex::decode("4C494E555801")?.try_into().unwrap();
        let reply = dbr::RouterMsg {
            sender: me,
            seq: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64,
            source: me,
            destination: m.source,
            msg_type: dbr::MSG_HELLO,
            version: m.version,
            short: m.short,
            route: vec![m.source],
            extra: vec![],
            payload: dbr::hello_payload("4C494E555801", &crate::settings::pc_name()),
        };
        *next_id = next_id.wrapping_add(1).max(1);
        let mut frame = dbr::databus_header(*next_id).to_vec();
        frame.extend_from_slice(&c.encrypt(&reply.encode())?);
        let f = epi::session_frame(dbr::DATABUS_SESSION, &frame);
        println!("  → DBR HELLO ({} bytes): {}", f.len(), String::from_utf8_lossy(&reply.payload));
        epi::write_msg(s, &f).await?;
        // Then subscribe to the PC topics, as router types 82 and 42 like the phone does.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64;
        for ty in [82u8, 42u8] {
            let sync = dbr::RouterMsg {
                msg_type: ty,
                seq: now + ty as u64,
                payload: dbr::topic_sync_payload("4C494E555801", now),
                ..reply.clone()
            };
            *next_id = next_id.wrapping_add(1).max(1);
            let mut frame = dbr::databus_header(*next_id).to_vec();
            frame.extend_from_slice(&c.encrypt(&sync.encode())?);
            epi::write_msg(s, &epi::session_frame(dbr::DATABUS_SESSION, &frame)).await?;
            println!("  → DBR topic sync (type {ty}): sub {:?}", dbr::PC_SUB_TOPICS);
        }
    }
    if let Some(port) = crate::scp::phoneapps::parse_http_msg(&text) {
        return Ok(DbEv::AppServer(port));
    }
    let start_mirror = inner.as_ref().is_some_and(|m| m["key"] == "phone_start_mirror");
    Ok(if ready { DbEv::ClipReady }
       else if start_mirror { DbEv::StartMirror }
       else { DbEv::None })
}

/// The DataBus message (`dbs_msg_payload`, a JSON string) inside a router payload.
fn databus_message(text: &str) -> Option<serde_json::Value> {
    let outer: serde_json::Value = serde_json::from_str(text).ok()?;
    match &outer["dbs_msg_payload"] {
        serde_json::Value::String(s) => serde_json::from_str(s).ok(),
        _ => None,
    }
}

/// `IcdfStatus` of a clipboard handshake message: the phone sends
/// `{"key":"IcdfStatus","value":"Init"}` (`ClipBoardDataBusScene.publishClipMsg`);
/// relays are a list of such pairs.
fn icdf_status(m: &serde_json::Value) -> Option<String> {
    let pair = |p: &serde_json::Value| (p["key"] == "IcdfStatus").then(|| p["value"].as_str().map(str::to_string)).flatten();
    match m {
        serde_json::Value::Array(items) => items.iter().find_map(pair),
        _ => pair(m),
    }
}

/// Send one encrypted DataBus router message to the phone.
async fn send_dbr(
    s: &mut (impl tokio::io::AsyncWrite + Unpin),
    c: &mut crate::scp::epi::AppCipher,
    next_id: &mut u16,
    phone: [u8; 6],
    msg_type: u8,
    payload: Vec<u8>,
) -> anyhow::Result<()> {
    use crate::scp::{dbr, epi};
    let me: [u8; 6] = hex::decode("4C494E555801")?.try_into().unwrap();
    let msg = dbr::RouterMsg {
        sender: me,
        seq: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64,
        source: me,
        destination: phone,
        msg_type,
        version: 7,
        short: 0x0100,
        route: vec![phone],
        extra: vec![],
        payload,
    };
    *next_id = next_id.wrapping_add(1).max(1);
    let mut frame = dbr::databus_header(*next_id).to_vec();
    frame.extend_from_slice(&c.encrypt(&msg.encode())?);
    epi::write_msg(s, &epi::session_frame(dbr::DATABUS_SESSION, &frame)).await
}

/// Our connection to OPPO Share's `app:oshare.win.agent` provider on the phone.
#[derive(Default)]
struct WinChan {
    queried: bool,
    session: Option<u16>,
    sessions: Vec<u16>,
    accepted: bool,
    server_port: Option<u16>,
}

/// State of an outgoing (PC → phone) clipboard transfer.
#[derive(Default)]
struct OutClip {
    pending: Option<Vec<u8>>,
    phone_enabled: Option<bool>,
    direct: bool,
    deadline: Option<tokio::time::Instant>,
    phone_provider: Option<u16>,
    phone_consumer: Option<u16>,
    session: Option<u16>,
    accepted: bool,
    configured: bool,
    stream: u16,
}

impl OutClip {
    /// Move the transfer forward as far as currently possible.
    async fn advance(
        &mut self,
        s: &mut (impl tokio::io::AsyncWrite + Unpin),
        c: &crate::scp::epi::AppCipher,
        svc: &mut std::collections::HashMap<u16, crate::scp::icdf::SessionState>,
    ) -> anyhow::Result<()> {
        use crate::scp::{epi, icdf, pcclip};
        if !crate::settings::get().share_clipboard || self.phone_enabled == Some(false) {
            self.pending = None;
            self.deadline = None;
            return Ok(());
        }
        let Some(text) = self.pending.clone() else { return Ok(()) };
        let Some(provider) = self.phone_provider else {
            let q = epi::session_frame(epi::CAPEX_SESSION, &pcclip::capex_query_for(&[pcclip::PROFILE]));
            println!("  → CapEx query for the phone's clipboard provider");
            return epi::write_msg(s, &q).await;
        };
        let Some(sid) = self.session else {
            let (a, b) = (700 + (rand::random::<u16>() % 300), 0u16);
            let sessions = [a, a + 1 + b];
            let req = pcclip::service_conn_request(provider, epi::CLIPBOARD_AGENT_ID, &sessions, &[104, 110]);
            println!("  → service connection request to phone agent {provider}: sessions {sessions:?}");
            self.session = Some(sessions[0]);
            self.accepted = false;
            self.configured = false;
            svc.insert(sessions[0], icdf::SessionState::new(c.fresh()));
            return epi::write_msg(s, &epi::session_frame(epi::SERVICE_SESSION, &req)).await;
        };
        if !self.accepted {
            return Ok(()); // wait for the phone's type-2 answer
        }
        let st = svc.entry(sid).or_insert_with(|| icdf::SessionState::new(c.fresh()));
        if !self.configured {
            let f = st.wrap(sid, &pcclip::icdf_config())?;
            epi::write_msg(s, &f).await?;
            self.configured = true;
        }
        self.stream = self.stream.wrapping_add(1).max(1);
        let stream = self.stream;
        for frame in [
            pcclip::icdf_head(stream),
            icdf::data_frame(stream, icdf::CMD_DATA_TO_SERVER, 0, &pcclip::clip_data_proto(&text)),
            icdf::frame(stream, icdf::CMD_HALF_CLOSE, &[]),
        ] {
            // EPI has a 16-bit message length. ICDF reassembles across messages.
            for part in frame.chunks(48 * 1024) {
                let f = st.wrap(sid, part)?;
                epi::write_msg(s, &f).await?;
            }
        }
        println!("  ★ sent clipboard to phone on session {sid} stream {stream} ({} bytes)", text.len());
        self.pending = None;
        Ok(())
    }
}

// ColorOS can send a QUERY and the binary HELLO on the same TCP
// connection. Keep the buffered reader across the protocol boundary.
async fn serve_control(stream: tokio::net::TcpStream, peer: std::net::SocketAddr) {
    use tokio::io::AsyncBufReadExt;
    let mut s = tokio::io::BufReader::new(stream);
    let vip = local_ip_for(peer.ip()).unwrap_or_else(cached_ip);
    let probe = async {
        while s.fill_buf().await?.first() == Some(&b'Q') {
            let mut query = Vec::new();
            while !query.ends_with(b"\r\n\r\n") {
                anyhow::ensure!(query.len() < 8192, "oversized query");
                query.push(s.read_u8().await?);
            }
            anyhow::ensure!(query.starts_with(b"QUERY "), "invalid SDP query");
            let reply = sdp_announce(&String::from_utf8_lossy(&query), &vip);
            s.write_all(reply.as_bytes()).await?;
        }
        anyhow::ensure!(!s.buffer().is_empty(), "probe closed");
        Ok::<_, anyhow::Error>(())
    };
    if !matches!(tokio::time::timeout(std::time::Duration::from_secs(15), probe).await, Ok(Ok(()))) {
        return;
    }
    let me = crate::scp::server::LocalIdentity {
        device_id: DEVICE_ID.to_string(),
        device_name: crate::settings::pc_name(),
        model_id: "B5339A".into(),
    };
    match crate::scp::server::accept(&mut s, &me).await {
        Ok(p) => {
            let cipher = Some(crate::scp::ukey2::SessionCipher::new(&p.ukey2));
            // A replacement key needs explicit approval.
            let trust = pairing_trust(&p);
            if trust == PairingTrust::New
                && !crate::approval::ask_pairing(&p.peer_sync.device_name, &p.peer_sync.model_id, peer.ip()).await
            {
                println!("  ✗ pairing with {:?} ({peer}) not allowed", p.peer_sync.device_name);
                crate::scp::server::observe(&mut s, cipher, None, 25, false).await;
                return;
            }
            match trust {
                PairingTrust::ExactKsc => {
                    println!("*** RECONNECTED saved device {:?} ({}) ***", p.peer_sync.device_name, p.peer_device_id);
                    let _ = touch_paired_peer(&p.peer_device_id, peer.ip());
                }
                PairingTrust::New => {
                    println!("\n*** PAIRED with {:?} ({}) ***", p.peer_sync.device_name, p.peer_device_id);
                    match save_pairing(&p, Some(peer.ip())) {
                        Ok(path) => {
                            println!("    key saved to {}", path.display());
                            ensure_primary_device();
                            emit_paired_devices();
                        }
                        Err(e) => println!("    could not save key: {e:#}"),
                    }
                }
            }
            println!("    watching what the phone sends next…");
            crate::scp::server::observe(&mut s, cipher, Some(peer.ip()), 120, true).await;
        }
        Err(e) => println!("  ✗ SCP handshake failed: {e:#}"),
    }
}

/// Reply to an SDP `QUERY` (or build a periodic UDP ANNOUNCE) describing us.
fn sdp_announce(query: &str, ip: &str) -> String {
    let header = |k: &str| {
        query.lines().find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_string())).unwrap_or_default()
    };
    let ad = header("AD:");
    let ad = if ad.is_empty() { "456564" } else { ad.as_str() };
    format!(
        "ANNOUNCE * HTTP/1.1\r\nMAN: \"sdp/1\"\r\nNS: scp.device\r\nDSP: 10151\r\nCSP: 10150\r\nDMS: 0\r\n\
         PDID: {DEVICE_ID}\r\nAD: {ad}\r\nDT: 6\r\nDN: {}\r\nVIRTUAL_IP: {ip}\r\nNSDATA: \r\n\r\n",
        // Checked: no line breaks (settings::PcName).
        crate::settings::pc_name()
    )
}

fn valid_device_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn pairing_dir() -> anyhow::Result<std::path::PathBuf> {
    Ok(std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/share")))
        .ok_or_else(|| anyhow::anyhow!("no HOME"))?
        .join("olink"))
}

fn write_pairing_json(dir: &std::path::Path, device_id: &str, rec: &serde_json::Value) -> anyhow::Result<std::path::PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    anyhow::ensure!(valid_device_id(device_id), "peer device id {device_id:?} is not hex; not saving");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let path = dir.join(format!("pairing-{device_id}.json"));
    // Written to a fresh temp file, then renamed over: an existing file keeps
    // no old (possibly wider) permissions and is never half-written.
    let tmp = dir.join(format!(".pairing-{device_id}.json.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(serde_json::to_string_pretty(rec)?.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

fn save_pairing(p: &crate::scp::server::Paired, peer_ip: Option<std::net::IpAddr>) -> anyhow::Result<std::path::PathBuf> {
    let dir = pairing_dir()?;
    let existing = std::fs::read(dir.join(format!("pairing-{}.json", p.peer_device_id)))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let ip_str = peer_ip
        .map(|ip| ip.to_string())
        .or_else(|| existing.as_ref().and_then(|v| v["peer_ip"].as_str().map(str::to_string)))
        .unwrap_or_default();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let rec = serde_json::json!({
        "peer_device_id": p.peer_device_id,
        "peer_name": p.peer_sync.device_name,
        "peer_model": p.peer_sync.model_id,
        "peer_ip": ip_str,
        "ksc": hex::encode(&p.ksc),
        "ksc_alias": hex::encode(&p.ksc_alias),
        "session_key": hex::encode(p.ukey2.session_key),
        "session_iv": hex::encode(p.ukey2.session_iv),
        "paired_at": now,
        "last_seen": now,
    });
    let path = write_pairing_json(&dir, &p.peer_device_id, &rec)?;
    ANNOUNCE_WAKE.notify_one();
    Ok(path)
}

fn touch_paired_peer(device_id: &str, peer_ip: std::net::IpAddr) -> anyhow::Result<()> {
    anyhow::ensure!(valid_device_id(device_id), "invalid device id");
    let dir = pairing_dir()?;
    let path = dir.join(format!("pairing-{device_id}.json"));
    let mut rec: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let ip_str = peer_ip.to_string();
    let changed = rec["peer_ip"].as_str() != Some(ip_str.as_str());
    rec["peer_ip"] = serde_json::Value::String(ip_str);
    rec["last_seen"] = serde_json::json!(now);
    write_pairing_json(&dir, device_id, &rec)?;
    ensure_primary_device();
    if changed {
        emit_paired_devices();
    }
    Ok(())
}

fn ensure_primary_device() {
    let mut s = crate::settings::get();
    let valid_current = s.primary_device_id.as_deref().is_some_and(|id| {
        valid_device_id(id)
            && pairing_dir().is_ok_and(|d| d.join(format!("pairing-{id}.json")).is_file())
    });
    if valid_current {
        return;
    }
    let next = list_paired_devices().into_iter().next().map(|d| d.device_id);
    if s.primary_device_id != next {
        s.primary_device_id = next;
        let _ = crate::settings::set(s);
    }
}

pub fn list_paired_devices() -> Vec<crate::events::PairedDevice> {
    let Ok(dir) = pairing_dir() else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
    let primary_id = crate::settings::get().primary_device_id;
    let mut items: Vec<(u64, crate::events::PairedDevice)> = rd
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let s = n.to_string_lossy();
            s.starts_with("pairing-") && s.ends_with(".json")
        })
        .filter_map(|e| {
            let v: serde_json::Value = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
            let device_id = v["peer_device_id"].as_str()?.to_string();
            if !valid_device_id(&device_id) {
                return None;
            }
            let ts = v["last_seen"].as_u64().or_else(|| v["paired_at"].as_u64()).unwrap_or(0);
            let primary = primary_id.as_deref() == Some(device_id.as_str());
            Some((
                ts,
                crate::events::PairedDevice {
                    device_id,
                    name: v["peer_name"].as_str().unwrap_or_default().to_string(),
                    model: v["peer_model"].as_str().unwrap_or_default().to_string(),
                    peer_ip: v["peer_ip"].as_str().unwrap_or_default().to_string(),
                    primary,
                },
            ))
        })
        .collect();
    items.sort_by(|(ts_a, a), (ts_b, b)| b.primary.cmp(&a.primary).then_with(|| ts_b.cmp(ts_a)));
    items.into_iter().map(|(_, d)| d).collect()
}

pub fn emit_paired_devices() {
    crate::events::emit(crate::events::Event::PairedDevices { devices: list_paired_devices() });
}

pub fn set_primary_device(device_id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(valid_device_id(device_id), "invalid device id");
    let path = pairing_dir()?.join(format!("pairing-{device_id}.json"));
    anyhow::ensure!(path.is_file(), "{}", crate::i18n::t("error.device_not_found", &[]));
    let mut s = crate::settings::get();
    s.primary_device_id = Some(device_id.to_string());
    crate::settings::set(s)?;
    RECONNECT_WAKE.notify_one();
    emit_paired_devices();
    ANNOUNCE_WAKE.notify_one();
    Ok(())
}

pub fn forget_device(device_id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(valid_device_id(device_id), "invalid device id");
    let path = pairing_dir()?.join(format!("pairing-{device_id}.json"));
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut s = crate::settings::get();
    if s.primary_device_id.as_deref() == Some(device_id) {
        s.primary_device_id = None;
        let _ = crate::settings::set(s);
    }
    ensure_primary_device();
    emit_paired_devices();
    Ok(())
}

/// Connect because the user asked to: takes over from an automatic attempt
/// that is still waiting for an answer.
pub async fn connect_now(device_id: Option<&str>) -> anyhow::Result<()> {
    MANUAL_CONNECT.notify_waiters();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    connect_device(device_id).await
}

pub async fn connect_device(device_id: Option<&str>) -> anyhow::Result<()> {
    if crate::events::connected() { return Ok(()); }
    ANNOUNCE_WAKE.notify_one();
    let target = match device_id {
        Some(id) => {
            anyhow::ensure!(valid_device_id(id), "invalid device id");
            id.to_string()
        }
        None => {
            ensure_primary_device();
            list_paired_devices()
                .into_iter()
                .next()
                .map(|d| d.device_id)
                .ok_or_else(|| anyhow::anyhow!("{}", crate::i18n::t("error.no_paired_device", &[])))?
        }
    };
    let path = pairing_dir()?.join(format!("pairing-{target}.json"));
    let bytes = std::fs::read(&path).map_err(|_| anyhow::anyhow!("{}", crate::i18n::t("error.device_not_found", &[])))?;
    let rec: serde_json::Value = serde_json::from_slice(&bytes)?;
    let ip: std::net::IpAddr = rec["peer_ip"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{}", crate::i18n::t("error.device_no_ip", &[])))?
        .parse()?;
    let ksc_alias = hex::decode(rec["ksc_alias"].as_str().unwrap_or_default())?;
    crate::scp::reverse::connect(ip, ONET_PORT, DEVICE_ID, &crate::settings::pc_name(), ksc_alias).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scp::server::Paired;
    use crate::scp::ukey2::Ukey2Result;
    use crate::scp::Sync;

    #[test]
    fn native_cast_text_preserves_unicode_in_the_nested_message() {
        let text = "\u{4f60}\u{597d}\u{ff0c}Olink \u{1f44b}\n\"";
        let commit: serde_json::Value = serde_json::from_str(&cast_input_payload(Some(text))).unwrap();
        assert_eq!(commit["key"], "key_events");
        let message: serde_json::Value = serde_json::from_str(commit["value"].as_str().unwrap()).unwrap();
        assert_eq!(message, serde_json::json!({"msg_type": 23, "msg_body": text}));

        let open: serde_json::Value = serde_json::from_str(&cast_input_payload(None)).unwrap();
        assert_eq!(open, serde_json::json!({"key": "input_service", "value": "{}"}));
    }

    #[test]
    fn native_cast_focus_rejects_unrelated_messages_and_invalidates_old_commits() {
        let message = |key, command| serde_json::json!({
            "key": key, "value": serde_json::json!({"msg_cmd": command}).to_string()
        });
        let start = message("input_service", "synergy_pc_input_mode_start");
        let stop = message("input_service", "synergy_pc_input_mode_stop");
        assert_eq!(cast_input_ready("Oplus_MacConnect", &start), None);
        assert_eq!(cast_input_ready("Oplus_Cast", &message("key_events", "synergy_pc_input_mode_start")), None);
        assert_eq!(cast_input_ready("Oplus_Cast", &message("input_service", "enable_key_event")), None);

        let mut mode = CastInputMode::default();
        mode.set_ready(cast_input_ready("Oplus_Cast", &start).unwrap());
        let queued = mode;
        mode.set_ready(cast_input_ready("Oplus_Cast", &stop).unwrap());
        assert!(!mode.ready);
        mode.set_ready(cast_input_ready("Oplus_Cast", &start).unwrap());
        assert!(mode.ready);
        assert_ne!(mode, queued);
    }

    fn sample_paired(key_type: i32, model_id: &str, ksc: Vec<u8>) -> Paired {
        Paired {
            peer_sync: Sync {
                device_name: "Test Phone".into(),
                key_type,
                custom_data: vec![],
                device_type: 8,
                active_trigger_mode: 1,
                model_id: model_id.into(),
                link_type: 1,
            },
            peer_device_id: "AABBCCDDEEFF".into(),
            ksc,
            ksc_alias: vec![1, 2, 3],
            ukey2: Ukey2Result {
                auth_string: [0; 32],
                next_secret: [0; 32],
                session_key: [0; 32],
                session_iv: [0; 12],
            },
        }
    }

    #[test]
    fn pairing_trust_handles_exact_ksc_and_keytype2_reconnects() {
        let dir = std::env::temp_dir().join(format!("olink-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let saved = serde_json::json!({
            "peer_device_id": "AABBCCDDEEFF",
            "peer_model": "ABCDEF",
            "ksc": "00112233445566778899aabbccddeeff",
        });
        std::fs::write(dir.join("pairing-AABBCCDDEEFF.json"), saved.to_string()).unwrap();

        let exact = sample_paired(2, "ABCDEF", hex::decode("00112233445566778899aabbccddeeff").unwrap());
        assert_eq!(pairing_trust_in_dir(&dir, &exact), PairingTrust::ExactKsc);

        let rotated_reconnect = sample_paired(2, "ABCDEF", vec![0xaa; 16]);
        assert_eq!(pairing_trust_in_dir(&dir, &rotated_reconnect), PairingTrust::New);

        let both_reconnect = sample_paired(3, "ABCDEF", vec![0xbb; 16]);
        assert_eq!(pairing_trust_in_dir(&dir, &both_reconnect), PairingTrust::New);

        let fresh_qr_mismatch = sample_paired(1, "ABCDEF", vec![0xaa; 16]);
        assert_eq!(pairing_trust_in_dir(&dir, &fresh_qr_mismatch), PairingTrust::New);

        let wrong_model = sample_paired(2, "OTHER", vec![0xaa; 16]);
        assert_eq!(pairing_trust_in_dir(&dir, &wrong_model), PairingTrust::New);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn split_query_and_pipelined_hello_share_a_connection() {
        use tokio::io::AsyncBufReadExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (server, peer) = listener.accept().await.unwrap();
        let task = tokio::spawn(serve_control(server, peer));
        client.write_all(b"QU").await.unwrap();
        let mut bytes = b"ERY / HTTP/1.1\r\nAD: ABC123\r\n\r\n".to_vec();
        bytes.extend(hex::decode("40300036000200007b08ad12123408cefacbe1feffffffff0112116163746976655f636f6e6e656374696f6e1a14636f6d2e6865797461702e6163636573736f7279").unwrap());
        client.write_all(&bytes).await.unwrap();
        let mut client = tokio::io::BufReader::new(client);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut response = String::new();
            while !response.ends_with("\r\n\r\n") {
                assert_ne!(client.read_line(&mut response).await.unwrap(), 0);
            }
            assert!(response.contains("AD: ABC123\r\n"));
            let reply = crate::scp::read_frame(&mut client).await.unwrap();
            assert!(reply.header.is_hello && reply.header.is_server);
        }).await.unwrap();
        drop(client);
        task.await.unwrap();
    }

    #[test]
    fn notifications_already_on_the_phone_are_skipped() {
        let t0 = std::time::Instant::now();
        let at = |ms: u64| t0 + std::time::Duration::from_millis(ms);
        let mut b = Backlog::new();
        assert!(!b.is_new(at(0)), "before we even asked");
        b.asked = Some(at(100));
        for ms in [500, 1500, 3000, 4500, 6000] {
            assert!(!b.is_new(at(ms)), "still in the burst at {ms} ms");
        }
        assert!(b.is_new(at(8100)));
        assert!(b.is_new(at(8200)), "and from then on");
        // A phone that never pauses can't hide notifications for good.
        let mut b = Backlog::new();
        b.asked = Some(at(0));
        assert!((0..30).any(|s| b.is_new(at(s * 1000))));
    }

    #[test]
    fn only_an_unreachable_phone_is_retried() {
        assert!(!nobody_was_asked(&anyhow::anyhow!("phone rejected connection")));
        assert!(nobody_was_asked(&anyhow::Error::new(crate::scp::reverse::Unreachable("no route".into()))));
    }

    #[test]
    fn sdp_announce_populates_ad_and_virtual_ip() {
        let unsolicited = sdp_announce("", "192.168.1.50");
        assert!(unsolicited.contains("NS: scp.device\r\n"));
        assert!(unsolicited.contains("DSP: 10151\r\n"));
        assert!(unsolicited.contains("CSP: 10150\r\n"));
        assert!(unsolicited.contains("AD: 456564\r\n"));
        assert!(unsolicited.contains("VIRTUAL_IP: 192.168.1.50\r\n"));

        let reply = sdp_announce("QUERY * HTTP/1.1\r\nAD: ABC123\r\n\r\n", "10.0.0.5");
        assert!(reply.contains("AD: ABC123\r\n"));
        assert!(reply.contains("VIRTUAL_IP: 10.0.0.5\r\n"));
    }
}
