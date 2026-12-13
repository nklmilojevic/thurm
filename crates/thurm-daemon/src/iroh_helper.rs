//! Isolated child helper process (`thurmd --iroh-helper`) for `[iroh.listen]`.
//!
//! Runs `thurm_iroh::IrohServerHandle` (Tokio runtime, `iroh::Endpoint`, QUIC/TLS/relay stack)
//! outside the PTY-owning `thurmd` parent process so a network-stack panic or memory spike cannot
//! drop user terminals, and so the QUIC listener survives in-place `SIGUSR2` upgrades via
//! [`crate::upgrade::Handoff`].
//!
//! Communication uses two private inherited Unix sockets (never bound on the filesystem):
//! - **FD 3 (`UnixStream`)**: bounded JSON-lines control channel (configure, peer allowlist
//!   updates, live peer revocation, status, shutdown). EOF on FD 3 causes the helper to exit.
//! - **FD 4 (`UnixDatagram`)**: atomic 1-to-1 stream handoff (`StreamNotice` JSON + one
//!   `SCM_RIGHTS` FD per accepted authorized QUIC bidirectional stream).

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, bounded};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thurm_iroh::{
    IrohAcceptStream, IrohServerConfig, IrohServerHandle, IrohStream, PeerId, PeerMeta, PeerSource,
    SecretKey,
};
use zeroize::Zeroizing;

/// Upper bound on one JSON line over the private control channel.
const MAX_CTL_LINE_BYTES: usize = 256 * 1024;
/// Upper bound on one datagram payload accompanying an `SCM_RIGHTS` stream FD.
const MAX_STREAM_NOTICE_BYTES: usize = 2048;
/// Maximum time a control RPC to the helper may block.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum time a retired helper gets to exit cleanly before `SIGKILL`.
const RETIRE_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll interval for the helper's accept loop and parent's stream-rx loop.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Maximum backoff between repeated helper respawns.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Serialized inside [`crate::upgrade::Handoff`] so an active helper survives `SIGUSR2` upgrades.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrohHandoff {
    pub pid: i32,
    pub ctl_fd: RawFd,
    pub stream_fd: RawFd,
}

/// Wire representation of one allowlisted peer sent to the helper.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HelperPeer {
    pub endpoint_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub source: String,
}

impl HelperPeer {
    pub fn from_meta(meta: &PeerMeta) -> Self {
        Self {
            endpoint_id: meta.id.to_string(),
            name: meta.name.clone(),
            source: meta.source.as_str().to_owned(),
        }
    }

    fn to_meta(&self) -> Result<PeerMeta, String> {
        let id = PeerId::from_str(self.endpoint_id.trim()).map_err(|e| e.to_string())?;
        let source = match self.source.as_str() {
            "config" => PeerSource::Config,
            "paired" => PeerSource::Paired,
            other => return Err(format!("invalid peer source {other:?}")),
        };
        Ok(PeerMeta {
            id,
            name: self.name.clone(),
            source,
        })
    }
}

/// Desired listener configuration retained by the supervisor so a respawned helper can replay it.
#[derive(Clone, Debug)]
pub struct HelperWant {
    pub secret_key_hex: Zeroizing<String>,
    pub relay_url: Option<String>,
    pub discovery: bool,
    pub disable_relay: bool,
    pub peers: Vec<HelperPeer>,
    pub generation: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum HelperCommand {
    Configure {
        id: u64,
        secret_key_hex: String,
        relay_url: Option<String>,
        discovery: bool,
        disable_relay: bool,
        peers: Vec<HelperPeer>,
        generation: u64,
    },
    SetPeers {
        id: u64,
        peers: Vec<HelperPeer>,
    },
    RevokePeer {
        id: u64,
        endpoint_id: String,
    },
    Status {
        id: u64,
    },
    Shutdown {
        id: u64,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct HelperReply {
    pub id: u64,
    pub ok: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub in_place_reused: bool,
    #[serde(default)]
    pub endpoint_id: Option<String>,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub closed_conns: usize,
    #[serde(default)]
    pub build: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub local_addrs: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
struct StreamNotice {
    peer_id: String,
    #[serde(default)]
    peer_name: Option<String>,
    generation: u64,
}

/// Live snapshot reported by the isolated helper.
#[derive(Clone, Debug, Default)]
pub struct HelperStatus {
    pub running: bool,
    pub endpoint_id: Option<String>,
    pub relay_url: Option<String>,
    #[allow(dead_code)]
    pub local_addrs: Vec<String>,
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// SCM_RIGHTS helpers (macOS & Linux)
// ---------------------------------------------------------------------------

#[repr(C)]
union CmsgBuf {
    bytes: [u8; 64],
    _align: libc::cmsghdr,
}

pub(crate) fn send_stream_fd(sock: &UnixDatagram, payload: &[u8], fd: RawFd) -> io::Result<()> {
    let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
    let cmsg_len = unsafe { libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) };
    debug_assert!(cmsg_space <= std::mem::size_of::<CmsgBuf>());

    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    let mut cmsg_buf = CmsgBuf { bytes: [0u8; 64] };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = unsafe { cmsg_buf.bytes.as_mut_ptr() as *mut libc::c_void };
    msg.msg_controllen = cmsg_space as _;

    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = cmsg_len as _;
        std::ptr::copy_nonoverlapping(
            &fd as *const RawFd as *const u8,
            libc::CMSG_DATA(cmsg),
            std::mem::size_of::<RawFd>(),
        );
    }

    loop {
        let sent = unsafe { libc::sendmsg(sock.as_raw_fd(), &msg, 0) };
        if sent < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if sent as usize != payload.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short sendmsg on iroh stream handoff socket",
            ));
        }
        return Ok(());
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn recv_stream_fd(
    sock: &UnixDatagram,
    buf: &mut [u8],
) -> io::Result<(usize, Option<OwnedFd>)> {
    recv_stream_fd_flags(sock, buf, 0)
}

fn recv_stream_fd_flags(
    sock: &UnixDatagram,
    buf: &mut [u8],
    extra_flags: libc::c_int,
) -> io::Result<(usize, Option<OwnedFd>)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    let mut cmsg_buf = CmsgBuf { bytes: [0u8; 64] };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = unsafe { cmsg_buf.bytes.as_mut_ptr() as *mut libc::c_void };
    msg.msg_controllen = std::mem::size_of::<CmsgBuf>() as _;

    #[cfg(target_os = "linux")]
    let flags = libc::MSG_CMSG_CLOEXEC | extra_flags;
    #[cfg(not(target_os = "linux"))]
    let flags = extra_flags;

    let n = loop {
        let r = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, flags) };
        if r < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break r as usize;
    };

    let mut received: Vec<OwnedFd> = Vec::new();
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg);
                let header_len = data_ptr as usize - cmsg as usize;
                let total_len = (*cmsg).cmsg_len as usize;
                if total_len >= header_len {
                    let payload_bytes = total_len - header_len;
                    let count = payload_bytes / std::mem::size_of::<RawFd>();
                    for i in 0..count {
                        let mut raw: RawFd = -1;
                        std::ptr::copy_nonoverlapping(
                            data_ptr.add(i * std::mem::size_of::<RawFd>()),
                            &mut raw as *mut RawFd as *mut u8,
                            std::mem::size_of::<RawFd>(),
                        );
                        if raw >= 0 {
                            let _ = crate::pty::set_cloexec(raw, true);
                            received.push(OwnedFd::from_raw_fd(raw));
                        }
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }

    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 || (msg.msg_flags & libc::MSG_TRUNC) != 0 {
        // Drop closes every received FD cleanly.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated SCM_RIGHTS message on iroh stream handoff socket",
        ));
    }
    if received.len() > 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected {} FDs in iroh stream handoff", received.len()),
        ));
    }
    Ok((n, received.pop()))
}

fn read_bounded_line<R: BufRead>(reader: &mut R, limit: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut limited = reader.take((limit + 1) as u64);
    let n = limited.read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("control line exceeded {limit} bytes"),
        ));
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn file_build(path: &Path) -> io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn decode_secret_key_hex(hex_str: &str) -> Result<SecretKey, String> {
    thurm_iroh::parse_secret_key_hex(hex_str.trim())
        .map_err(|e| format!("invalid helper secret key hex: {e}"))
}

pub fn encode_secret_key_hex(key: &SecretKey) -> Zeroizing<String> {
    thurm_iroh::encode_secret_key_hex(key)
}

fn endpoint_fingerprint(
    secret_key: &SecretKey,
    relay_url: Option<&str>,
    discovery: bool,
    disable_relay: bool,
) -> [u8; 32] {
    let mut h = Sha256::new();
    let pub_key = secret_key.public();
    h.update(b"thurm-iroh-helper-v1");
    h.update(pub_key.as_bytes());
    match relay_url {
        Some(url) => {
            h.update([1u8]);
            h.update((url.len() as u64).to_le_bytes());
            h.update(url.as_bytes());
        }
        None => h.update([0u8]),
    }
    h.update([u8::from(discovery), u8::from(disable_relay)]);
    h.finalize().into()
}

fn zeroize_string(s: &mut str) {
    // SAFETY: writing ASCII zeroes preserves valid UTF-8 and overwrites the underlying buffer.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
}

// ---------------------------------------------------------------------------
// Child helper process (`thurmd --iroh-helper --ctl-fd <fd> --stream-fd <fd>`)
// ---------------------------------------------------------------------------

struct HelperActive {
    fingerprint: [u8; 32],
    generation: Arc<AtomicU64>,
    handle: Arc<IrohServerHandle>,
    configured_relay_url: Option<String>,
    stop: Arc<AtomicBool>,
    forward_thread: Option<std::thread::JoinHandle<()>>,
}

impl HelperActive {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.handle.shutdown();
        if let Some(t) = self.forward_thread.take() {
            let _ = t.join();
        }
    }

    fn local_addrs(&self) -> Vec<String> {
        self.handle
            .addr()
            .ip_addrs()
            .map(ToString::to_string)
            .collect()
    }
}

/// Entry point for the isolated child process (`thurmd --iroh-helper`).
pub fn run_helper(ctl_fd: RawFd, stream_fd: RawFd) -> ! {
    if ctl_fd < 3 || stream_fd < 3 || ctl_fd == stream_fd {
        eprintln!("thurmd --iroh-helper: invalid control/stream FDs ({ctl_fd}, {stream_fd})");
        std::process::exit(2);
    }
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let _ = crate::pty::set_cloexec(ctl_fd, true);
    let _ = crate::pty::set_cloexec(stream_fd, true);

    let ctl = unsafe { UnixStream::from_raw_fd(ctl_fd) };
    let stream_sock = Arc::new(unsafe { UnixDatagram::from_raw_fd(stream_fd) });
    let mut writer = match ctl.try_clone() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("thurmd --iroh-helper: clone ctl socket: {e}");
            std::process::exit(1);
        }
    };
    let mut reader = BufReader::new(ctl);
    let build = std::env::current_exe()
        .ok()
        .and_then(|p| file_build(&p).ok());

    let mut active: Option<HelperActive> = None;

    while let Ok(Some(mut line)) = read_bounded_line(&mut reader, MAX_CTL_LINE_BYTES) {
        if line.is_empty() {
            continue;
        }
        let cmd_res: Result<HelperCommand, _> = serde_json::from_str(&line);
        zeroize_string(&mut line);
        drop(line);
        let cmd = match cmd_res {
            Ok(c) => c,
            Err(e) => {
                let _ = write_reply(
                    &mut writer,
                    &HelperReply {
                        id: 0,
                        ok: false,
                        error: Some(format!("invalid helper command: {e}")),
                        ..Default::default()
                    },
                );
                continue;
            }
        };

        let mut should_exit = false;
        let reply = match cmd {
            HelperCommand::Configure {
                id,
                mut secret_key_hex,
                relay_url,
                discovery,
                disable_relay,
                peers,
                generation,
            } => {
                let secret_res = decode_secret_key_hex(&secret_key_hex);
                zeroize_string(&mut secret_key_hex);
                drop(secret_key_hex);

                match (
                    secret_res,
                    peers
                        .iter()
                        .map(HelperPeer::to_meta)
                        .collect::<Result<Vec<_>, _>>(),
                ) {
                    (Ok(secret_key), Ok(initial_peers)) => {
                        let fp = endpoint_fingerprint(
                            &secret_key,
                            relay_url.as_deref(),
                            discovery,
                            disable_relay,
                        );
                        if let Some(a) = active.as_ref()
                            && a.fingerprint == fp
                        {
                            a.generation.store(generation, Ordering::Release);
                            a.handle.set_peers(initial_peers);
                            let mut reply = status_reply(id, Some(a), build.as_deref());
                            reply.in_place_reused = true;
                            reply
                        } else {
                            if let Some(mut prev) = active.take() {
                                prev.stop();
                            }
                            let cfg = IrohServerConfig {
                                secret_key,
                                relay_url: relay_url.clone(),
                                discovery,
                                disable_relay,
                                initial_peers,
                            };
                            match IrohServerHandle::start(cfg) {
                                Ok((handle, accept_stream)) => {
                                    let handle = Arc::new(handle);
                                    let stop = Arc::new(AtomicBool::new(false));
                                    let gen_atomic = Arc::new(AtomicU64::new(generation));
                                    let stop_bg = Arc::clone(&stop);
                                    let gen_bg = Arc::clone(&gen_atomic);
                                    let sock_bg = Arc::clone(&stream_sock);
                                    match std::thread::Builder::new()
                                        .name("iroh-helper-fwd".into())
                                        .spawn(move || {
                                            helper_forward_loop(
                                                accept_stream,
                                                sock_bg,
                                                stop_bg,
                                                gen_bg,
                                            );
                                        }) {
                                        Ok(thread) => {
                                            let ep_id = handle.endpoint_id().to_string();
                                            let resolved_relay =
                                                handle.relay_url().or_else(|| relay_url.clone());
                                            let running = HelperActive {
                                                fingerprint: fp,
                                                generation: gen_atomic,
                                                handle,
                                                configured_relay_url: relay_url,
                                                stop,
                                                forward_thread: Some(thread),
                                            };
                                            let local_addrs = running.local_addrs();
                                            active = Some(running);
                                            HelperReply {
                                                id,
                                                ok: true,
                                                running: true,
                                                in_place_reused: false,
                                                endpoint_id: Some(ep_id),
                                                relay_url: resolved_relay,
                                                build: build.clone(),
                                                local_addrs,
                                                ..Default::default()
                                            }
                                        }
                                        Err(e) => {
                                            stop.store(true, Ordering::Release);
                                            handle.shutdown();
                                            HelperReply {
                                                id,
                                                ok: false,
                                                build: build.clone(),
                                                error: Some(format!(
                                                    "spawn helper forward thread: {e}"
                                                )),
                                                ..Default::default()
                                            }
                                        }
                                    }
                                }
                                Err(e) => HelperReply {
                                    id,
                                    ok: false,
                                    build: build.clone(),
                                    error: Some(format!("start iroh listener: {e}")),
                                    ..Default::default()
                                },
                            }
                        }
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        if let Some(mut prev) = active.take() {
                            prev.stop();
                        }
                        HelperReply {
                            id,
                            ok: false,
                            build: build.clone(),
                            error: Some(e),
                            ..Default::default()
                        }
                    }
                }
            }
            HelperCommand::SetPeers { id, peers } => {
                match peers
                    .iter()
                    .map(HelperPeer::to_meta)
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(metas) => {
                        if let Some(a) = active.as_ref() {
                            a.handle.set_peers(metas);
                        }
                        status_reply(id, active.as_ref(), build.as_deref())
                    }
                    Err(e) => HelperReply {
                        id,
                        ok: false,
                        build: build.clone(),
                        error: Some(e),
                        ..Default::default()
                    },
                }
            }
            HelperCommand::RevokePeer { id, endpoint_id } => {
                match PeerId::from_str(endpoint_id.trim()) {
                    Ok(peer_id) => {
                        let closed = active
                            .as_ref()
                            .map(|a| a.handle.revoke_peer(&peer_id))
                            .unwrap_or(0);
                        let mut reply = status_reply(id, active.as_ref(), build.as_deref());
                        reply.closed_conns = closed;
                        reply
                    }
                    Err(e) => HelperReply {
                        id,
                        ok: false,
                        build: build.clone(),
                        error: Some(e.to_string()),
                        ..Default::default()
                    },
                }
            }
            HelperCommand::Status { id } => status_reply(id, active.as_ref(), build.as_deref()),
            HelperCommand::Shutdown { id } => {
                if let Some(mut prev) = active.take() {
                    prev.stop();
                }
                should_exit = true;
                HelperReply {
                    id,
                    ok: true,
                    running: false,
                    build: build.clone(),
                    ..Default::default()
                }
            }
        };

        if write_reply(&mut writer, &reply).is_err() || should_exit {
            break;
        }
    }

    if let Some(mut prev) = active.take() {
        prev.stop();
    }
    std::process::exit(0);
}

fn status_reply(id: u64, active: Option<&HelperActive>, build: Option<&str>) -> HelperReply {
    match active {
        Some(a) => HelperReply {
            id,
            ok: true,
            running: true,
            endpoint_id: Some(a.handle.endpoint_id().to_string()),
            relay_url: a
                .handle
                .relay_url()
                .or_else(|| a.configured_relay_url.clone()),
            build: build.map(str::to_owned),
            local_addrs: a.local_addrs(),
            ..Default::default()
        },
        None => HelperReply {
            id,
            ok: true,
            running: false,
            build: build.map(str::to_owned),
            ..Default::default()
        },
    }
}

fn write_reply(writer: &mut UnixStream, reply: &HelperReply) -> io::Result<()> {
    let mut line = serde_json::to_string(reply).map_err(io::Error::other)?;
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

fn helper_forward_loop(
    accept_stream: IrohAcceptStream,
    stream_sock: Arc<UnixDatagram>,
    stop: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
) {
    while !stop.load(Ordering::Acquire) {
        match accept_stream.accept_timeout(ACCEPT_POLL_INTERVAL) {
            Ok(stream) => {
                let (fd, peer_id, peer_name) = stream.into_fd_for_handoff();
                let notice = StreamNotice {
                    peer_id: peer_id.to_string(),
                    peer_name,
                    generation: generation.load(Ordering::Acquire),
                };
                let Ok(payload) = serde_json::to_vec(&notice) else {
                    continue;
                };
                if let Err(e) = send_stream_fd(&stream_sock, &payload, fd.as_raw_fd()) {
                    // Parent closed the handoff socket or exited: stop forwarding.
                    if !stop.load(Ordering::Acquire) {
                        eprintln!("thurmd --iroh-helper: send_stream_fd failed: {e}");
                    }
                    break;
                }
                // `fd` drops here, closing our copy after kernel queued it via SCM_RIGHTS.
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }
}

// ---------------------------------------------------------------------------
// Parent supervisor (`HelperSupervisor`, owned by `IrohServer`)
// ---------------------------------------------------------------------------

enum HelperChild {
    Spawned(Child),
    Adopted(i32),
    Reaped,
}

/// Single mutex owner for child `waitpid`/reaping so reader exit and `retire()` never race on a
/// recycled PID (matching `tailnet::ChildReaper`).
struct ChildReaper {
    state: Mutex<HelperChild>,
}

impl ChildReaper {
    fn spawned(child: Child) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(HelperChild::Spawned(child)),
        })
    }

    fn adopted(pid: i32) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(HelperChild::Adopted(pid)),
        })
    }

    fn try_reap(&self) -> bool {
        let mut guard = self.state.lock();
        match &mut *guard {
            HelperChild::Reaped => true,
            HelperChild::Spawned(child) => match child.try_wait() {
                Ok(Some(_)) => {
                    *guard = HelperChild::Reaped;
                    true
                }
                Ok(None) => false,
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                    *guard = HelperChild::Reaped;
                    true
                }
                Err(_) => false,
            },
            HelperChild::Adopted(pid) => {
                let pid = *pid;
                if pid <= 0 {
                    *guard = HelperChild::Reaped;
                    return true;
                }
                let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
                if r == pid
                    || (r < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD))
                {
                    *guard = HelperChild::Reaped;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn reap_blocking(&self) {
        let mut guard = self.state.lock();
        match &mut *guard {
            HelperChild::Reaped => {}
            HelperChild::Spawned(child) => {
                let _ = child.wait();
                *guard = HelperChild::Reaped;
            }
            HelperChild::Adopted(pid) => {
                let pid = *pid;
                if pid > 0 {
                    loop {
                        let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
                        if r == pid
                            || (r < 0
                                && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR))
                        {
                            break;
                        }
                    }
                }
                *guard = HelperChild::Reaped;
            }
        }
    }

    fn kill_and_reap(&self) {
        let mut guard = self.state.lock();
        match &mut *guard {
            HelperChild::Reaped => {}
            HelperChild::Spawned(child) => {
                let _ = child.kill();
                let _ = child.wait();
                *guard = HelperChild::Reaped;
            }
            HelperChild::Adopted(pid) => {
                let pid = *pid;
                if pid > 0 {
                    let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
                    if r == 0 {
                        unsafe {
                            libc::kill(pid, libc::SIGKILL);
                        }
                        loop {
                            let w = unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
                            if w == pid
                                || (w < 0
                                    && io::Error::last_os_error().raw_os_error()
                                        != Some(libc::EINTR))
                            {
                                break;
                            }
                        }
                    }
                }
                *guard = HelperChild::Reaped;
            }
        }
    }
}

struct RunningHelper {
    ctl: UnixStream,
    stream_sock: Arc<UnixDatagram>,
    pid: i32,
    reaper: Arc<ChildReaper>,
    supervisor_gen: u64,
    stream_stop: Arc<AtomicBool>,
    stream_thread: Option<std::thread::JoinHandle<()>>,
}

struct SupervisorInner {
    helper: Option<RunningHelper>,
    want: Option<HelperWant>,
    status: HelperStatus,
    build: Option<String>,
    pending: HashMap<u64, Sender<Result<HelperReply, String>>>,
    supervisor_gen: u64,
    restart_backoff: Duration,
    stopped: bool,
}

type StreamCallback = Arc<dyn Fn(IrohStream, u64) + Send + Sync>;

/// Supervises the isolated `thurmd --iroh-helper` child process with `SCM_RIGHTS` stream handoff,
/// crash auto-restart, and `SIGUSR2` upgrade adoption.
pub struct HelperSupervisor {
    helper_exe: PathBuf,
    initial_backoff: Duration,
    on_stream: StreamCallback,
    ops: Mutex<()>,
    inner: Mutex<SupervisorInner>,
    next_id: AtomicU64,
}

impl HelperSupervisor {
    pub fn with_backoff(
        helper_exe: PathBuf,
        initial_backoff: Duration,
        on_stream: impl Fn(IrohStream, u64) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            helper_exe,
            initial_backoff,
            on_stream: Arc::new(on_stream),
            ops: Mutex::new(()),
            inner: Mutex::new(SupervisorInner {
                helper: None,
                want: None,
                status: HelperStatus::default(),
                build: None,
                pending: HashMap::new(),
                supervisor_gen: 0,
                restart_backoff: initial_backoff,
                stopped: false,
            }),
            next_id: AtomicU64::new(1),
        })
    }

    pub fn status(&self) -> HelperStatus {
        self.inner.lock().status.clone()
    }

    pub fn is_running(&self) -> bool {
        let inner = self.inner.lock();
        inner.helper.is_some() && inner.status.running
    }

    /// Returns the running helper's `(pid, ctl_fd, stream_fd)` for `SIGUSR2` in-place upgrade.
    pub fn handoff(&self) -> Option<IrohHandoff> {
        let inner = self.inner.lock();
        inner.helper.as_ref().map(|h| IrohHandoff {
            pid: h.pid,
            ctl_fd: h.ctl.as_raw_fd(),
            stream_fd: h.stream_sock.as_raw_fd(),
        })
    }

    /// Starts (if needed) and configures the isolated helper with `want`.
    ///
    /// Returns `(status, in_place_reused)` where `in_place_reused` is `true` when an already
    /// running (or adopted) helper had the identical endpoint fingerprint and updated its peer
    /// allowlist in place without restarting QUIC.
    pub fn configure(self: &Arc<Self>, want: HelperWant) -> Result<(HelperStatus, bool), String> {
        let _ops = self.ops.lock();
        {
            let mut inner = self.inner.lock();
            inner.stopped = false;
            inner.want = Some(want.clone());
        }
        self.ensure_spawned()?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let reply = self.request(HelperCommand::Configure {
            id,
            secret_key_hex: (*want.secret_key_hex).clone(),
            relay_url: want.relay_url.clone(),
            discovery: want.discovery,
            disable_relay: want.disable_relay,
            peers: want.peers.clone(),
            generation: want.generation,
        })?;
        let status = self.apply_reply_status(&reply);
        if !reply.ok {
            return Err(reply
                .error
                .unwrap_or_else(|| "iroh helper configure failed".into()));
        }
        Ok((status, reply.in_place_reused))
    }

    /// Pauses automatic crash-restarts while an in-place upgrade prepares to `exec()`.
    pub fn set_upgrade_suspended(&self, suspended: bool) {
        self.inner.lock().stopped = suspended;
    }

    /// Updates the live peer allowlist in the running helper without restarting the QUIC endpoint.
    pub fn set_peers(self: &Arc<Self>, peers: Vec<HelperPeer>) -> Result<(), String> {
        let _ops = self.ops.lock();
        {
            let mut inner = self.inner.lock();
            if let Some(want) = inner.want.as_mut() {
                want.peers = peers.clone();
            }
            if inner.helper.is_none() {
                return Ok(());
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let reply = self.request(HelperCommand::SetPeers { id, peers })?;
        let _ = self.apply_reply_status(&reply);
        if !reply.ok {
            return Err(reply
                .error
                .unwrap_or_else(|| "iroh helper set_peers failed".into()));
        }
        Ok(())
    }

    /// Immediately closes active QUIC connections for `peer_id` inside the helper.
    pub fn revoke_peer(self: &Arc<Self>, peer_id: &PeerId) -> Result<usize, String> {
        let _ops = self.ops.lock();
        if self.inner.lock().helper.is_none() {
            return Ok(0);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let reply = self.request(HelperCommand::RevokePeer {
            id,
            endpoint_id: peer_id.to_string(),
        })?;
        let _ = self.apply_reply_status(&reply);
        if !reply.ok {
            return Err(reply
                .error
                .unwrap_or_else(|| "iroh helper revoke_peer failed".into()));
        }
        Ok(reply.closed_conns)
    }

    /// Stops and reaps the helper process and clears `want` so it will not auto-restart.
    pub fn stop(self: &Arc<Self>) {
        let _ops = self.ops.lock();
        {
            let mut inner = self.inner.lock();
            inner.stopped = true;
            inner.want = None;
            inner.status = HelperStatus::default();
        }
        self.retire_locked();
    }

    /// Adopts a live helper handed over across a `SIGUSR2` in-place upgrade. If the installed
    /// `thurmd` binary hash differs from the adopted helper's build hash, retires and respawns it
    /// from the new binary on a background thread.
    pub fn adopt(self: &Arc<Self>, handoff: IrohHandoff) {
        let _ops = self.ops.lock();
        if handoff.pid <= 0
            || handoff.ctl_fd < 3
            || handoff.stream_fd < 3
            || handoff.ctl_fd == handoff.stream_fd
        {
            log::warn!("iroh: rejecting invalid helper handoff: {handoff:?}");
            close_handoff_fds(handoff);
            return;
        }
        let _ = crate::pty::set_cloexec(handoff.ctl_fd, true);
        let _ = crate::pty::set_cloexec(handoff.stream_fd, true);
        let ctl = unsafe { UnixStream::from_raw_fd(handoff.ctl_fd) };
        let stream_sock = unsafe { UnixDatagram::from_raw_fd(handoff.stream_fd) };
        let reaper = ChildReaper::adopted(handoff.pid);
        log::info!("iroh: adopted helper {}", handoff.pid);
        let adopted_gen = match self.attach(ctl, stream_sock, handoff.pid, reaper) {
            Ok(g) => g,
            Err(e) => {
                log::warn!("iroh: failed to attach adopted helper {}: {e}", handoff.pid);
                return;
            }
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        match self.request(HelperCommand::Status { id }) {
            Ok(reply) => {
                let _ = self.apply_reply_status(&reply);
            }
            Err(e) => {
                log::warn!("iroh: status query on adopted helper {}: {e}", handoff.pid);
            }
        }
        let this = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("iroh-adopt".into())
            .spawn(move || {
                let _ops = this.ops.lock();
                let Ok(installed) = file_build(&this.helper_exe) else {
                    return;
                };
                let (is_still_adopted, stopped, running_build) = {
                    let inner = this.inner.lock();
                    (
                        inner.helper.as_ref().map(|h| h.supervisor_gen) == Some(adopted_gen),
                        inner.stopped,
                        inner.build.clone(),
                    )
                };
                if !is_still_adopted || stopped {
                    return;
                }
                if running_build.as_deref() == Some(installed.as_str()) {
                    return;
                }
                log::info!(
                    "iroh: adopted helper {} is older than installed binary; replacing it",
                    handoff.pid
                );
                this.retire_locked();
                let want = {
                    let inner = this.inner.lock();
                    if inner.stopped {
                        None
                    } else {
                        inner.want.clone()
                    }
                };
                if let Some(want) = want
                    && let Err(e) = this.spawn_and_configure_locked(&want)
                {
                    log::warn!("iroh: failed to restart replaced helper: {e}");
                }
            });
    }

    fn ensure_spawned(self: &Arc<Self>) -> Result<(), String> {
        if self.inner.lock().helper.is_some() {
            return Ok(());
        }
        self.spawn_locked()
    }

    fn spawn_and_configure_locked(
        self: &Arc<Self>,
        want: &HelperWant,
    ) -> Result<HelperStatus, String> {
        self.ensure_spawned()?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let reply = self.request(HelperCommand::Configure {
            id,
            secret_key_hex: (*want.secret_key_hex).clone(),
            relay_url: want.relay_url.clone(),
            discovery: want.discovery,
            disable_relay: want.disable_relay,
            peers: want.peers.clone(),
            generation: want.generation,
        })?;
        let status = self.apply_reply_status(&reply);
        if !reply.ok {
            return Err(reply
                .error
                .unwrap_or_else(|| "iroh helper configure failed".into()));
        }
        Ok(status)
    }

    fn spawn_locked(self: &Arc<Self>) -> Result<(), String> {
        if !self.helper_exe.exists() {
            return Err(format!(
                "iroh helper binary not found ({})",
                self.helper_exe.display()
            ));
        }
        let (ctl_ours, ctl_theirs) =
            UnixStream::pair().map_err(|e| format!("iroh helper control socket: {e}"))?;
        let (stream_ours, stream_theirs) =
            UnixDatagram::pair().map_err(|e| format!("iroh helper stream socket: {e}"))?;

        let raw_ctl = ctl_theirs.as_raw_fd();
        let raw_stream = stream_theirs.as_raw_fd();

        let mut cmd = Command::new(&self.helper_exe);
        cmd.args(["--iroh-helper", "--ctl-fd", "3", "--stream-fd", "4"])
            .stdin(Stdio::null())
            .stdout(Stdio::null());

        // SAFETY: only async-signal-safe libc calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                // Handle collision if `raw_stream == 3` before dup2(raw_ctl, 3).
                let mut s_fd = raw_stream;
                let mut temp_fd: Option<RawFd> = None;
                if s_fd == 3 {
                    let duped = libc::fcntl(s_fd, libc::F_DUPFD, 5);
                    if duped < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    s_fd = duped;
                    temp_fd = Some(duped);
                }

                if raw_ctl == 3 {
                    let flags = libc::fcntl(3, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else if libc::dup2(raw_ctl, 3) < 0 {
                    return Err(io::Error::last_os_error());
                }

                if s_fd == 4 {
                    let flags = libc::fcntl(4, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(4, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else if libc::dup2(s_fd, 4) < 0 {
                    return Err(io::Error::last_os_error());
                }

                if let Some(t) = temp_fd {
                    let _ = libc::close(t);
                }
                Ok(())
            });
        }

        let child = crate::pty::spawn_locked(&mut cmd)
            .map_err(|e| format!("starting iroh helper {}: {e}", self.helper_exe.display()))?;
        drop(ctl_theirs);
        drop(stream_theirs);
        let pid = child.id() as i32;
        let reaper = ChildReaper::spawned(child);
        log::info!("iroh: started helper {pid}");
        self.attach(ctl_ours, stream_ours, pid, reaper).map(|_| ())
    }

    fn attach(
        self: &Arc<Self>,
        ctl: UnixStream,
        stream_sock: UnixDatagram,
        pid: i32,
        reaper: Arc<ChildReaper>,
    ) -> Result<u64, String> {
        let ctl_reader = match ctl.try_clone() {
            Ok(r) => r,
            Err(e) => {
                reaper.kill_and_reap();
                return Err(format!("clone iroh helper ctl socket: {e}"));
            }
        };
        let _ = stream_sock.set_read_timeout(Some(ACCEPT_POLL_INTERVAL));
        let stream_sock = Arc::new(stream_sock);
        let stream_stop = Arc::new(AtomicBool::new(false));
        let stream_sock_bg = Arc::clone(&stream_sock);
        let stream_stop_bg = Arc::clone(&stream_stop);
        let on_stream = Arc::clone(&self.on_stream);

        let stream_thread = match std::thread::Builder::new()
            .name("iroh-stream-rx".into())
            .spawn(move || {
                parent_stream_rx_loop(stream_sock_bg, stream_stop_bg, on_stream);
            }) {
            Ok(t) => t,
            Err(e) => {
                reaper.kill_and_reap();
                return Err(format!("spawn iroh stream-rx thread: {e}"));
            }
        };

        let supervisor_gen = {
            let mut inner = self.inner.lock();
            inner.supervisor_gen += 1;
            let sup_gen = inner.supervisor_gen;
            inner.helper = Some(RunningHelper {
                ctl,
                stream_sock,
                pid,
                reaper: Arc::clone(&reaper),
                supervisor_gen: sup_gen,
                stream_stop: Arc::clone(&stream_stop),
                stream_thread: Some(stream_thread),
            });
            sup_gen
        };

        let this = Arc::clone(self);
        let reader_reaper = Arc::clone(&reaper);
        if let Err(e) = std::thread::Builder::new()
            .name("iroh-ctl-rx".into())
            .spawn(move || {
                this.ctl_read_loop(ctl_reader, pid, reader_reaper, supervisor_gen);
            })
        {
            let mut old = None;
            {
                let mut inner = self.inner.lock();
                if inner.helper.as_ref().map(|h| h.supervisor_gen) == Some(supervisor_gen) {
                    old = inner.helper.take();
                }
            }
            if let Some(mut h) = old {
                h.stream_stop.store(true, Ordering::Release);
                let _ = h.ctl.shutdown(Shutdown::Both);
                if let Some(t) = h.stream_thread.take() {
                    let _ = t.join();
                }
            }
            reaper.kill_and_reap();
            return Err(format!("spawn iroh ctl-rx thread: {e}"));
        }

        Ok(supervisor_gen)
    }

    fn request(&self, mut cmd: HelperCommand) -> Result<HelperReply, String> {
        let id = match &cmd {
            HelperCommand::Configure { id, .. }
            | HelperCommand::SetPeers { id, .. }
            | HelperCommand::RevokePeer { id, .. }
            | HelperCommand::Status { id }
            | HelperCommand::Shutdown { id } => *id,
        };
        let mut line = serde_json::to_string(&cmd).map_err(|e| e.to_string())?;
        if let HelperCommand::Configure {
            ref mut secret_key_hex,
            ..
        } = cmd
        {
            zeroize_string(secret_key_hex);
        }
        line.push('\n');

        let (tx, rx) = bounded(1);
        let ctl_writer = {
            let mut inner = self.inner.lock();
            let Some(helper) = inner.helper.as_ref() else {
                zeroize_string(&mut line);
                return Err("iroh helper is not running".into());
            };
            let writer = match helper.ctl.try_clone() {
                Ok(w) => w,
                Err(e) => {
                    zeroize_string(&mut line);
                    return Err(format!("cloning iroh helper ctl socket: {e}"));
                }
            };
            inner.pending.insert(id, tx);
            writer
        };
        let _ = ctl_writer.set_write_timeout(Some(REQUEST_TIMEOUT));
        let mut ctl_writer = ctl_writer;
        let write_res = ctl_writer
            .write_all(line.as_bytes())
            .and_then(|_| ctl_writer.flush());
        zeroize_string(&mut line);
        drop(line);
        if let Err(e) = write_res {
            self.inner.lock().pending.remove(&id);
            return Err(format!("sending command to iroh helper: {e}"));
        }
        match rx.recv_timeout(REQUEST_TIMEOUT) {
            Ok(res) => res,
            Err(_) => {
                self.inner.lock().pending.remove(&id);
                Err("iroh helper did not answer in time".into())
            }
        }
    }

    fn apply_reply_status(&self, reply: &HelperReply) -> HelperStatus {
        let mut inner = self.inner.lock();
        if let Some(build) = reply.build.clone() {
            inner.build = Some(build);
        }
        let status = HelperStatus {
            running: reply.running,
            endpoint_id: reply.endpoint_id.clone(),
            relay_url: reply.relay_url.clone(),
            local_addrs: reply.local_addrs.clone(),
            error: reply.error.clone(),
        };
        if reply.ok && reply.running {
            inner.restart_backoff = self.initial_backoff;
        }
        inner.status = status.clone();
        status
    }

    fn retire_locked(&self) {
        let helper = {
            let mut inner = self.inner.lock();
            for (_, tx) in inner.pending.drain() {
                let _ = tx.send(Err("iroh helper stopped".into()));
            }
            inner.build = None;
            inner.helper.take()
        };
        let Some(mut helper) = helper else { return };
        helper.stream_stop.store(true, Ordering::Release);
        let _ = helper.ctl.shutdown(Shutdown::Both);
        if let Some(t) = helper.stream_thread.take() {
            let _ = t.join();
        }
        let deadline = Instant::now() + RETIRE_TIMEOUT;
        loop {
            if helper.reaper.try_reap() {
                return;
            }
            if Instant::now() >= deadline {
                log::warn!("iroh: helper {} did not stop; killing it", helper.pid);
                helper.reaper.kill_and_reap();
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn ctl_read_loop(
        self: Arc<Self>,
        ctl: UnixStream,
        pid: i32,
        reaper: Arc<ChildReaper>,
        supervisor_gen: u64,
    ) {
        let mut reader = BufReader::new(ctl);
        while let Ok(Some(line)) = read_bounded_line(&mut reader, MAX_CTL_LINE_BYTES) {
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<HelperReply>(&line) {
                Ok(reply) => {
                    let tx = self.inner.lock().pending.remove(&reply.id);
                    if let Some(tx) = tx {
                        let _ = tx.send(Ok(reply));
                    }
                }
                Err(e) => {
                    log::warn!("iroh: malformed reply from helper {pid}: {e}");
                }
            }
        }

        // Helper control socket closed (crash, kill, or clean retirement).
        let (was_current, should_restart, backoff, stream_thread) = {
            let mut inner = self.inner.lock();
            let current = inner.helper.as_ref().map(|h| h.supervisor_gen) == Some(supervisor_gen);
            let mut thread = None;
            if current {
                if let Some(mut h) = inner.helper.take() {
                    h.stream_stop.store(true, Ordering::Release);
                    thread = h.stream_thread.take();
                }
                for (_, tx) in inner.pending.drain() {
                    let _ = tx.send(Err("iroh helper exited unexpectedly".into()));
                }
                inner.build = None;
                let restart = !inner.stopped && inner.want.is_some();
                if restart {
                    inner.status.running = false;
                    inner.status.error = Some("iroh helper exited unexpectedly; restarting".into());
                } else {
                    inner.status = HelperStatus::default();
                }
                let wait = inner.restart_backoff;
                inner.restart_backoff = (wait * 2).min(MAX_BACKOFF);
                (true, restart, wait, thread)
            } else {
                (false, false, self.initial_backoff, None)
            }
        };

        if let Some(t) = stream_thread {
            let _ = t.join();
        }
        if was_current {
            reaper.reap_blocking();
        }

        if !should_restart {
            return;
        }

        let mut wait = backoff;
        loop {
            log::warn!(
                "iroh: helper {pid} exited unexpectedly; restarting in {} ms",
                wait.as_millis()
            );
            let deadline = Instant::now() + wait;
            while Instant::now() < deadline {
                let inner = self.inner.lock();
                if inner.stopped || inner.want.is_none() || inner.helper.is_some() {
                    return;
                }
                drop(inner);
                std::thread::sleep(Duration::from_millis(50));
            }

            let _ops = self.ops.lock();
            let want = {
                let inner = self.inner.lock();
                if inner.stopped || inner.helper.is_some() {
                    return;
                }
                inner.want.clone()
            };
            let Some(want) = want else {
                return;
            };
            match self.spawn_and_configure_locked(&want) {
                Ok(status) => {
                    log::info!(
                        "iroh: helper restarted cleanly (endpoint_id={})",
                        status.endpoint_id.as_deref().unwrap_or("unknown")
                    );
                    return;
                }
                Err(e) => {
                    log::warn!("iroh: failed to restart helper: {e}");
                    let mut inner = self.inner.lock();
                    inner.status.running = false;
                    inner.status.error = Some(e);
                    wait = (wait * 2).min(MAX_BACKOFF);
                    inner.restart_backoff = wait;
                }
            }
        }
    }
}

fn parent_stream_rx_loop(
    stream_sock: Arc<UnixDatagram>,
    stop: Arc<AtomicBool>,
    on_stream: StreamCallback,
) {
    let mut buf = [0u8; MAX_STREAM_NOTICE_BYTES];
    while !stop.load(Ordering::Acquire) {
        #[cfg(not(target_os = "linux"))]
        let recv_res = {
            // Wait for readability without holding `SPAWN_LOCK`, then hold `SPAWN_LOCK` only
            // across non-blocking `recvmsg` + `FD_CLOEXEC` so concurrent child spawns cannot
            // inherit a freshly transferred FD on platforms without `MSG_CMSG_CLOEXEC`.
            let mut pfd = libc::pollfd {
                fd: stream_sock.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let pr = unsafe {
                libc::poll(
                    &mut pfd,
                    1,
                    ACCEPT_POLL_INTERVAL.as_millis().min(i32::MAX as u128) as libc::c_int,
                )
            };
            if pr == 0 {
                continue;
            }
            if pr < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                Err(err)
            } else {
                let _spawning = crate::pty::SPAWN_LOCK.lock();
                recv_stream_fd_flags(&stream_sock, &mut buf, libc::MSG_DONTWAIT)
            }
        };
        #[cfg(target_os = "linux")]
        let recv_res = recv_stream_fd(&stream_sock, &mut buf);

        match recv_res {
            Ok((n, Some(fd))) => {
                let Ok(notice) = serde_json::from_slice::<StreamNotice>(&buf[..n]) else {
                    log::warn!("iroh: invalid stream notice JSON from helper; dropping FD");
                    continue;
                };
                let Ok(peer_id) = PeerId::from_str(notice.peer_id.trim()) else {
                    log::warn!("iroh: invalid peer_id in helper stream notice; dropping FD");
                    continue;
                };
                let unix_stream = UnixStream::from(fd);
                let _ = unix_stream.set_nonblocking(false);
                let iroh_stream =
                    IrohStream::from_helper_fd(unix_stream, peer_id, notice.peer_name);
                on_stream(iroh_stream, notice.generation);
            }
            Ok((_, None)) => {
                log::warn!("iroh: helper sent stream notice without SCM_RIGHTS FD");
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => {
                if !stop.load(Ordering::Acquire) {
                    log::debug!("iroh: stream handoff socket closed: {e}");
                }
                break;
            }
        }
    }
}

/// Drops an unused [`IrohHandoff`]'s inherited FDs (for example, if adoption is skipped).
#[allow(dead_code)]
pub fn close_handoff_fds(handoff: IrohHandoff) {
    unsafe {
        if handoff.ctl_fd >= 3 {
            libc::close(handoff.ctl_fd);
        }
        if handoff.stream_fd >= 3 && handoff.stream_fd != handoff.ctl_fd {
            libc::close(handoff.stream_fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scm_rights_roundtrip_transfers_usable_unix_stream_with_cloexec() {
        let (tx, rx) = UnixDatagram::pair().unwrap();
        let (mut a, b) = UnixStream::pair().unwrap();
        let b_fd: OwnedFd = b.into();

        let notice = br#"{"peer_id":"abcd","generation":7}"#;
        send_stream_fd(&tx, notice, b_fd.as_raw_fd()).unwrap();
        drop(b_fd);

        let mut buf = [0u8; 256];
        let (n, got_fd) = recv_stream_fd(&rx, &mut buf).unwrap();
        assert_eq!(&buf[..n], notice);
        let got_fd = got_fd.expect("expected SCM_RIGHTS fd");

        let flags = unsafe { libc::fcntl(got_fd.as_raw_fd(), libc::F_GETFD) };
        assert!(
            flags >= 0 && (flags & libc::FD_CLOEXEC) != 0,
            "FD_CLOEXEC must be set"
        );

        let mut received_stream = UnixStream::from(got_fd);
        a.write_all(b"ping-over-scm-rights").unwrap();
        let mut msg = [0u8; 20];
        received_stream.read_exact(&mut msg).unwrap();
        assert_eq!(&msg, b"ping-over-scm-rights");
    }
}
