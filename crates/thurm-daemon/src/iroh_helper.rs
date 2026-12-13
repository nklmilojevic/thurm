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
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thurm_iroh::{
    IrohAcceptStream, IrohServerConfig, IrohServerHandle, IrohStream, PeerId, PeerMeta, PeerSource,
    SecretKey,
};
use zeroize::{Zeroize as _, Zeroizing};

/// Upper bound on one JSON line over the private control channel.
const MAX_CTL_LINE_BYTES: usize = 256 * 1024;
/// Upper bound on one datagram payload accompanying an `SCM_RIGHTS` stream FD.
const MAX_STREAM_NOTICE_BYTES: usize = 2048;
/// Maximum time a control RPC to the helper may block.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Bounded total deadline for live user-facing status refreshes (strictly shorter than
/// `thurm-remote`'s 2 s `IROH_QUERY_TIMEOUT` so pairing queries never time out waiting on status).
const STATUS_REFRESH_TIMEOUT: Duration = Duration::from_millis(1200);
/// Brief backoff after `EMFILE`/`ENFILE` on `SCM_RIGHTS` receive so the loop never busy-spins
/// while the process is out of descriptor slots.
const FD_EXHAUSTION_BACKOFF: Duration = Duration::from_millis(50);
/// Maximum time a retired helper gets to exit cleanly before `SIGKILL`.
const RETIRE_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll interval for the helper's accept loop and parent's stream-rx loop.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Maximum time `helper_forward_loop` retries a full handoff queue before dropping one stream.
const STREAM_SEND_BACKPRESSURE_LIMIT: Duration = Duration::from_secs(1);
/// Maximum backoff between repeated helper respawns.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Serialized inside [`crate::upgrade::Handoff`] so an active helper survives `SIGUSR2` upgrades.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrohHandoff {
    pub pid: i32,
    pub ctl_fd: RawFd,
    pub stream_fd: RawFd,
}

/// Owned close-on-exec duplicates of the helper IPC sockets pinned for the duration of an
/// in-place `SIGUSR2` upgrade so `ctl_read_loop` dropping the live helper cannot close or recycle
/// the descriptor numbers before `exec()`.
pub struct OwnedIrohHandoff {
    wire: IrohHandoff,
    _ctl: OwnedFd,
    _stream: OwnedFd,
}

impl OwnedIrohHandoff {
    pub fn wire(&self) -> IrohHandoff {
        self.wire
    }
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

/// Outcome of [`HelperSupervisor::configure`].
#[derive(Clone, Debug)]
pub struct HelperConfigureOk {
    pub status: HelperStatus,
    pub in_place_reused: bool,
    /// When `in_place_reused` is `true`, the generation active in the helper prior to this call
    /// (allowing streams queued during an in-place `SIGUSR2` handoff to be admitted cleanly).
    pub previous_generation: Option<u64>,
}

/// Distinguishes a configuration/validation error (fail closed, do not retry) from a child crash
/// or IPC transport failure (keep desired config and arm supervised recovery).
#[derive(Clone, Debug)]
pub enum HelperConfigureError {
    ConfigRejected(String),
    TransportOrExit(String),
}

mod serde_zeroizing_string {
    use serde::{Deserialize, Deserializer, Serializer};
    use zeroize::Zeroizing;

    pub fn serialize<S: Serializer>(val: &Zeroizing<String>, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(val.as_str())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Zeroizing<String>, D::Error> {
        String::deserialize(de).map(Zeroizing::new)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum HelperCommand {
    Configure {
        id: u64,
        #[serde(with = "serde_zeroizing_string")]
        secret_key_hex: Zeroizing<String>,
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
    pub previous_generation: Option<u64>,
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
// Bounded zeroizing serialization / framing helpers
// ---------------------------------------------------------------------------

/// Writes into a preallocated `Vec<u8>` up to `limit` bytes without ever reallocating, preventing
/// secret-bearing buffers from leaving unzeroized copies in freed heap allocations.
struct FixedZeroizingWriter<'a> {
    buf: &'a mut Vec<u8>,
    limit: usize,
}

impl Write for FixedZeroizingWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.buf.len());
        if data.len() > remaining {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("control command exceeded {} bytes", self.limit),
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn serialize_command_bounded(cmd: &HelperCommand) -> Result<Zeroizing<Vec<u8>>, String> {
    // Preallocate the exact maximum capacity up front so serde_json never reallocates.
    let mut buf = Zeroizing::new(Vec::with_capacity(MAX_CTL_LINE_BYTES + 1));
    let mut writer = FixedZeroizingWriter {
        buf: &mut buf,
        limit: MAX_CTL_LINE_BYTES,
    };
    serde_json::to_writer(&mut writer, cmd).map_err(|e| e.to_string())?;
    buf.push(b'\n');
    Ok(buf)
}

/// Secret-aware line reader for the helper process: never uses `BufReader`'s unzeroized heap
/// buffer, wipes consumed bytes immediately on extraction, and wipes all buffered bytes on drop.
struct SecretLineReader<R: Read> {
    inner: R,
    buf: Zeroizing<Vec<u8>>,
    filled: usize,
}

impl<R: Read> SecretLineReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Zeroizing::new(vec![0u8; 8192]),
            filled: 0,
        }
    }

    fn read_line_bounded(&mut self, limit: usize) -> io::Result<Option<Zeroizing<String>>> {
        // Preallocate the exact upper bound up front so extending with chunks never reallocates
        // and leaves unzeroized copies of `secret_key_hex` in freed heap buffers.
        let mut line = Zeroizing::new(Vec::with_capacity(limit));
        loop {
            if let Some(nl_pos) = self.buf[..self.filled].iter().position(|&b| b == b'\n') {
                let take_len = nl_pos;
                if line.len() + take_len > limit {
                    self.consume(nl_pos + 1);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("control line exceeded {limit} bytes"),
                    ));
                }
                line.extend_from_slice(&self.buf[..take_len]);
                self.consume(nl_pos + 1);
                while matches!(line.last(), Some(b'\r' | b'\n')) {
                    if let Some(last) = line.last_mut() {
                        last.zeroize();
                    }
                    line.pop();
                }
                let raw = std::mem::take(&mut *line);
                let s = String::from_utf8(raw).map_err(|e| {
                    let mut invalid = Zeroizing::new(e.into_bytes());
                    invalid.zeroize();
                    io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 in control line")
                })?;
                return Ok(Some(Zeroizing::new(s)));
            }

            if self.filled > 0 {
                if line.len() + self.filled > limit {
                    self.clear_buf();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("control line exceeded {limit} bytes"),
                    ));
                }
                line.extend_from_slice(&self.buf[..self.filled]);
                self.clear_buf();
            }

            let n = match self.inner.read(&mut self.buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == 0 {
                if line.is_empty() {
                    return Ok(None);
                }
                while matches!(line.last(), Some(b'\r' | b'\n')) {
                    if let Some(last) = line.last_mut() {
                        last.zeroize();
                    }
                    line.pop();
                }
                let raw = std::mem::take(&mut *line);
                let s = String::from_utf8(raw).map_err(|e| {
                    let mut invalid = Zeroizing::new(e.into_bytes());
                    invalid.zeroize();
                    io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 in control line")
                })?;
                return Ok(Some(Zeroizing::new(s)));
            }
            self.filled = n;
        }
    }

    fn consume(&mut self, count: usize) {
        let count = count.min(self.filled);
        let remaining = self.filled - count;
        if remaining > 0 {
            self.buf.copy_within(count..self.filled, 0);
        }
        self.buf[remaining..self.filled].zeroize();
        self.filled = remaining;
    }

    fn clear_buf(&mut self) {
        self.buf[..self.filled].zeroize();
        self.filled = 0;
    }
}

// ---------------------------------------------------------------------------
// SCM_RIGHTS helpers (macOS & Linux)
// ---------------------------------------------------------------------------

#[repr(C)]
union CmsgBuf {
    bytes: [u8; 64],
    _align: libc::cmsghdr,
}

#[cfg(test)]
pub(crate) fn send_stream_fd(sock: &UnixDatagram, payload: &[u8], fd: RawFd) -> io::Result<()> {
    send_stream_fd_flags(sock, payload, fd, 0)
}

fn send_stream_fd_flags(
    sock: &UnixDatagram,
    payload: &[u8],
    fd: RawFd,
    flags: libc::c_int,
) -> io::Result<()> {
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
        let sent = unsafe { libc::sendmsg(sock.as_raw_fd(), &msg, flags) };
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

/// Sends a stream notice + `SCM_RIGHTS` FD without blocking indefinitely when the datagram queue
/// is saturated, checking `stop` between bounded retries. Returns `Ok(true)` if delivered,
/// `Ok(false)` if dropped due to stop or persistent queue backpressure, or `Err` on fatal socket
/// closure.
fn send_stream_fd_interruptible(
    sock: &UnixDatagram,
    payload: &[u8],
    fd: RawFd,
    stop: &AtomicBool,
    limit: Duration,
) -> io::Result<bool> {
    let deadline = Instant::now() + limit;
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        match send_stream_fd_flags(sock, payload, fd, libc::MSG_DONTWAIT) {
            Ok(()) => return Ok(true),
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.raw_os_error() == Some(libc::ENOBUFS) =>
            {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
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

fn dup_fd_cloexec(fd: RawFd) -> io::Result<OwnedFd> {
    let duped = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if duped < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

fn validate_connected_unix_socket(fd: RawFd, expected_sock_type: libc::c_int) -> Result<(), String> {
    if fd < 3 {
        return Err(format!("descriptor {fd} must be >= 3"));
    }
    crate::pty::set_cloexec(fd, true)
        .map_err(|e| format!("fd {fd} is not a valid open descriptor: {e}"))?;

    let mut sock_type: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut sock_type as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    if rc < 0 {
        return Err(format!(
            "fd {fd} is not a socket: {}",
            io::Error::last_os_error()
        ));
    }
    if sock_type != expected_sock_type {
        return Err(format!(
            "fd {fd} has socket type {sock_type}, expected {expected_sock_type}"
        ));
    }

    let mut peer: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut peer_len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    let prc = unsafe {
        libc::getpeername(
            fd,
            (&mut peer as *mut libc::sockaddr_storage).cast(),
            &mut peer_len,
        )
    };
    if prc < 0 {
        return Err(format!(
            "fd {fd} is not a connected socket: {}",
            io::Error::last_os_error()
        ));
    }
    if peer.ss_family as libc::c_int != libc::AF_UNIX {
        return Err(format!(
            "fd {fd} is address family {}, expected AF_UNIX",
            peer.ss_family
        ));
    }
    Ok(())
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

fn running_helper_build() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        // Hash `/proc/self/exe` directly so an atomic binary replacement cannot cause the old
        // helper process to hash the newly installed image.
        file_build(Path::new("/proc/self/exe")).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::current_exe()
            .ok()
            .and_then(|p| file_build(&p).ok())
    }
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
    if ctl_fd == stream_fd {
        eprintln!("thurmd --iroh-helper: control and stream FDs must be distinct ({ctl_fd})");
        std::process::exit(2);
    }
    if let Err(e) = validate_connected_unix_socket(ctl_fd, libc::SOCK_STREAM) {
        eprintln!("thurmd --iroh-helper: invalid --ctl-fd: {e}");
        std::process::exit(2);
    }
    if let Err(e) = validate_connected_unix_socket(stream_fd, libc::SOCK_DGRAM) {
        eprintln!("thurmd --iroh-helper: invalid --stream-fd: {e}");
        std::process::exit(2);
    }
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let ctl = unsafe { UnixStream::from_raw_fd(ctl_fd) };
    let stream_sock = Arc::new(unsafe { UnixDatagram::from_raw_fd(stream_fd) });
    let mut writer = match ctl.try_clone() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("thurmd --iroh-helper: clone ctl socket: {e}");
            std::process::exit(1);
        }
    };
    let mut reader = SecretLineReader::new(ctl);
    let build = running_helper_build();

    let mut active: Option<HelperActive> = None;

    while let Ok(Some(line)) = reader.read_line_bounded(MAX_CTL_LINE_BYTES) {
        if line.is_empty() {
            continue;
        }
        let cmd_res: Result<HelperCommand, _> = serde_json::from_str(&line);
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
                secret_key_hex,
                relay_url,
                discovery,
                disable_relay,
                peers,
                generation,
            } => {
                let secret_res = decode_secret_key_hex(&secret_key_hex);
                drop(secret_key_hex);

                match (
                    secret_res,
                    peers.iter().map(HelperPeer::to_meta).collect::<Result<Vec<_>, _>>(),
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
                            let prev_gen = a.generation.swap(generation, Ordering::AcqRel);
                            a.handle.set_peers(initial_peers);
                            let mut reply = status_reply(id, Some(a), build.as_deref());
                            reply.in_place_reused = true;
                            reply.previous_generation = Some(prev_gen);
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
                                                previous_generation: None,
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
                match peers.iter().map(HelperPeer::to_meta).collect::<Result<Vec<_>, _>>() {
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
                match send_stream_fd_interruptible(
                    &stream_sock,
                    &payload,
                    fd.as_raw_fd(),
                    &stop,
                    STREAM_SEND_BACKPRESSURE_LIMIT,
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        if !stop.load(Ordering::Acquire) {
                            eprintln!(
                                "thurmd --iroh-helper: dropping stream for {} after handoff queue saturation",
                                notice.peer_id
                            );
                        }
                    }
                    Err(e) => {
                        if !stop.load(Ordering::Acquire) {
                            eprintln!("thurmd --iroh-helper: send_stream_fd failed: {e}");
                        }
                        break;
                    }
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

/// Gate controlling whether `parent_stream_rx_loop` reads `SCM_RIGHTS` datagrams from the
/// handoff socket. Pausing it across `SIGUSR2` upgrade and during initial `adopt()` leaves
/// pending handoffs queued in the kernel socket buffer until parent policy is ready.
struct StreamRxGate {
    state: Mutex<StreamRxGateState>,
    cv: Condvar,
}

struct StreamRxGateState {
    active: bool,
    stop: bool,
    /// `true` only while a committed nonblocking `recvmsg` + `on_stream` dispatch is executing
    /// (never while blocked in `poll`).
    in_dispatch: bool,
}

impl StreamRxGate {
    fn new(initially_active: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(StreamRxGateState {
                active: initially_active,
                stop: false,
                in_dispatch: false,
            }),
            cv: Condvar::new(),
        })
    }

    /// Blocks `parent_stream_rx_loop` from committing any further nonblocking dequeues and waits
    /// for any already-committed receive + dispatch callback to finish.
    fn pause_and_quiesce(&self) {
        let mut s = self.state.lock();
        s.active = false;
        self.cv.notify_all();
        let deadline = Instant::now() + RETIRE_TIMEOUT;
        while s.in_dispatch && !s.stop {
            if self.cv.wait_until(&mut s, deadline).timed_out() {
                break;
            }
        }
    }

    fn set_active(&self, active: bool) {
        let mut s = self.state.lock();
        s.active = active;
        self.cv.notify_all();
    }

    fn stop(&self) {
        let mut s = self.state.lock();
        s.stop = true;
        self.cv.notify_all();
    }

    /// Waits until either `active` or `stop` without committing a receive. Returns `false` if
    /// stopped.
    fn wait_until_active_or_stop(&self) -> bool {
        let mut s = self.state.lock();
        loop {
            if s.stop {
                return false;
            }
            if s.active {
                return true;
            }
            self.cv.wait(&mut s);
        }
    }

    /// Atomically verifies the gate is still active and marks a committed receive + dispatch
    /// in flight. Returns `false` if paused or stopped while polling.
    fn try_begin_dispatch(&self) -> bool {
        let mut s = self.state.lock();
        if !s.active || s.stop {
            return false;
        }
        s.in_dispatch = true;
        true
    }

    fn finish_dispatch(&self) {
        let mut s = self.state.lock();
        s.in_dispatch = false;
        self.cv.notify_all();
    }
}

struct FinishDispatchGuard<'a>(&'a StreamRxGate);

impl Drop for FinishDispatchGuard<'_> {
    fn drop(&mut self) {
        self.0.finish_dispatch();
    }
}

struct RunningHelper {
    ctl: UnixStream,
    stream_sock: Arc<UnixDatagram>,
    pid: i32,
    reaper: Arc<ChildReaper>,
    supervisor_gen: u64,
    stream_gate: Arc<StreamRxGate>,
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
    /// Synchronized under `inner` so worker exit and `ctl_read_loop` helper detachment cannot race
    /// and drop a recovery notification.
    recovery_active: bool,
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
                recovery_active: false,
            }),
            next_id: AtomicU64::new(1),
        })
    }

    /// Returns the cached status snapshot without issuing any IPC (safe while holding locks).
    pub fn status(&self) -> HelperStatus {
        self.inner.lock().status.clone()
    }

    /// Queries the live helper with a bounded total deadline so user-facing `status` calls
    /// reflect home relay updates made after initial `Configure`. If another operation holds
    /// `self.ops`, returns the cached snapshot immediately rather than blocking behind a slow
    /// `Configure`/`SetPeers` RPC.
    pub fn refresh_status(self: &Arc<Self>) -> HelperStatus {
        let Some(_ops) = self.ops.try_lock() else {
            return self.status();
        };
        {
            let inner = self.inner.lock();
            if inner.helper.is_none() || inner.stopped {
                return inner.status.clone();
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        match self.request_timeout(HelperCommand::Status { id }, STATUS_REFRESH_TIMEOUT) {
            Ok(reply) => self.apply_reply_status(&reply),
            Err(e) => {
                let mut inner = self.inner.lock();
                let mut st = inner.status.clone();
                st.relay_url = None;
                st.error = Some(format!("iroh helper status refresh failed: {e}"));
                inner.status = st.clone();
                st
            }
        }
    }

    pub fn is_running(&self) -> bool {
        let inner = self.inner.lock();
        inner.helper.is_some() && inner.status.running
    }

    pub fn has_want(&self) -> bool {
        let inner = self.inner.lock();
        !inner.stopped && inner.want.is_some()
    }

    /// Pauses stream reception & crash restarts and acquires owned `FD_CLOEXEC` duplicates of both
    /// helper sockets under one lock so they stay valid through `exec()` or abort.
    pub fn prepare_upgrade_handoff(&self) -> Option<OwnedIrohHandoff> {
        let (gate, pid, ctl_raw, stream_raw) = {
            let mut inner = self.inner.lock();
            inner.stopped = true;
            let helper = inner.helper.as_ref()?;
            (
                Arc::clone(&helper.stream_gate),
                helper.pid,
                helper.ctl.as_raw_fd(),
                helper.stream_sock.as_raw_fd(),
            )
        };
        // Stop draining queued SCM_RIGHTS datagrams before exec so incoming streams stay in the
        // kernel buffer for the adopted image.
        gate.pause_and_quiesce();

        // Duplicate both sockets under the supervisor lock so the PID and duplicates are atomic.
        let inner = self.inner.lock();
        let helper = inner.helper.as_ref()?;
        if helper.pid != pid
            || helper.ctl.as_raw_fd() != ctl_raw
            || helper.stream_sock.as_raw_fd() != stream_raw
        {
            return None;
        }
        let dup_ctl = match dup_fd_cloexec(ctl_raw) {
            Ok(fd) => fd,
            Err(e) => {
                log::warn!("iroh: dup ctl fd for upgrade handoff failed: {e}");
                return None;
            }
        };
        let dup_stream = match dup_fd_cloexec(stream_raw) {
            Ok(fd) => fd,
            Err(e) => {
                log::warn!("iroh: dup stream fd for upgrade handoff failed: {e}");
                return None;
            }
        };
        let wire = IrohHandoff {
            pid,
            ctl_fd: dup_ctl.as_raw_fd(),
            stream_fd: dup_stream.as_raw_fd(),
        };
        Some(OwnedIrohHandoff {
            wire,
            _ctl: dup_ctl,
            _stream: dup_stream,
        })
    }

    /// Pauses stream reception & crash restarts and quiesces any already-committed stream
    /// dispatch without acquiring socket duplicates (used when `SIGUSR2` will not hand off the
    /// helper or when `suspend_for_upgrade` is called directly).
    pub fn pause_stream_rx_for_upgrade(&self) {
        let gate = {
            let mut inner = self.inner.lock();
            inner.stopped = true;
            inner.helper.as_ref().map(|h| Arc::clone(&h.stream_gate))
        };
        if let Some(gate) = gate {
            gate.pause_and_quiesce();
        }
    }

    /// Resumes stream reception and crash supervision after an aborted `SIGUSR2` upgrade.
    pub fn resume_after_upgrade_abort(&self) {
        let gate = {
            let mut inner = self.inner.lock();
            inner.stopped = false;
            inner.helper.as_ref().map(|h| Arc::clone(&h.stream_gate))
        };
        if let Some(gate) = gate {
            gate.set_active(true);
        }
    }

    /// Resumes stream reception once parent policy is installed after adoption/configuration.
    pub fn resume_stream_rx(&self) {
        let gate = self
            .inner
            .lock()
            .helper
            .as_ref()
            .map(|h| Arc::clone(&h.stream_gate));
        if let Some(gate) = gate {
            gate.set_active(true);
        }
    }

    /// Starts (if needed) and configures the isolated helper with `want`.
    ///
    /// Returns [`HelperConfigureOk`] on success, or [`HelperConfigureError`] distinguishing
    /// configuration rejection (fail closed) from helper exit/transport failure (arm recovery).
    pub fn configure(
        self: &Arc<Self>,
        want: HelperWant,
    ) -> Result<HelperConfigureOk, HelperConfigureError> {
        let _ops = self.ops.lock();
        {
            let mut inner = self.inner.lock();
            inner.stopped = false;
            inner.want = Some(want.clone());
        }
        if let Err(e) = self.ensure_spawned(true) {
            self.retire_and_schedule_recovery(&e);
            return Err(HelperConfigureError::TransportOrExit(e));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let reply = match self.request(HelperCommand::Configure {
            id,
            secret_key_hex: want.secret_key_hex.clone(),
            relay_url: want.relay_url.clone(),
            discovery: want.discovery,
            disable_relay: want.disable_relay,
            peers: want.peers.clone(),
            generation: want.generation,
        }) {
            Ok(r) => r,
            Err(e) => {
                // Helper exited or hung mid-Configure: retire it, keep `want`, and arm recovery.
                self.retire_and_schedule_recovery(&e);
                return Err(HelperConfigureError::TransportOrExit(e));
            }
        };
        let status = self.apply_reply_status(&reply);
        if !reply.ok {
            return Err(HelperConfigureError::ConfigRejected(
                reply
                    .error
                    .unwrap_or_else(|| "iroh helper configure failed".into()),
            ));
        }
        Ok(HelperConfigureOk {
            status,
            in_place_reused: reply.in_place_reused,
            previous_generation: reply.previous_generation,
        })
    }

    /// Updates the live peer allowlist in the running helper without restarting the QUIC endpoint.
    ///
    /// On live IPC failure, retires the unhealthy helper and schedules bounded recovery so the
    /// persisted allowlist is reconciled automatically.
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
        let reply = match self.request(HelperCommand::SetPeers { id, peers }) {
            Ok(r) => r,
            Err(e) => {
                self.retire_and_schedule_recovery(&e);
                return Err(e);
            }
        };
        let _ = self.apply_reply_status(&reply);
        if !reply.ok {
            let err = reply
                .error
                .unwrap_or_else(|| "iroh helper set_peers failed".into());
            self.retire_and_schedule_recovery(&err);
            return Err(err);
        }
        Ok(())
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

    /// Adopts a live helper handed over across a `SIGUSR2` in-place upgrade.
    ///
    /// Keeps the stream receiver **paused** until the daemon's initial `configure()` installs the
    /// validated allowlist and generation. Retires an unresponsive adopted helper immediately so
    /// the subsequent `configure()` can launch a fresh helper instead of waiting a second timeout.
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
        let adopted_gen = match self.attach(ctl, stream_sock, handoff.pid, reaper, false) {
            Ok(g) => g,
            Err(e) => {
                log::warn!("iroh: failed to attach adopted helper {}: {e}", handoff.pid);
                return;
            }
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        match self.request_timeout(HelperCommand::Status { id }, STATUS_REFRESH_TIMEOUT) {
            Ok(reply) if reply.ok => {
                let _ = self.apply_reply_status(&reply);
            }
            Ok(reply) => {
                log::warn!(
                    "iroh: adopted helper {} returned error to Status ({:?}); retiring",
                    handoff.pid,
                    reply.error
                );
                self.retire_locked();
                return;
            }
            Err(e) => {
                log::warn!(
                    "iroh: adopted helper {} unresponsive ({e}); retiring",
                    handoff.pid
                );
                self.retire_locked();
                return;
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
                    this.retire_and_schedule_recovery(&e);
                }
            });
    }

    fn retire_and_schedule_recovery(self: &Arc<Self>, reason: &str) {
        self.retire_locked();
        let should_recover = {
            let mut inner = self.inner.lock();
            inner.status.running = false;
            inner.status.relay_url = None;
            inner.status.error = Some(reason.to_owned());
            !inner.stopped && inner.want.is_some()
        };
        if should_recover {
            self.schedule_recovery(self.initial_backoff);
        }
    }

    fn schedule_recovery(self: &Arc<Self>, initial_wait: Duration) {
        {
            let mut inner = self.inner.lock();
            if inner.recovery_active || inner.stopped || inner.want.is_none() {
                return;
            }
            inner.recovery_active = true;
        }
        let this = Arc::clone(self);
        if let Err(e) = std::thread::Builder::new()
            .name("iroh-recover".into())
            .spawn(move || {
                this.recovery_loop(initial_wait);
            })
        {
            self.inner.lock().recovery_active = false;
            log::warn!("iroh: failed to spawn recovery thread: {e}");
        }
    }

    fn recovery_loop(self: Arc<Self>, initial_wait: Duration) {
        struct PanicReset<'a> {
            inner: &'a Mutex<SupervisorInner>,
            disarmed: bool,
        }
        impl Drop for PanicReset<'_> {
            fn drop(&mut self) {
                if !self.disarmed {
                    self.inner.lock().recovery_active = false;
                }
            }
        }
        let mut reset = PanicReset {
            inner: &self.inner,
            disarmed: false,
        };

        let mut wait = initial_wait;
        loop {
            log::warn!(
                "iroh: helper recovery scheduled in {} ms",
                wait.as_millis()
            );
            let deadline = Instant::now() + wait;
            while Instant::now() < deadline {
                let mut inner = self.inner.lock();
                if inner.stopped || inner.want.is_none() || inner.helper.is_some() {
                    inner.recovery_active = false;
                    reset.disarmed = true;
                    return;
                }
                drop(inner);
                std::thread::sleep(Duration::from_millis(50));
            }

            let _ops = self.ops.lock();
            let want = {
                let mut inner = self.inner.lock();
                if inner.stopped || inner.helper.is_some() {
                    inner.recovery_active = false;
                    reset.disarmed = true;
                    return;
                }
                match inner.want.clone() {
                    Some(w) => w,
                    None => {
                        inner.recovery_active = false;
                        reset.disarmed = true;
                        return;
                    }
                }
            };
            match self.spawn_and_configure_locked(&want) {
                Ok(status) => {
                    log::info!(
                        "iroh: helper recovered cleanly (endpoint_id={})",
                        status.endpoint_id.as_deref().unwrap_or("unknown")
                    );
                    // Atomically verify the replacement is still attached before releasing
                    // recovery ownership so a crash right after Configure cannot be dropped.
                    let should_exit = {
                        let mut inner = self.inner.lock();
                        if inner.helper.is_some() || inner.stopped || inner.want.is_none() {
                            inner.recovery_active = false;
                            reset.disarmed = true;
                            true
                        } else {
                            wait = inner.restart_backoff;
                            false
                        }
                    };
                    if should_exit {
                        return;
                    }
                }
                Err(e) => {
                    log::warn!("iroh: helper recovery attempt failed: {e}");
                    // Retire any attached helper that returned a Configure error so the next
                    // iteration can spawn cleanly instead of exiting on `helper.is_some()`.
                    self.retire_locked();
                    let mut inner = self.inner.lock();
                    inner.status.running = false;
                    inner.status.relay_url = None;
                    inner.status.error = Some(e);
                    wait = (wait * 2).min(MAX_BACKOFF);
                    inner.restart_backoff = wait;
                }
            }
        }
    }

    fn ensure_spawned(self: &Arc<Self>, stream_rx_active: bool) -> Result<(), String> {
        if self.inner.lock().helper.is_some() {
            return Ok(());
        }
        self.spawn_locked(stream_rx_active)
    }

    fn spawn_and_configure_locked(
        self: &Arc<Self>,
        want: &HelperWant,
    ) -> Result<HelperStatus, String> {
        self.ensure_spawned(true)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let reply = self.request(HelperCommand::Configure {
            id,
            secret_key_hex: want.secret_key_hex.clone(),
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

    fn spawn_locked(self: &Arc<Self>, stream_rx_active: bool) -> Result<(), String> {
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
        self.attach(ctl_ours, stream_ours, pid, reaper, stream_rx_active)
            .map(|_| ())
    }

    fn attach(
        self: &Arc<Self>,
        ctl: UnixStream,
        stream_sock: UnixDatagram,
        pid: i32,
        reaper: Arc<ChildReaper>,
        stream_rx_active: bool,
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
        let stream_gate = StreamRxGate::new(stream_rx_active);
        let stream_sock_bg = Arc::clone(&stream_sock);
        let stream_gate_bg = Arc::clone(&stream_gate);
        let on_stream = Arc::clone(&self.on_stream);
        let fatal_sup = Arc::clone(self);

        let supervisor_gen = {
            let mut inner = self.inner.lock();
            inner.supervisor_gen += 1;
            inner.supervisor_gen
        };

        let stream_thread = match std::thread::Builder::new()
            .name("iroh-stream-rx".into())
            .spawn(move || {
                let fatal =
                    parent_stream_rx_loop(stream_sock_bg, stream_gate_bg, on_stream);
                if let Some(err) = fatal {
                    fatal_sup.handle_fatal_stream_rx_error(supervisor_gen, err);
                }
            }) {
            Ok(t) => t,
            Err(e) => {
                reaper.kill_and_reap();
                return Err(format!("spawn iroh stream-rx thread: {e}"));
            }
        };

        {
            let mut inner = self.inner.lock();
            inner.helper = Some(RunningHelper {
                ctl,
                stream_sock,
                pid,
                reaper: Arc::clone(&reaper),
                supervisor_gen,
                stream_gate: Arc::clone(&stream_gate),
                stream_thread: Some(stream_thread),
            });
        }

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
                h.stream_gate.stop();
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

    fn handle_fatal_stream_rx_error(self: &Arc<Self>, supervisor_gen: u64, err: io::Error) {
        // Trigger retirement & recovery via the control socket (closing it lets `ctl_read_loop`
        // reap cleanly if it hasn't already exited) without deadlocking by joining ourselves.
        let ctl_to_close = {
            let inner = self.inner.lock();
            if inner.helper.as_ref().map(|h| h.supervisor_gen) == Some(supervisor_gen)
                && !inner.stopped
            {
                inner.helper.as_ref().and_then(|h| h.ctl.try_clone().ok())
            } else {
                None
            }
        };
        if let Some(ctl) = ctl_to_close {
            log::warn!(
                "iroh: fatal stream handoff receive error ({err}); recycling helper for recovery"
            );
            let _ = ctl.shutdown(Shutdown::Both);
        }
    }

    fn request(&self, cmd: HelperCommand) -> Result<HelperReply, String> {
        self.request_timeout(cmd, REQUEST_TIMEOUT)
    }

    fn request_timeout(
        &self,
        cmd: HelperCommand,
        timeout: Duration,
    ) -> Result<HelperReply, String> {
        let id = match &cmd {
            HelperCommand::Configure { id, .. }
            | HelperCommand::SetPeers { id, .. }
            | HelperCommand::RevokePeer { id, .. }
            | HelperCommand::Status { id }
            | HelperCommand::Shutdown { id } => *id,
        };
        let line = serialize_command_bounded(&cmd)?;
        drop(cmd);

        let (tx, rx) = bounded(1);
        let ctl_writer = {
            let mut inner = self.inner.lock();
            let Some(helper) = inner.helper.as_ref() else {
                return Err("iroh helper is not running".into());
            };
            let writer = helper
                .ctl
                .try_clone()
                .map_err(|e| format!("cloning iroh helper ctl socket: {e}"))?;
            inner.pending.insert(id, tx);
            writer
        };
        let deadline = Instant::now() + timeout;
        let write_budget = deadline.saturating_duration_since(Instant::now());
        if write_budget.is_zero() {
            self.inner.lock().pending.remove(&id);
            return Err("iroh helper did not answer in time".into());
        }
        let _ = ctl_writer.set_write_timeout(Some(write_budget));
        let mut ctl_writer = ctl_writer;
        let write_res = ctl_writer
            .write_all(&line)
            .and_then(|_| ctl_writer.flush());
        drop(line);
        if let Err(e) = write_res {
            self.inner.lock().pending.remove(&id);
            return Err(format!("sending command to iroh helper: {e}"));
        }
        let reply_budget = deadline.saturating_duration_since(Instant::now());
        if reply_budget.is_zero() {
            self.inner.lock().pending.remove(&id);
            return Err("iroh helper did not answer in time".into());
        }
        match rx.recv_timeout(reply_budget) {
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
        helper.stream_gate.stop();
        let _ = helper.ctl.shutdown(Shutdown::Both);
        if let Some(t) = helper.stream_thread.take() {
            let _ = t.join();
        }
        // Close our copy of `stream_sock` before waiting on the helper so any blocked datagram
        // send in the child gets an immediate socket error.
        drop(helper.stream_sock);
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
                    h.stream_gate.stop();
                    thread = h.stream_thread.take();
                }
                for (_, tx) in inner.pending.drain() {
                    let _ = tx.send(Err("iroh helper exited unexpectedly".into()));
                }
                inner.build = None;
                let restart = !inner.stopped && inner.want.is_some();
                if restart {
                    inner.status.running = false;
                    inner.status.relay_url = None;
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

        if should_restart {
            log::warn!(
                "iroh: helper {pid} exited unexpectedly; scheduling recovery"
            );
            self.schedule_recovery(backoff);
        }
    }
}

/// Receives `SCM_RIGHTS` stream handoffs while `gate` is active. Returns `Some(err)` only on an
/// unrecoverable socket failure (when not stopped), so the supervisor can recycle the helper.
///
/// Readiness polling happens **outside** the gate's committed-dispatch window; after `poll`
/// reports readability, the loop re-checks `gate.try_begin_dispatch()` before issuing a
/// nonblocking `recvmsg` so a stream arriving during `SIGUSR2` pause stays queued in the kernel
/// socket buffer for the new image rather than being dequeued and rejected by the old daemon.
fn parent_stream_rx_loop(
    stream_sock: Arc<UnixDatagram>,
    gate: Arc<StreamRxGate>,
    on_stream: StreamCallback,
) -> Option<io::Error> {
    let mut buf = [0u8; MAX_STREAM_NOTICE_BYTES];
    loop {
        if !gate.wait_until_active_or_stop() {
            return None;
        }
        match poll_stream_readable(&stream_sock, ACCEPT_POLL_INTERVAL) {
            PollReady::Timeout => continue,
            PollReady::Error(e) => {
                let stopped = gate.state.lock().stop;
                if !stopped {
                    log::debug!("iroh: stream handoff socket poll error: {e}");
                    return Some(e);
                }
                return None;
            }
            PollReady::Ready => {}
        }
        if !gate.try_begin_dispatch() {
            continue;
        }
        let backoff_for_fd_exhaustion = {
            let _dispatch_guard = FinishDispatchGuard(&gate);
            match receive_one_stream_nonblocking(&stream_sock, &mut buf) {
                ReceiveStep::Timeout => false,
                ReceiveStep::Message(n, Some(fd)) => {
                    match serde_json::from_slice::<StreamNotice>(&buf[..n]) {
                        Ok(notice) => match PeerId::from_str(notice.peer_id.trim()) {
                            Ok(peer_id) => {
                                let unix_stream = UnixStream::from(fd);
                                let _ = unix_stream.set_nonblocking(false);
                                let iroh_stream = IrohStream::from_helper_fd(
                                    unix_stream,
                                    peer_id,
                                    notice.peer_name,
                                );
                                on_stream(iroh_stream, notice.generation);
                            }
                            Err(_) => {
                                log::warn!(
                                    "iroh: invalid peer_id in helper stream notice; dropping FD"
                                );
                            }
                        },
                        Err(_) => {
                            log::warn!("iroh: invalid stream notice JSON from helper; dropping FD");
                        }
                    }
                    false
                }
                ReceiveStep::Message(_, None) => {
                    log::warn!("iroh: helper sent stream notice without SCM_RIGHTS FD");
                    false
                }
                ReceiveStep::RecoverableError(e) => {
                    let fd_exhausted = matches!(
                        e.raw_os_error(),
                        Some(
                            libc::EMFILE
                                | libc::ENFILE
                                | libc::EMSGSIZE
                                | libc::ENOMEM
                                | libc::ENOBUFS
                        )
                    );
                    log::warn!("iroh: dropping recoverable helper stream handoff error: {e}");
                    fd_exhausted
                }
                ReceiveStep::FatalError(e) => {
                    let stopped = gate.state.lock().stop;
                    if !stopped {
                        log::debug!("iroh: stream handoff socket closed: {e}");
                        return Some(e);
                    }
                    return None;
                }
            }
        };
        if backoff_for_fd_exhaustion {
            std::thread::sleep(FD_EXHAUSTION_BACKOFF);
        }
    }
}

enum PollReady {
    Ready,
    Timeout,
    Error(io::Error),
}

fn poll_stream_readable(stream_sock: &UnixDatagram, timeout: Duration) -> PollReady {
    let mut pfd = libc::pollfd {
        fd: stream_sock.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let pr = unsafe {
        libc::poll(
            &mut pfd,
            1,
            timeout.as_millis().min(i32::MAX as u128) as libc::c_int,
        )
    };
    if pr == 0 {
        return PollReady::Timeout;
    }
    if pr < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return PollReady::Timeout;
        }
        return PollReady::Error(err);
    }
    PollReady::Ready
}

enum ReceiveStep {
    Timeout,
    Message(usize, Option<OwnedFd>),
    RecoverableError(io::Error),
    FatalError(io::Error),
}

fn receive_one_stream_nonblocking(stream_sock: &UnixDatagram, buf: &mut [u8]) -> ReceiveStep {
    #[cfg(not(target_os = "linux"))]
    let recv_res = {
        // Hold `SPAWN_LOCK` only across non-blocking `recvmsg` + `FD_CLOEXEC` so concurrent child
        // spawns cannot inherit a freshly transferred FD on platforms without `MSG_CMSG_CLOEXEC`.
        let _spawning = crate::pty::SPAWN_LOCK.lock();
        recv_stream_fd_flags(stream_sock, buf, libc::MSG_DONTWAIT)
    };
    #[cfg(target_os = "linux")]
    let recv_res = recv_stream_fd_flags(stream_sock, buf, libc::MSG_DONTWAIT);

    match recv_res {
        Ok((n, fd)) => ReceiveStep::Message(n, fd),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            ReceiveStep::Timeout
        }
        // Linux signals descriptor-table exhaustion on `SCM_RIGHTS` via `MSG_CTRUNC` ->
        // `InvalidData`; macOS/XNU `unp_externalize` returns `EMSGSIZE` when no descriptor slots
        // remain (and other Unix/BSD paths can return `EMFILE`/`ENFILE`/`ENOMEM`/`ENOBUFS`).
        Err(e)
            if e.kind() == io::ErrorKind::InvalidData
                || matches!(
                    e.raw_os_error(),
                    Some(
                        libc::EMFILE
                            | libc::ENFILE
                            | libc::EMSGSIZE
                            | libc::ENOMEM
                            | libc::ENOBUFS
                    )
                ) =>
        {
            ReceiveStep::RecoverableError(e)
        }
        Err(e) => ReceiveStep::FatalError(e),
    }
}

/// Drops an unused [`IrohHandoff`]'s inherited FDs (for example, if adoption is skipped).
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
    use std::os::unix::fs::PermissionsExt as _;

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

    #[test]
    fn send_stream_fd_interruptible_unblocks_on_stop_when_queue_saturated() {
        let (tx, _rx) = UnixDatagram::pair().unwrap();
        let (_a, b) = UnixStream::pair().unwrap();
        let b_fd: OwnedFd = b.into();
        let payload = vec![b'x'; 1024];

        // Fill the kernel datagram queue until MSG_DONTWAIT reports backpressure.
        let mut filled = 0usize;
        while send_stream_fd_flags(&tx, &payload, b_fd.as_raw_fd(), libc::MSG_DONTWAIT).is_ok() {
            filled += 1;
            if filled > 10_000 {
                break;
            }
        }
        assert!(filled > 0, "expected at least one datagram queued");

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            stop_bg.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let delivered = send_stream_fd_interruptible(
            &tx,
            &payload,
            b_fd.as_raw_fd(),
            &stop,
            Duration::from_secs(5),
        )
        .expect("stop should return Ok(false), not error");
        t.join().unwrap();
        assert!(!delivered);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "saturated forwarder must stop promptly when stop flag is set"
        );
    }

    #[test]
    fn parent_stream_rx_recovers_after_truncated_or_invalid_datagram() {
        let (tx, rx) = UnixDatagram::pair().unwrap();
        rx.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let rx = Arc::new(rx);
        let gate = StreamRxGate::new(true);
        let gate_bg = Arc::clone(&gate);
        let (delivered_tx, delivered_rx) = bounded(4);
        let rx_bg = Arc::clone(&rx);
        let handle = std::thread::spawn(move || {
            parent_stream_rx_loop(
                rx_bg,
                gate_bg,
                Arc::new(move |stream, gen_id| {
                    let _ = delivered_tx.send((stream.peer_id(), gen_id));
                }),
            )
        });

        // 1. Send an oversized datagram (triggers MSG_TRUNC -> InvalidData in recv_stream_fd_flags).
        let huge = vec![b'A'; MAX_STREAM_NOTICE_BYTES + 256];
        let _ = tx.send(&huge);
        // 2. Send a valid-length notice without an FD and invalid JSON.
        let _ = tx.send(b"{not-json");

        // 3. Follow up with a completely valid SCM_RIGHTS handoff: receiver must still be alive!
        let peer_id = PeerId::from(thurm_iroh::generate_secret_key().public());
        let (_a, b) = UnixStream::pair().unwrap();
        let b_fd: OwnedFd = b.into();
        let notice = serde_json::to_vec(&StreamNotice {
            peer_id: peer_id.to_string(),
            peer_name: Some("recovered".into()),
            generation: 9,
        })
        .unwrap();
        send_stream_fd(&tx, &notice, b_fd.as_raw_fd()).unwrap();
        drop(b_fd);

        let (got_peer, got_gen) = delivered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("receiver must remain alive after InvalidData");
        assert_eq!(got_peer, peer_id);
        assert_eq!(got_gen, 9);

        gate.stop();
        assert!(handle.join().unwrap().is_none());
    }

    #[test]
    fn recovery_retries_when_first_replacement_fails_configure_without_closing_ctl() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-iroh-recover-retry-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let counter_path = dir.join("attempt");
        let stub_exe = dir.join("fake-helper.sh");
        let ep_id = PeerId::from(thurm_iroh::generate_secret_key().public()).to_string();

        // Attempt 1: answer Configure with ok=false and stay alive (keep ctl open!).
        // Attempt 2+: answer Configure with ok=true, running=true, and stay alive until EOF.
        let script = format!(
            r#"#!/bin/sh
n=0
if [ -f "{counter}" ]; then
  n=$(cat "{counter}")
fi
n=$((n + 1))
printf '%s' "$n" > "{counter}"
while IFS= read -r line <&3; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  if [ "$n" -eq 1 ]; then
    printf '{{"id":%s,"ok":false,"running":false,"error":"transient bind error"}}\n' "$id" >&3
  else
    printf '{{"id":%s,"ok":true,"running":true,"endpoint_id":"{ep}","relay_url":"https://relay.example.com"}}\n' "$id" >&3
  fi
done
"#,
            counter = counter_path.display(),
            ep = ep_id
        );
        std::fs::write(&stub_exe, script).unwrap();
        std::fs::set_permissions(&stub_exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sup = HelperSupervisor::with_backoff(
            stub_exe,
            Duration::from_millis(50),
            |_stream, _gen| {},
        );
        let sk = thurm_iroh::generate_secret_key();
        let want = HelperWant {
            secret_key_hex: encode_secret_key_hex(&sk),
            relay_url: None,
            discovery: false,
            disable_relay: true,
            peers: Vec::new(),
            generation: 1,
        };

        // Arm desired state directly and trigger recovery (simulating a helper crash).
        {
            let mut inner = sup.inner.lock();
            inner.want = Some(want);
            inner.stopped = false;
        }
        sup.schedule_recovery(Duration::from_millis(20));

        let deadline = Instant::now() + Duration::from_secs(5);
        while !sup.is_running() {
            assert!(
                Instant::now() < deadline,
                "supervisor must retry past first failed Configure and recover: {:?}",
                sup.status()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(sup.status().endpoint_id.as_deref(), Some(ep_id.as_str()));
        let attempts: usize = std::fs::read_to_string(&counter_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(attempts >= 2, "expected at least 2 spawn attempts, got {attempts}");

        sup.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_line_reader_reads_bounded_lines_and_rejects_oversized() {
        let (mut a, b) = UnixStream::pair().unwrap();
        a.write_all(b"{\"cmd\":\"status\",\"id\":1}\n").unwrap();
        a.write_all(b"01234567890123456789\n").unwrap();
        drop(a);

        let mut reader = SecretLineReader::new(b);
        let first = reader.read_line_bounded(64).unwrap().unwrap();
        assert_eq!(&*first, "{\"cmd\":\"status\",\"id\":1}");

        let err = reader.read_line_bounded(10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn stream_arriving_after_pause_stays_queued_and_in_flight_dispatch_quiesces() {
        let (tx, rx) = UnixDatagram::pair().unwrap();
        let rx = Arc::new(rx);
        let gate = StreamRxGate::new(true);
        let (started_tx, started_rx) = bounded(2);
        let (release_tx, release_rx) = bounded(2);
        let (delivered_tx, delivered_rx) = bounded(4);
        let rx_bg = Arc::clone(&rx);
        let gate_bg = Arc::clone(&gate);
        let handle = std::thread::spawn(move || {
            parent_stream_rx_loop(
                rx_bg,
                gate_bg,
                Arc::new(move |stream, gen_id| {
                    let _ = started_tx.send(gen_id);
                    if gen_id == 1 {
                        // Hold the first committed dispatch open until the test lets it finish.
                        let _ = release_rx.recv_timeout(Duration::from_secs(5));
                    }
                    let _ = delivered_tx.send((stream.peer_id(), gen_id));
                }),
            )
        });

        let send_notice = |gen_id: u64| {
            let peer_id = PeerId::from(thurm_iroh::generate_secret_key().public());
            let (_a, b) = UnixStream::pair().unwrap();
            let b_fd: OwnedFd = b.into();
            let notice = serde_json::to_vec(&StreamNotice {
                peer_id: peer_id.to_string(),
                peer_name: None,
                generation: gen_id,
            })
            .unwrap();
            send_stream_fd(&tx, &notice, b_fd.as_raw_fd()).unwrap();
            drop(b_fd);
            peer_id
        };

        // 1. Trigger a committed dispatch and start pausing while it is inside `on_stream`.
        let p1 = send_notice(1);
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 1);

        let gate_pause = Arc::clone(&gate);
        let (paused_tx, paused_rx) = bounded(1);
        let pause_thread = std::thread::spawn(move || {
            gate_pause.pause_and_quiesce();
            let _ = paused_tx.send(());
        });

        // `pause_and_quiesce` must wait for the in-flight dispatch to finish.
        assert!(
            paused_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "pause_and_quiesce must wait for in-flight dispatch"
        );
        release_tx.send(()).unwrap();
        paused_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("pause_and_quiesce should return once in-flight dispatch finishes");
        pause_thread.join().unwrap();
        assert_eq!(
            delivered_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            (p1, 1)
        );

        // 2. A stream arriving AFTER pause must stay queued in the kernel socket (not dequeued).
        let p2 = send_notice(2);
        assert!(
            delivered_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "stream arriving after pause must stay queued, not be dequeued"
        );

        // 3. Re-enabling the gate (or adopting the socket) delivers the queued stream intact.
        gate.set_active(true);
        assert_eq!(
            delivered_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            (p2, 2)
        );

        gate.stop();
        assert!(handle.join().unwrap().is_none());
    }

    #[test]
    fn refresh_status_returns_cached_promptly_when_ops_lock_is_busy() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-iroh-status-busy-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stub_exe = dir.join("hang-set-peers.sh");
        let ep_id = PeerId::from(thurm_iroh::generate_secret_key().public()).to_string();

        // Answers Configure immediately, then stalls on SetPeers.
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line <&3; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"cmd":"set_peers"'*)
      sleep 5
      ;;
    *)
      printf '{{"id":%s,"ok":true,"running":true,"endpoint_id":"{ep}","relay_url":"https://relay.example.com"}}\n' "$id" >&3
      ;;
  esac
done
"#,
            ep = ep_id
        );
        std::fs::write(&stub_exe, script).unwrap();
        std::fs::set_permissions(&stub_exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sup = HelperSupervisor::with_backoff(
            stub_exe,
            Duration::from_secs(60),
            |_stream, _gen| {},
        );
        let sk = thurm_iroh::generate_secret_key();
        let want = HelperWant {
            secret_key_hex: encode_secret_key_hex(&sk),
            relay_url: None,
            discovery: false,
            disable_relay: true,
            peers: Vec::new(),
            generation: 1,
        };
        sup.configure(want).expect("initial configure should succeed");

        // Hold `ops` via an unanswered `set_peers` on a background thread.
        let sup_bg = Arc::clone(&sup);
        let (entered_tx, entered_rx) = bounded(1);
        let set_peers_thread = std::thread::spawn(move || {
            let _ = entered_tx.send(());
            let _ = sup_bg.set_peers(Vec::new());
        });
        entered_rx.recv().unwrap();
        // Wait briefly until `set_peers` has acquired `ops`.
        let lock_deadline = Instant::now() + Duration::from_secs(2);
        while sup.ops.try_lock().is_some() && Instant::now() < lock_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }

        let started = Instant::now();
        let st = sup.refresh_status();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(250),
            "refresh_status must return cached status promptly when ops is busy (took {elapsed:?})"
        );
        assert!(st.running);
        assert_eq!(st.endpoint_id.as_deref(), Some(ep_id.as_str()));

        // Close the helper cleanly so the hung set_peers unblocks immediately.
        let ctl_shutdown = sup
            .inner
            .lock()
            .helper
            .as_ref()
            .and_then(|h| h.ctl.try_clone().ok());
        if let Some(ctl) = ctl_shutdown {
            let _ = ctl.shutdown(Shutdown::Both);
        }
        let _ = set_peers_thread.join();
        sup.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_continues_if_replacement_exits_right_after_configure() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-iroh-recover-quick-exit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let counter_path = dir.join("attempt");
        let stub_exe = dir.join("quick-exit-helper.sh");
        let ep_id = PeerId::from(thurm_iroh::generate_secret_key().public()).to_string();

        // Attempt 1: answer Configure with ok=true and IMMEDIATELY exit (races recovery exit).
        // Attempt 2+: answer Configure with ok=true and stay alive.
        let script = format!(
            r#"#!/bin/sh
n=0
if [ -f "{counter}" ]; then
  n=$(cat "{counter}")
fi
n=$((n + 1))
printf '%s' "$n" > "{counter}"
while IFS= read -r line <&3; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  printf '{{"id":%s,"ok":true,"running":true,"endpoint_id":"{ep}"}}\n' "$id" >&3
  if [ "$n" -eq 1 ]; then
    exit 0
  fi
done
"#,
            counter = counter_path.display(),
            ep = ep_id
        );
        std::fs::write(&stub_exe, script).unwrap();
        std::fs::set_permissions(&stub_exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sup = HelperSupervisor::with_backoff(
            stub_exe,
            Duration::from_millis(30),
            |_stream, _gen| {},
        );
        let sk = thurm_iroh::generate_secret_key();
        let want = HelperWant {
            secret_key_hex: encode_secret_key_hex(&sk),
            relay_url: None,
            discovery: false,
            disable_relay: true,
            peers: Vec::new(),
            generation: 1,
        };
        {
            let mut inner = sup.inner.lock();
            inner.want = Some(want);
            inner.stopped = false;
        }
        sup.schedule_recovery(Duration::from_millis(20));

        // Wait until attempt >= 2 has settled and helper is stably running.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let attempts: usize = std::fs::read_to_string(&counter_path)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            if attempts >= 2 && sup.is_running() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "supervisor lost crash notification after quick-exit replacement (attempts={attempts}, status={:?})",
                sup.status()
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        sup.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
