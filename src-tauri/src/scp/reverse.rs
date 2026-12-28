//! PC-initiated SCP reconnect to an already-paired phone on TCP 10152.
//!
//! Shared by automatic and manual attempts. The authenticated data channel
//! remains the source of truth for connection state.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use prost::Message;
use tokio::net::TcpStream;
use tokio::time::timeout;

use super::ukey2::{Initiator, SessionCipher};
use super::*;

const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// Someone has to notice the phone's prompt, pick it up and tap Allow.
const INTERACT_TIMEOUT: Duration = Duration::from_secs(60);

/// The phone couldn't be reached at all, so nothing was shown on it and
/// trying again can't bother anyone.
#[derive(Debug)]
pub struct Unreachable(pub String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreachable {}

static CONNECTING: AtomicBool = AtomicBool::new(false);

struct ConnectGuard;
impl Drop for ConnectGuard {
    fn drop(&mut self) {
        CONNECTING.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone, PartialEq, Message)]
struct SyncCustomData {
    #[prost(uint32, tag = "1")]
    data_port: u32,
}

fn scp_header(channel: &str, namespace: &str, encrypted: bool, is_hello: bool, struct_type: u8) -> Header {
    Header {
        version: SCP_VERSION,
        service_type: 0,
        payload_type: PAYLOAD_PROTOBUF,
        encrypted,
        is_server: false,
        struct_type,
        payload_len: 0,
        next_header: 0,
        is_hello,
        crc_enabled: false,
        crc: 0,
        agent_address: agent_address(channel, namespace),
    }
}

pub async fn connect(
    ip: IpAddr,
    data_port: u16,
    device_id: &str,
    pc_name: &str,
    ksc_alias: Vec<u8>,
) -> anyhow::Result<()> {
    if CONNECTING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        anyhow::bail!("{}", crate::i18n::t("error.connect_in_progress", &[]));
    }
    let _guard = ConnectGuard;

    let addr = SocketAddr::new(ip, SCP_PORT);
    println!("  → dialing saved phone at {addr}");
    let mut s = timeout(STEP_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| Unreachable(format!("timed out connecting to {addr}")))?
        .map_err(|e| Unreachable(format!("can't connect to {addr}: {e}")))?;

    s.set_nodelay(true)?;
    let (channel, namespace) = ("active_connection", "com.heytap.accessory");

    // 1. HELLO
    let hello = Hello {
        sequence_no: rand::random::<i32>(),
        channel: channel.into(),
        namespace: namespace.into(),
        service_name: String::new(),
    };
    let pkt = ScpPacket { msg_type: msg_type::HELLO, data: hello.encode_to_vec() }.encode_to_vec();
    write_frame(&mut s, scp_header(channel, namespace, false, true, 0), &pkt).await?;
    let f = timeout(STEP_TIMEOUT, read_frame(&mut s)).await.map_err(|_| anyhow::anyhow!("Timed out waiting for HELLO"))??;
    let p = ScpPacket::decode(f.payload.as_slice())?;
    anyhow::ensure!(p.msg_type == msg_type::HELLO, "expected HELLO, got {}", msg_type::name(p.msg_type));

    // 2. SYNC (tell phone our data port and UKEY2 capability)
    let custom = SyncCustomData { data_port: data_port as u32 }.encode_to_vec();
    let sync = Sync {
        device_name: pc_name.into(),
        key_type: 3,
        custom_data: custom,
        device_type: 6,
        active_trigger_mode: 1,
        model_id: "B5339A".into(),
        link_type: 1,
    };
    let pkt = ScpPacket { msg_type: msg_type::SYNC, data: sync.encode_to_vec() }.encode_to_vec();
    write_frame(&mut s, scp_header(channel, namespace, false, false, 0), &pkt).await?;
    let f = timeout(STEP_TIMEOUT, read_frame(&mut s)).await.map_err(|_| anyhow::anyhow!("Timed out waiting for SYNC"))??;
    let p = ScpPacket::decode(f.payload.as_slice())?;
    if p.msg_type == msg_type::DISCONNECT {
        let d = Disconnect::decode(p.data.as_slice()).unwrap_or_default();
        anyhow::bail!("phone disconnected: {}", d.disconnect_reason);
    }
    anyhow::ensure!(p.msg_type == msg_type::SYNC, "expected SYNC, got {}", msg_type::name(p.msg_type));

    // 3. UKEY2 (initiator)
    let (init, client_init) = Initiator::new();
    let pkt = ScpPacket { msg_type: msg_type::UKEY2_INIT, data: client_init }.encode_to_vec();
    write_frame(&mut s, scp_header(channel, namespace, false, false, 0), &pkt).await?;
    let f = timeout(INTERACT_TIMEOUT, read_frame(&mut s)).await.map_err(|_| anyhow::anyhow!("Timed out waiting for UKEY2_INIT"))??;
    let p = ScpPacket::decode(f.payload.as_slice())?;
    if p.msg_type == msg_type::DISCONNECT {
        let d = Disconnect::decode(p.data.as_slice()).unwrap_or_default();
        anyhow::bail!("phone rejected connection: {}", d.disconnect_reason);
    }
    anyhow::ensure!(p.msg_type == msg_type::UKEY2_INIT, "expected UKEY2_INIT, got {}", msg_type::name(p.msg_type));
    let (client_finished, ukey2) = init.finish(&p.data)?;
    let pkt = ScpPacket { msg_type: msg_type::UKEY2_FINISHED, data: client_finished }.encode_to_vec();
    write_frame(&mut s, scp_header(channel, namespace, false, false, 0), &pkt).await?;
    let f = timeout(STEP_TIMEOUT, read_frame(&mut s)).await.map_err(|_| anyhow::anyhow!("Timed out waiting for UKEY2_FINISHED"))??;
    let p = ScpPacket::decode(f.payload.as_slice())?;
    anyhow::ensure!(p.msg_type == msg_type::UKEY2_FINISHED, "expected UKEY2_FINISHED, got {}", msg_type::name(p.msg_type));

    let cipher = SessionCipher::new(&ukey2);

    // 4. SYNC_SECURE (identify the pairing by alias. Never disclose a saved key to a stale IP)
    let ss = SyncSecure { device_id: device_id.into(), ksc: Vec::new(), ksc_alias };
    let pkt = ScpPacket { msg_type: msg_type::SYNC_SECURE, data: ss.encode_to_vec() }.encode_to_vec();
    write_frame(&mut s, scp_header(channel, namespace, true, false, 0), &cipher.encrypt(&pkt)?).await?;
    let f = timeout(STEP_TIMEOUT, read_frame(&mut s)).await.map_err(|_| anyhow::anyhow!("Timed out waiting for SYNC_SECURE"))??;
    anyhow::ensure!(f.header.encrypted, "phone sent unencrypted SYNC_SECURE");
    let plain = cipher.decrypt(&f.payload)?;
    let p = ScpPacket::decode(plain.as_slice())?;
    if p.msg_type == msg_type::DISCONNECT {
        let d = Disconnect::decode(p.data.as_slice()).unwrap_or_default();
        anyhow::bail!("phone rejected SYNC_SECURE: {}", d.disconnect_reason);
    }
    anyhow::ensure!(p.msg_type == msg_type::SYNC_SECURE, "expected SYNC_SECURE, got {}", msg_type::name(p.msg_type));

    let peer = SyncSecure::decode(p.data.as_slice())?;
    tracing::debug!("Secure reply: key length {}, alias length {}", peer.ksc.len(), peer.ksc_alias.len());

    // 5. Business interaction: ask phone to accept and dial back our data port.
    let interact_hdr = scp_header(channel, namespace, true, true, 1);
    write_frame(&mut s, interact_hdr, &cipher.encrypt(b"interact hello")?).await?;

    let until = tokio::time::Instant::now() + INTERACT_TIMEOUT;
    loop {
        let f = tokio::time::timeout_at(until, read_frame(&mut s)).await?
            .map_err(|e| anyhow::anyhow!("Waiting for phone approval: {e}"))?;
        anyhow::ensure!(f.header.encrypted, "unencrypted reconnect response");
        let plain = cipher.decrypt(&f.payload)?;
        tracing::debug!("Approval reply type {}, {} bytes", f.header.struct_type, plain.len());
        if f.header.struct_type == 0 {
            let packet = ScpPacket::decode(plain.as_slice())?;
            if packet.msg_type == msg_type::DISCONNECT {
                let d = Disconnect::decode(packet.data.as_slice())?;
                anyhow::bail!("Phone ended reconnect: {}", d.disconnect_reason);
            }
        }
        if f.header.struct_type == 1 {
            if plain == b"accept" {
                println!("  ★ phone accepted PC-initiated reconnect");
                tokio::spawn(super::server::backward_probe(ip));
                break;
            }
            if plain == b"reject" {
                anyhow::bail!("phone rejected connection");
            }
        }
    }

    // Drain the SCP socket briefly while the phone connects back on ONET_PORT.
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while tokio::time::timeout_at(deadline, read_frame(&mut s)).await.is_ok_and(|r| r.is_ok()) {}
    });

    Ok(())
}
