//! Unix socket server: one reader and one writer thread per client connection.

use std::io::{BufWriter, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use thurm_proto::codec;
use thurm_proto::{Envelope, Request, Response, ServerMessage};

use crate::daemon::Daemon;

pub(crate) const MAX_ACTIVE_CLIENTS: usize = 256;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(30);
const DESKTOP_SILENCE: Duration = Duration::from_secs(60);
const FRAME_PREALLOC_CAP: usize = 64 * 1024;
const FRAME_SCRATCH_LEN: usize = 16 * 1024;

pub(crate) enum DaemonStream {
    Unix(UnixStream),
    Wg(thurm_wg::WgTcpStream),
    Iroh(thurm_iroh::IrohStream),
}

impl From<UnixStream> for DaemonStream {
    fn from(s: UnixStream) -> Self {
        Self::Unix(s)
    }
}

impl From<thurm_wg::WgTcpStream> for DaemonStream {
    fn from(s: thurm_wg::WgTcpStream) -> Self {
        Self::Wg(s)
    }
}

impl From<thurm_iroh::IrohStream> for DaemonStream {
    fn from(s: thurm_iroh::IrohStream) -> Self {
        Self::Iroh(s)
    }
}

impl DaemonStream {
    pub fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            Self::Unix(s) => s.try_clone().map(Self::Unix),
            Self::Wg(s) => s.try_clone().map(Self::Wg),
            Self::Iroh(s) => s.try_clone().map(Self::Iroh),
        }
    }

    pub fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.set_read_timeout(dur),
            Self::Wg(s) => s.set_read_timeout(dur),
            Self::Iroh(s) => s.set_read_timeout(dur),
        }
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.set_write_timeout(dur),
            Self::Wg(s) => s.set_write_timeout(dur),
            Self::Iroh(s) => s.set_write_timeout(dur),
        }
    }

    pub fn shutdown(&self, how: std::net::Shutdown) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.shutdown(how),
            Self::Wg(s) => s.shutdown(how),
            Self::Iroh(s) => s.shutdown(how),
        }
    }

    #[allow(dead_code)]
    pub fn as_unix(&self) -> Option<&UnixStream> {
        match self {
            Self::Unix(s) => Some(s),
            Self::Wg(_) | Self::Iroh(_) => None,
        }
    }
}

impl Read for DaemonStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(s) => s.read(buf),
            Self::Wg(s) => s.read(buf),
            Self::Iroh(s) => s.read(buf),
        }
    }
}

impl Write for DaemonStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(s) => s.write(buf),
            Self::Wg(s) => s.write(buf),
            Self::Iroh(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.flush(),
            Self::Wg(s) => s.flush(),
            Self::Iroh(s) => s.flush(),
        }
    }
}

pub(crate) struct ClientSlot {
    active: Arc<AtomicUsize>,
}

impl ClientSlot {
    pub(crate) fn try_acquire(active: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < limit).then_some(n + 1)
            })
            .ok()
            .map(|_| Self {
                active: Arc::clone(active),
            })
    }
}

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn serve(daemon: Arc<Daemon>, listener: UnixListener) {
    let active = Arc::clone(&daemon.active_clients);
    for stream in listener.incoming() {
        if daemon.shutdown.load(Ordering::Relaxed) {
            break;
        }
        match stream {
            Ok(stream) => {
                let Some(slot) = ClientSlot::try_acquire(&active, MAX_ACTIVE_CLIENTS) else {
                    log::warn!(
                        "refusing connection: active client limit ({MAX_ACTIVE_CLIENTS}) reached"
                    );
                    drop(stream);
                    continue;
                };
                let daemon = daemon.clone();
                if let Err(e) = std::thread::Builder::new()
                    .name("client".into())
                    .spawn(move || {
                        let _slot = slot;
                        handle_client(daemon, stream);
                    })
                {
                    log::warn!("failed to spawn client thread: {e}");
                }
            }
            Err(e) => log::warn!("accept failed: {e}"),
        }
    }
}

/// `HANDSHAKE_TIMEOUT`, or `THURM_HANDSHAKE_TIMEOUT_MS` (tests).
fn handshake_timeout() -> Duration {
    std::env::var("THURM_HANDSHAKE_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(HANDSHAKE_TIMEOUT)
}

/// `MOBILE_SILENCE`, or `THURM_MOBILE_SILENCE_MS` (tests).
fn mobile_silence() -> Duration {
    std::env::var("THURM_MOBILE_SILENCE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(thurm_proto::MOBILE_SILENCE)
}

/// `WRITE_STALL_TIMEOUT`, or `THURM_WRITE_STALL_MS` (tests).
fn write_stall_timeout() -> Duration {
    std::env::var("THURM_WRITE_STALL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(WRITE_STALL_TIMEOUT)
}

/// `DESKTOP_SILENCE`, or `THURM_DESKTOP_SILENCE_MS` (tests).
fn desktop_silence() -> Duration {
    std::env::var("THURM_DESKTOP_SILENCE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(DESKTOP_SILENCE)
}

#[derive(Clone, Copy)]
struct ClientTimeouts {
    handshake: Duration,
    write_stall: Duration,
    desktop_silence: Duration,
}

/// Whether a client whose socket took bytes within `silence` of `now` is still there. A phone
/// whose session loop is busy with output can't ping, but its connection is alive.
fn written_within(last_written: Instant, now: Instant, silence: Duration) -> bool {
    now.saturating_duration_since(last_written) < silence
}

/// The socket under the writer's buffer: stamps the time on every write that takes bytes, so a
/// large write that is still moving counts as progress.
struct Progress<W> {
    inner: W,
    at: Arc<Mutex<Instant>>,
}

impl<W: Write> Write for Progress<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        if n > 0 {
            *self.at.lock() = Instant::now();
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Reads length-prefixed frames that may arrive in pieces. A partial frame is kept across read
/// timeouts: a `read_exact` that times out has already taken some of the frame.
#[derive(Default)]
struct Frames {
    len: [u8; 4],
    len_read: usize,
    body: Vec<u8>,
    body_len: usize,
}

impl Frames {
    /// The next whole frame, or `Ok(None)` when the connection ends between frames. A timeout is
    /// an error; what was read of the frame stays for the next call.
    fn read<R: Read>(&mut self, r: &mut R) -> std::io::Result<Option<Vec<u8>>> {
        loop {
            if self.len_read < self.len.len() {
                let n = read_some(r, &mut self.len[self.len_read..])?;
                if n == 0 {
                    return if self.len_read == 0 {
                        Ok(None)
                    } else {
                        Err(ended_mid_frame())
                    };
                }
                self.len_read += n;
                if self.len_read == self.len.len() {
                    let len = u32::from_le_bytes(self.len) as usize;
                    if len > codec::MAX_MESSAGE {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "message too large",
                        ));
                    }
                    self.body_len = len;
                    self.body = Vec::with_capacity(len.min(FRAME_PREALLOC_CAP));
                }
            } else if self.body.len() < self.body_len {
                let mut scratch = [0u8; FRAME_SCRATCH_LEN];
                let to_read = (self.body_len - self.body.len()).min(scratch.len());
                let n = read_some(r, &mut scratch[..to_read])?;
                if n == 0 {
                    return Err(ended_mid_frame());
                }
                self.body.extend_from_slice(&scratch[..n]);
            } else {
                return Ok(Some(std::mem::take(self).body));
            }
        }
    }
}

fn read_some<R: Read>(r: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match r.read(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

fn ended_mid_frame() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "the connection ended in a frame",
    )
}

enum StartFrame {
    Ingress(thurm_proto::IngressPreamble, bool),
    Frame(Vec<u8>),
}

/// Reads how a connection starts: an ingress preamble (`thurm_proto::tailnet`), or the first
/// frame, returned whole so it isn't lost.
fn read_start<R: Read>(r: &mut R) -> std::io::Result<StartFrame> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len);
    if len == thurm_proto::tailnet::INGRESS_MAGIC {
        let (preamble, is_owner) = thurm_proto::tailnet::read_ingress_with_share(r)?;
        return Ok(StartFrame::Ingress(preamble, is_owner));
    }
    let frame = codec::read_payload(r, len as usize)?;
    Ok(StartFrame::Frame(frame))
}

fn handle_client(daemon: Arc<Daemon>, stream: UnixStream) {
    handle_client_with_timeouts(
        daemon,
        stream,
        ClientTimeouts {
            handshake: handshake_timeout(),
            write_stall: write_stall_timeout(),
            desktop_silence: desktop_silence(),
        },
    );
}

#[cfg(test)]
pub(crate) fn serve_one_for_test(daemon: Arc<Daemon>, stream: UnixStream) {
    handle_client(daemon, stream);
}

#[cfg(test)]
fn handle_client_with_timeout(daemon: Arc<Daemon>, stream: UnixStream, timeout: Duration) {
    handle_client_with_timeouts(
        daemon,
        stream,
        ClientTimeouts {
            handshake: timeout,
            write_stall: write_stall_timeout(),
            desktop_silence: desktop_silence(),
        },
    );
}

#[cfg(test)]
fn handle_client_with_timeout_and_trust(
    daemon: Arc<Daemon>,
    stream: UnixStream,
    timeout: Duration,
    allow_unverified_ingress: bool,
) {
    handle_client_with_timeouts_and_trust(
        daemon,
        stream,
        ClientTimeouts {
            handshake: timeout,
            write_stall: write_stall_timeout(),
            desktop_silence: desktop_silence(),
        },
        allow_unverified_ingress,
    );
}

fn handle_client_with_timeouts(daemon: Arc<Daemon>, stream: UnixStream, timeouts: ClientTimeouts) {
    handle_client_with_timeouts_and_trust(
        daemon,
        stream,
        timeouts,
        !crate::daemon::ext::verifies_its_app() && crate::daemon::ext::unverified_ui_allowed(),
    );
}

pub fn handle_wg_client(
    daemon: Arc<Daemon>,
    stream: thurm_wg::WgTcpStream,
    principal: thurm_proto::Principal,
) {
    handle_wg_client_with_timeouts(
        daemon,
        stream,
        principal,
        ClientTimeouts {
            handshake: handshake_timeout(),
            write_stall: write_stall_timeout(),
            desktop_silence: desktop_silence(),
        },
    );
}

fn handle_wg_client_with_timeouts(
    daemon: Arc<Daemon>,
    stream: thurm_wg::WgTcpStream,
    principal: thurm_proto::Principal,
    timeouts: ClientTimeouts,
) {
    crate::daemon::interactive_qos();
    if principal.kind != thurm_proto::PrincipalKind::WireGuard
        || principal.node.as_deref().is_none_or(str::is_empty)
    {
        log::warn!("rejecting wireguard client with invalid principal");
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return;
    }
    if timeouts.handshake.is_zero() {
        return;
    }
    let stream = DaemonStream::Wg(stream);
    let reader = std::io::BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("clone wg stream: {e}");
            return;
        }
    });
    let handshake_deadline = Instant::now() + timeouts.handshake;
    let _ = reader.get_ref().set_read_timeout(Some(timeouts.handshake));
    // Intentionally skips `read_start` / `INGRESS_MAGIC`: a WireGuard peer cannot inject a
    // spoofed ingress preamble and goes straight into length-prefixed frame decoding.
    handle_connected_client(
        daemon,
        stream,
        reader,
        principal,
        None,
        None,
        None,
        false,
        0,
        handshake_deadline,
        timeouts,
    );
}

#[cfg(test)]
pub fn handle_iroh_client(
    daemon: Arc<Daemon>,
    stream: thurm_iroh::IrohStream,
    principal: thurm_proto::Principal,
) {
    handle_iroh_client_with_generation(daemon, stream, principal, 0);
}

pub fn handle_iroh_client_with_generation(
    daemon: Arc<Daemon>,
    stream: thurm_iroh::IrohStream,
    principal: thurm_proto::Principal,
    iroh_generation: u64,
) {
    handle_iroh_client_with_timeouts(
        daemon,
        stream,
        principal,
        iroh_generation,
        ClientTimeouts {
            handshake: handshake_timeout(),
            write_stall: write_stall_timeout(),
            desktop_silence: desktop_silence(),
        },
    );
}

fn handle_iroh_client_with_timeouts(
    daemon: Arc<Daemon>,
    stream: thurm_iroh::IrohStream,
    principal: thurm_proto::Principal,
    iroh_generation: u64,
    timeouts: ClientTimeouts,
) {
    crate::daemon::interactive_qos();
    if principal.kind != thurm_proto::PrincipalKind::Iroh
        || !principal.node.as_deref().is_some_and(|n| !n.is_empty())
    {
        log::warn!("rejecting iroh client with invalid principal");
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return;
    }
    if timeouts.handshake.is_zero() {
        return;
    }
    let stream = DaemonStream::Iroh(stream);
    let reader = std::io::BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("clone iroh stream: {e}");
            return;
        }
    });
    let handshake_deadline = Instant::now() + timeouts.handshake;
    let _ = reader.get_ref().set_read_timeout(Some(timeouts.handshake));
    // Intentionally skips `read_start` / `INGRESS_MAGIC`: an Iroh QUIC peer cannot inject a
    // spoofed ingress preamble and goes straight into length-prefixed frame decoding.
    handle_connected_client(
        daemon,
        stream,
        reader,
        principal,
        None,
        None,
        None,
        false,
        iroh_generation,
        handshake_deadline,
        timeouts,
    );
}

fn handle_client_with_timeouts_and_trust(
    daemon: Arc<Daemon>,
    stream: UnixStream,
    timeouts: ClientTimeouts,
    allow_unverified_ingress: bool,
) {
    crate::daemon::interactive_qos();
    let timeout = timeouts.handshake;
    if !thurm_config::peer_may_use_daemon(&stream) {
        log::warn!("rejecting connection from another user");
        return;
    }
    if timeout.is_zero() {
        return;
    }
    let stream = DaemonStream::Unix(stream);
    let mut reader = std::io::BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("clone stream: {e}");
            return;
        }
    });
    let handshake_deadline = Instant::now() + timeout;
    let _ = reader.get_ref().set_read_timeout(Some(timeout));
    // A tailnet caller's connection starts with who it is (from the Tailscale helper); any
    // other starts with its first frame.
    let start = match read_start(&mut reader) {
        Ok(start) => start,
        Err(e) => {
            log::debug!("connection dropped before its first message: {e}");
            return;
        }
    };
    let unix = stream
        .as_unix()
        .expect("unix client stream must be DaemonStream::Unix");
    let peer_pid = thurm_config::peer_pid(unix);
    let (principal, share_id, first_frame, tailnet_owner) = match start {
        StartFrame::Ingress(preamble, is_owner) => {
            let came_from_helper = peer_pid.is_some_and(|pid| daemon.tailnet.is_helper_pid(pid));
            if preamble.principal.kind == thurm_proto::PrincipalKind::Tailscale {
                let trusted_ingress = came_from_helper || allow_unverified_ingress;
                if !trusted_ingress {
                    log::warn!(
                        "rejecting tailnet ingress from unauthorized peer pid {:?}",
                        peer_pid
                    );
                    return;
                }
            }
            // Only an authenticated `thurm-tailnet` helper process can vouch for `is_owner`.
            // Unverified test harnesses, non-helper ingress, and share sessions fail closed to `false`.
            let owner = came_from_helper && is_owner && preamble.share_id.is_none();
            (Some(preamble.principal), preamble.share_id, None, owner)
        }
        StartFrame::Frame(frame) => (None, None, Some(frame), false),
    };
    let principal = principal.unwrap_or_else(|| {
        let uid = thurm_config::peer_uid(unix);
        thurm_proto::Principal {
            display: uid.map_or_else(|| "local".into(), |u| format!("uid {u}")),
            uid,
            ..Default::default()
        }
    });
    handle_connected_client(
        daemon,
        stream,
        reader,
        principal,
        peer_pid,
        first_frame,
        share_id,
        tailnet_owner,
        0,
        handshake_deadline,
        timeouts,
    );
}

#[allow(clippy::too_many_arguments)]
fn handle_connected_client(
    daemon: Arc<Daemon>,
    mut stream: DaemonStream,
    mut reader: std::io::BufReader<DaemonStream>,
    principal: thurm_proto::Principal,
    peer_pid: Option<u32>,
    first_frame: Option<Vec<u8>>,
    expected_share_id: Option<String>,
    tailnet_owner: bool,
    iroh_generation: u64,
    handshake_deadline: Instant,
    timeouts: ClientTimeouts,
) {
    let (client, rx) = daemon.add_client();
    if let Some(share_id) = expected_share_id {
        client.share_pending.store(true, Ordering::Release);
        *client.expected_share_id.lock() = Some(share_id);
        client.tailnet_owner.store(false, Ordering::Release);
    } else {
        client.tailnet_owner.store(tailnet_owner, Ordering::Release);
    }
    match principal.kind {
        thurm_proto::PrincipalKind::Tailscale => log::info!(
            "client {} is {} over the tailnet ({})",
            client.id,
            principal.display,
            principal.via.as_deref().unwrap_or("?")
        ),
        thurm_proto::PrincipalKind::WireGuard => log::info!(
            "client {} is {} over WireGuard ({})",
            client.id,
            principal.display,
            principal.remote_addr.as_deref().unwrap_or("?")
        ),
        thurm_proto::PrincipalKind::Iroh => log::info!(
            "client {} is {} over Iroh ({})",
            client.id,
            principal.display,
            principal.node.as_deref().unwrap_or("?")
        ),
        thurm_proto::PrincipalKind::Peer => {}
    }
    *client.peer_pid.lock() = peer_pid;
    client.iroh_generation.store(iroh_generation, Ordering::Release);
    *client.principal.lock() = Some(principal);
    match &stream {
        DaemonStream::Unix(s) => {
            *client.socket.lock() = s.try_clone().ok();
        }
        DaemonStream::Wg(s) => {
            *client.remote_stream.lock() = s
                .try_clone()
                .ok()
                .map(crate::daemon::RemoteStreamHandle::WireGuard);
        }
        DaemonStream::Iroh(s) => {
            *client.remote_stream.lock() = s
                .try_clone()
                .ok()
                .map(crate::daemon::RemoteStreamHandle::Iroh);
        }
    }
    let write_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("clone stream: {e}");
            daemon.remove_client(client.id);
            return;
        }
    };
    let _ = write_stream.set_write_timeout(Some(timeouts.write_stall));
    let shutdown_stream = write_stream.try_clone().ok();
    // Weak: the client owns `rx`'s sender, and the writer only stops once every sender is gone.
    let counter = Arc::downgrade(&client);
    let last_written = client.last_written.clone();
    let deflate = client.deflate.clone();
    let deflate_v2 = client.deflate_v2.clone();
    let Ok(writer) = std::thread::Builder::new()
        .name(format!("client-{}-writer", client.id))
        .spawn(move || {
            crate::daemon::interactive_qos();
            let socket = Progress {
                inner: write_stream,
                at: last_written,
            };
            let mut w = BufWriter::with_capacity(256 * 1024, socket);
            let mut write_failed = false;
            let mut batch: Vec<ServerMessage> = Vec::with_capacity(64);
            while rx.pop_batch(&mut batch, 64) {
                let mut sent = 0usize;
                for msg in batch.drain(..) {
                    if write_msg(&mut w, &msg, &deflate, &deflate_v2).is_err() {
                        write_failed = true;
                        break;
                    }
                    if let Some(counter) = counter.upgrade() {
                        counter.mark_written(&msg);
                    }
                    sent += 1;
                }
                if write_failed {
                    break;
                }
                if std::io::Write::flush(&mut w).is_err() {
                    write_failed = true;
                    break;
                }
                if let Some(counter) = counter.upgrade() {
                    let pending = &counter.unflushed;
                    let flushed = |n: usize| Some(n.saturating_sub(sent));
                    let _ = pending.try_update(Ordering::AcqRel, Ordering::Acquire, flushed);
                }
            }
            // Nothing still queued will reach the socket, so a shutdown must not wait for it,
            // and none of it counts as queued. Dropped first: later sends then fail, and give
            // back what they counted.
            drop(rx);
            if let Some(counter) = counter.upgrade() {
                counter.writer_ended();
            }
            if write_failed && let Some(s) = shutdown_stream {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        })
    else {
        log::warn!("client {}: failed to spawn writer thread", client.id);
        daemon.remove_client(client.id);
        return;
    };

    let mut first_frame = first_frame;
    let mut frames = Frames::default();
    let mut handshake_done = false;
    let mut silence_limited = false;
    let mut ping_seen = false;
    // A connection whose first request is Hello and whose second is a valid StreamOpen
    // becomes that stream.
    let mut requests = 0u32;
    let mut hello_first = false;
    let mut opened = None;
    loop {
        if first_frame.is_none() && (!handshake_done || client.share_pending.load(Ordering::Acquire)) {
            let Some(remaining) = handshake_deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                log::debug!("client {} handshake timed out", client.id);
                break;
            };
            let _ = reader.get_ref().set_read_timeout(Some(remaining));
        }
        // A phone that stopped talking (suspended, out of range) is gone: it pings while open.
        // Desktop clients that send `Request::Ping` enable the same idle eviction after Hello.
        if !silence_limited {
            if client.mobile.load(Ordering::Relaxed) {
                silence_limited = true;
                let _ = reader.get_ref().set_read_timeout(Some(mobile_silence()));
            } else if handshake_done && !client.share_pending.load(Ordering::Acquire) && ping_seen {
                silence_limited = true;
                let _ = reader
                    .get_ref()
                    .set_read_timeout(Some(timeouts.desktop_silence));
            }
        }
        // A silence-limited read may time out mid-frame and go on, so it keeps its place.
        let frame = match first_frame.take() {
            Some(frame) => Ok(Some(frame)),
            None if silence_limited => frames.read(&mut reader),
            None => codec::read_frame(&mut reader),
        };
        match frame {
            Ok(Some(frame)) => match codec::decode::<Envelope>(&frame) {
                Ok(env) => {
                    requests += 1;
                    let is_hello = matches!(env.request, Request::Hello { .. });
                    let is_auth_share = matches!(env.request, Request::AuthenticateShare { .. });
                    if matches!(env.request, Request::Ping) {
                        ping_seen = true;
                    }
                    if requests == 1 {
                        hello_first = is_hello;
                    }
                    if let Request::StreamOpen { ticket } = &env.request
                        && requests == 2
                        && hello_first
                        && !client.is_share_or_pending()
                    {
                        let principal = client.principal.lock().clone().unwrap_or_default();
                        match daemon.streams.claim(ticket, &principal) {
                            Ok(claimed) => {
                                opened = Some((env.id, claimed));
                                break;
                            }
                            Err(e) => {
                                log::info!("client {}: stream refused: {e}", client.id);
                                client.send(ServerMessage::Response {
                                    id: env.id,
                                    result: Err(e),
                                });
                                continue;
                            }
                        }
                    }
                    let was_auth = client.is_share_authenticated();
                    daemon.handle(&client, env.id, env.request);
                    if is_auth_share
                        && (!was_auth && !client.is_share_authenticated()
                            || client.revoked.load(Ordering::Acquire))
                    {
                        break;
                    }
                    if !handshake_done && is_hello {
                        handshake_done = true;
                        if !silence_limited && !client.share_pending.load(Ordering::Acquire) {
                            let _ = reader.get_ref().set_read_timeout(None);
                        }
                    }
                    if is_auth_share
                        && handshake_done
                        && !silence_limited
                        && !client.share_pending.load(Ordering::Acquire)
                    {
                        let _ = reader.get_ref().set_read_timeout(None);
                    }
                }
                // A request this daemon doesn't know (a newer client): answer it with an
                // error, and keep the connection (the next frame is intact).
                Err(e) => match codec::envelope_id(&frame) {
                    Some(id) => {
                        log::debug!("client {}: undecodable request {id}: {e}", client.id);
                        if id != 0 {
                            client.send(ServerMessage::Response {
                                id,
                                result: Err(format!(
                                    "this daemon ({}) does not know the request",
                                    thurm_proto::BUILD
                                )),
                            });
                        }
                    }
                    None => {
                        log::debug!("client {} sent garbage: {e}", client.id);
                        break;
                    }
                },
            },
            Ok(None) => break,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if !silence_limited {
                    log::debug!("client {} timed out before Hello", client.id);
                    break;
                }
                let limit = if client.mobile.load(Ordering::Relaxed) {
                    mobile_silence()
                } else {
                    timeouts.desktop_silence
                };
                if written_within(*client.last_written.lock(), Instant::now(), limit) {
                    continue;
                }
                log::info!("client {} went quiet; dropping it", client.id);
                break;
            }
            Err(e) => {
                log::debug!("client {} read error: {e}", client.id);
                break;
            }
        }
    }
    let id = client.id;
    daemon.remove_client(id);
    drop(client);
    // The writer sends what was queued (the Hello's answer) and ends: the stream's frames go
    // after it, on the socket itself.
    let _ = writer.join();
    let Some((request, (reservation, open))) = opened else {
        return;
    };
    log::info!("client {id} is a stream to {:?}", reservation.kind);
    let _ = stream.set_write_timeout(None);
    let ok = ServerMessage::Response {
        id: request,
        result: Ok(Response::Ok),
    };
    if codec::write_message(&mut stream, &ok).is_err() {
        daemon
            .transfers
            .fail_claimed(&reservation.kind, "the connection was lost");
        return;
    }
    match reservation.kind {
        kind @ (crate::streams::Kind::Tcp { .. } | crate::streams::Kind::TcpAt { .. }) => {
            crate::streams::serve(kind, reader, stream, open)
        }
        kind => crate::transfer::serve(&daemon, kind, reader, stream, open),
    }
}

fn write_msg<W: std::io::Write>(
    w: &mut W,
    msg: &ServerMessage,
    deflate: &AtomicBool,
    deflate_v2: &AtomicBool,
) -> std::io::Result<()> {
    let mode = crate::daemon::deflate_mode_from(deflate, deflate_v2);
    let buf = codec::encode_frame_mode(msg, mode)?;
    w.write_all(&buf)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::{self, ErrorKind};

    use super::*;

    /// What a scripted connection does next.
    enum Step {
        Bytes(Vec<u8>),
        Timeout,
    }

    /// A connection that yields its steps in order, then ends.
    struct Script(VecDeque<Step>);

    impl Read for Script {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.pop_front() {
                None => Ok(0),
                Some(Step::Timeout) => Err(ErrorKind::TimedOut.into()),
                Some(Step::Bytes(mut bytes)) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    if n < bytes.len() {
                        self.0.push_front(Step::Bytes(bytes.split_off(n)));
                    }
                    Ok(n)
                }
            }
        }
    }

    fn wire(body: &[u8]) -> Vec<u8> {
        let mut wire = (body.len() as u32).to_le_bytes().to_vec();
        wire.extend_from_slice(body);
        wire
    }

    fn timed_out(r: &io::Result<Option<Vec<u8>>>) -> bool {
        matches!(r, Err(e) if e.kind() == ErrorKind::TimedOut)
    }

    #[test]
    fn a_frame_split_across_timeouts_resumes_where_it_stopped() {
        let (one, two) = (wire(b"hello"), wire(b"hi"));
        let mut all = one.clone();
        all.extend_from_slice(&two);
        // The first timeout splits the length, the second the body of the first frame.
        let mut r = Script(VecDeque::from([
            Step::Bytes(all[..2].to_vec()),
            Step::Timeout,
            Step::Bytes(all[2..6].to_vec()),
            Step::Timeout,
            Step::Bytes(all[6..].to_vec()),
        ]));
        let mut frames = Frames::default();
        assert!(timed_out(&frames.read(&mut r)));
        assert!(timed_out(&frames.read(&mut r)));
        assert_eq!(frames.read(&mut r).unwrap(), Some(b"hello".to_vec()));
        assert_eq!(frames.read(&mut r).unwrap(), Some(b"hi".to_vec()));
        assert_eq!(frames.read(&mut r).unwrap(), None);
    }

    #[test]
    fn a_frame_split_right_after_its_length_resumes() {
        let w = wire(b"hello");
        let mut r = Script(VecDeque::from([
            Step::Bytes(w[..4].to_vec()),
            Step::Timeout,
            Step::Bytes(w[4..].to_vec()),
        ]));
        let mut frames = Frames::default();
        assert!(timed_out(&frames.read(&mut r)));
        assert_eq!(frames.read(&mut r).unwrap(), Some(b"hello".to_vec()));
    }

    #[test]
    fn a_connection_ending_inside_a_frame_is_an_error() {
        let w = wire(b"hello");
        let mut r = Script(VecDeque::from([Step::Bytes(w[..7].to_vec())]));
        let mut frames = Frames::default();
        let e = frames.read(&mut r).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn writes_that_take_bytes_stamp_the_socket() {
        let at = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(60)));
        let mut socket = Progress {
            inner: Vec::new(),
            at: at.clone(),
        };
        socket.write_all(b"partial and whole").unwrap();
        assert!(written_within(
            *at.lock(),
            Instant::now(),
            Duration::from_secs(1)
        ));
        assert_eq!(socket.inner, b"partial and whole");
    }

    #[test]
    fn frames_read_rejects_oversized_header_at_eof_without_preallocation() {
        struct RecordingRead<R> {
            inner: R,
            max_buf_len: usize,
        }

        impl<R> RecordingRead<R> {
            fn new(inner: R) -> Self {
                Self {
                    inner,
                    max_buf_len: 0,
                }
            }
        }

        impl<R: Read> Read for RecordingRead<R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.max_buf_len = self.max_buf_len.max(buf.len());
                self.inner.read(buf)
            }
        }

        let len_200_mib = (200u32 * 1024 * 1024).to_le_bytes().to_vec();
        let mut with_tail = len_200_mib.clone();
        with_tail.extend_from_slice(b"abc");

        for payload in [&len_200_mib, &with_tail] {
            let mut r = RecordingRead::new(Script(VecDeque::from([Step::Bytes(payload.clone())])));
            let mut frames = Frames::default();
            let err = frames.read(&mut r).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
            assert!(r.max_buf_len > 0 && r.max_buf_len <= 64 * 1024);
            assert!(frames.body.capacity() <= 64 * 1024);
        }

        // Split oversized header across timeout before EOF: still never pre-allocates 200 MiB.
        let mut r = RecordingRead::new(Script(VecDeque::from([
            Step::Bytes(len_200_mib[..2].to_vec()),
            Step::Timeout,
            Step::Bytes(len_200_mib[2..].to_vec()),
        ])));
        let mut frames = Frames::default();
        assert!(timed_out(&frames.read(&mut r)));
        let err = frames.read(&mut r).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
        assert!(r.max_buf_len > 0 && r.max_buf_len <= 64 * 1024);
        assert!(frames.body.capacity() <= 64 * 1024);
    }

    #[test]
    fn client_slot_enforces_limit_and_releases_on_drop_and_panic() {
        let active = Arc::new(AtomicUsize::new(0));
        let s1 = ClientSlot::try_acquire(&active, 2).expect("slot 1");
        let s2 = ClientSlot::try_acquire(&active, 2).expect("slot 2");
        assert_eq!(active.load(Ordering::Relaxed), 2);
        assert!(ClientSlot::try_acquire(&active, 2).is_none());

        drop(s1);
        assert_eq!(active.load(Ordering::Relaxed), 1);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _s3 = ClientSlot::try_acquire(&active, 2).expect("slot 3");
            assert_eq!(active.load(Ordering::Relaxed), 2);
            panic!("boom");
        }));
        assert!(panicked.is_err());
        assert_eq!(active.load(Ordering::Relaxed), 1);

        drop(s2);
        assert_eq!(active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn stalled_handshake_drops_promptly_and_hello_clears_timeout() {
        let dir = std::env::temp_dir().join(format!("thurm-server-hs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let daemon = Daemon::new(
            thurm_config::Config::default(),
            sock.clone(),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let spawn_handler_with_trust = |timeout: Duration, allow_unverified_ingress: bool| {
            let client_end = UnixStream::connect(&sock).unwrap();
            let (server_end, _) = listener.accept().unwrap();
            let d = daemon.clone();
            let (done_tx, done_rx) = crossbeam_channel::bounded(1);
            let join = std::thread::spawn(move || {
                handle_client_with_timeout_and_trust(
                    d,
                    server_end,
                    timeout,
                    allow_unverified_ingress,
                );
                let _ = done_tx.send(());
            });
            (client_end, done_rx, join)
        };
        let spawn_handler = |timeout: Duration| {
            let client_end = UnixStream::connect(&sock).unwrap();
            let (server_end, _) = listener.accept().unwrap();
            let d = daemon.clone();
            let (done_tx, done_rx) = crossbeam_channel::bounded(1);
            let join = std::thread::spawn(move || {
                handle_client_with_timeout(d, server_end, timeout);
                let _ = done_tx.send(());
            });
            (client_end, done_rx, join)
        };

        // 1. Local connection that stalls before sending any frame times out promptly.
        let (mut local_stall, done_rx, join) = spawn_handler(Duration::from_millis(80));
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stalled local handshake should time out");
        join.join().unwrap();
        let mut buf = [0u8; 1];
        assert_eq!(local_stall.read(&mut buf).unwrap(), 0);

        // 2. Tailnet connection that sends ingress preamble from the active helper then stalls
        // before Hello times out.
        daemon
            .tailnet
            .set_test_helper_pid(std::process::id() as i32);
        let (mut tailnet_stall, done_rx, join) = spawn_handler(Duration::from_millis(100));
        thurm_proto::tailnet::write_ingress(
            &mut tailnet_stall,
            &thurm_proto::Principal {
                kind: thurm_proto::PrincipalKind::Tailscale,
                display: "peer@example".into(),
                ..Default::default()
            },
        )
        .unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stalled tailnet handshake after ingress should time out");
        join.join().unwrap();
        assert_eq!(tailnet_stall.read(&mut buf).unwrap(), 0);

        // 3. Unauthorized tailnet ingress (not from the helper pid) is dropped immediately
        // whenever unverified ingress is not explicitly trusted (independent of ambient env).
        daemon.tailnet.set_test_helper_pid(i32::MAX);
        {
            let (mut spoof, done_rx, join) =
                spawn_handler_with_trust(Duration::from_secs(5), false);
            thurm_proto::tailnet::write_ingress(
                &mut spoof,
                &thurm_proto::Principal {
                    kind: thurm_proto::PrincipalKind::Tailscale,
                    display: "spoofer@example".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            done_rx
                .recv_timeout(Duration::from_millis(500))
                .expect("unauthorized tailnet ingress should be rejected promptly");
            join.join().unwrap();
            assert_eq!(spoof.read(&mut buf).unwrap(), 0);
        }

        // 4. Local harness ingress is accepted when unverified ingress is explicitly trusted.
        {
            let (mut harness_stream, done_rx, join) =
                spawn_handler_with_trust(Duration::from_millis(200), true);
            thurm_proto::tailnet::write_ingress(
                &mut harness_stream,
                &thurm_proto::Principal {
                    kind: thurm_proto::PrincipalKind::Tailscale,
                    display: "harness@example".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            let client = thurm_client::Client::from_stream(
                harness_stream,
                "harness",
                false,
                &[],
                |_| {},
                || {},
            )
            .expect("trusted unverified ingress should complete hello");
            assert!(matches!(
                client.request(Request::ListPanes),
                Ok(Response::Panes(_))
            ));
            drop(client);
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("handler should exit after trusted client drops");
            join.join().unwrap();
        }

        // 5. Valid non-mobile Hello clears the timeout so idle clients remain open past it.
        let (client_stream, done_rx, join) = spawn_handler(Duration::from_millis(80));
        let client =
            thurm_client::Client::from_stream(client_stream, "test", false, &[], |_| {}, || {})
                .expect("hello handshake");
        std::thread::sleep(Duration::from_millis(220));
        assert!(
            client.is_alive(),
            "client closed after Hello cleared timeout"
        );
        assert!(matches!(
            client.request(Request::ListPanes),
            Ok(Response::Panes(_))
        ));
        drop(client);
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("handler should exit after client drops");
        join.join().unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tailnet_ingress_propagates_owner_only_for_authenticated_helper() {
        let dir = std::env::temp_dir().join(format!("thurm-server-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let daemon = Daemon::new(
            thurm_config::Config::default(),
            sock.clone(),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let write_ingress_with_raw_owner =
            |stream: &mut UnixStream, display: &str, is_owner: Option<bool>| {
                use std::io::Write;
                let mut payload = format!(
                    "{{\"kind\":\"tailscale\",\"display\":\"{display}\",\"via\":\"node\""
                );
                if let Some(owner) = is_owner {
                    payload.push_str(&format!(",\"is_owner\":{owner}"));
                }
                payload.push('}');
                let bytes = payload.as_bytes();
                stream
                    .write_all(&thurm_proto::tailnet::INGRESS_MAGIC.to_le_bytes())
                    .unwrap();
                stream
                    .write_all(&(bytes.len() as u32).to_le_bytes())
                    .unwrap();
                stream.write_all(bytes).unwrap();
                stream.flush().unwrap();
            };

        let run_case = |allow_unverified: bool, helper_pid: Option<u32>, is_owner: Option<bool>| {
            daemon
                .tailnet
                .set_test_helper_pid(helper_pid.map_or(-1, |p| p as i32));
            let mut client_end = UnixStream::connect(&sock).unwrap();
            let (server_end, _) = listener.accept().unwrap();
            let d = daemon.clone();
            let (done_tx, done_rx) = crossbeam_channel::bounded(1);
            let join = std::thread::spawn(move || {
                handle_client_with_timeout_and_trust(
                    d,
                    server_end,
                    Duration::from_secs(2),
                    allow_unverified,
                );
                let _ = done_tx.send(());
            });
            write_ingress_with_raw_owner(&mut client_end, "peer@example", is_owner);
            let client =
                thurm_client::Client::from_stream(client_end, "ios", true, &[], |_| {}, || {})
                    .expect("hello handshake");
            let res = client.request(Request::HostBookGet);
            drop(client);
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            join.join().unwrap();
            daemon.tailnet.set_test_helper_pid(-1);
            res
        };

        // 1. Authenticated helper ingress with `is_owner: true` -> HostBookGet authorized.
        assert!(matches!(
            run_case(false, Some(std::process::id()), Some(true)),
            Ok(Response::HostBook(_))
        ));

        // 2. Authenticated helper ingress with `is_owner: false` -> denied.
        assert!(run_case(false, Some(std::process::id()), Some(false)).is_err());

        // 3. Authenticated helper ingress with omitted `is_owner` -> denied (fail-closed).
        assert!(run_case(false, Some(std::process::id()), None).is_err());

        // 4. Unverified harness ingress (`allow_unverified = true`, no helper PID) asserting
        // `is_owner: true` -> STILL denied (`came_from_helper` is false).
        assert!(run_case(true, None, Some(true)).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_stall_evicts_client_and_unblocks_reader() {
        let dir = std::env::temp_dir().join(format!("thurm-server-wstall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let daemon = Daemon::new(
            thurm_config::Config::default(),
            sock.clone(),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let spawn_handler = |timeouts: ClientTimeouts| {
            let client_end = UnixStream::connect(&sock).unwrap();
            let (server_end, _) = listener.accept().unwrap();
            let d = daemon.clone();
            let (done_tx, done_rx) = crossbeam_channel::bounded(1);
            let server_clone = server_end.try_clone().unwrap();
            let join = std::thread::spawn(move || {
                handle_client_with_timeouts(d, server_end, timeouts);
                let _ = done_tx.send(());
            });
            (client_end, server_clone, done_rx, join)
        };

        // 1. Stalled writer: client completes Hello and stops reading; daemon sends output until
        // SO_SNDTIMEO triggers, shuts down socket, unblocks reader, and removes client.
        let (mut raw_client, _server_ref, done_rx, join) = spawn_handler(ClientTimeouts {
            handshake: Duration::from_secs(5),
            write_stall: Duration::from_millis(150),
            desktop_silence: Duration::from_secs(60),
        });
        codec::write_message(
            &mut raw_client,
            &Envelope {
                id: 1,
                request: Request::Hello {
                    client: "stall-test".into(),
                    version: thurm_proto::PROTOCOL_VERSION,
                    ui: false,
                    capabilities: Vec::new(),
                },
            },
        )
        .unwrap();
        let _hello: ServerMessage = codec::read_message(&mut raw_client).unwrap().unwrap();
        // Wait until client is registered in daemon.
        let wait_reg = Instant::now() + Duration::from_secs(2);
        while daemon.clients.lock().is_empty() {
            assert!(Instant::now() < wait_reg);
            std::thread::sleep(Duration::from_millis(5));
        }
        let target_client = daemon.clients.lock().values().next().unwrap().clone();
        // Flood output frames larger than Unix socket buffer so writer blocks and hits SO_SNDTIMEO.
        let payload = vec![b'A'; 512 * 1024];
        for _ in 0..32 {
            target_client.send(ServerMessage::Event(thurm_proto::Event::Output {
                pane: 1,
                data: payload.clone(),
            }));
        }
        drop(target_client);
        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("stalled write should evict client and unblock reader");
        join.join().unwrap();
        assert!(daemon.clients.lock().is_empty());
        drop(raw_client);

        // 2. Progressing slow writer survives beyond write_stall timeout.
        let (mut slow_client, _server_ref2, done_rx2, join2) = spawn_handler(ClientTimeouts {
            handshake: Duration::from_secs(5),
            write_stall: Duration::from_millis(180),
            desktop_silence: Duration::from_secs(60),
        });
        codec::write_message(
            &mut slow_client,
            &Envelope {
                id: 1,
                request: Request::Hello {
                    client: "slow-test".into(),
                    version: thurm_proto::PROTOCOL_VERSION,
                    ui: false,
                    capabilities: Vec::new(),
                },
            },
        )
        .unwrap();
        let _hello: ServerMessage = codec::read_message(&mut slow_client).unwrap().unwrap();
        let wait_reg = Instant::now() + Duration::from_secs(2);
        while daemon.clients.lock().is_empty() {
            assert!(Instant::now() < wait_reg);
            std::thread::sleep(Duration::from_millis(5));
        }
        let slow_target = daemon.clients.lock().values().next().unwrap().clone();
        let total_events = 8usize;
        for _ in 0..total_events {
            slow_target.send(ServerMessage::Event(thurm_proto::Event::Output {
                pane: 1,
                data: vec![b'B'; 256 * 1024],
            }));
        }
        drop(slow_target);
        // Drain in small reads spaced by 30ms (> write_stall total) so kernel buffer keeps moving.
        let mut received_frames = 0usize;
        while received_frames < total_events {
            std::thread::sleep(Duration::from_millis(35));
            let msg: ServerMessage = codec::read_message(&mut slow_client)
                .expect("slow reader should not be evicted")
                .expect("unexpected EOF during slow read");
            if matches!(msg, ServerMessage::Event(thurm_proto::Event::Output { .. })) {
                received_frames += 1;
            }
        }
        assert!(done_rx2.try_recv().is_err());
        drop(slow_client);
        done_rx2.recv_timeout(Duration::from_secs(2)).unwrap();
        join2.join().unwrap();

        // 3. StreamOpen clears SO_SNDTIMEO before handing off to streams/transfer.
        let (mut stream_client, stream_server_ref, done_rx3, join3) =
            spawn_handler(ClientTimeouts {
                handshake: Duration::from_secs(5),
                write_stall: Duration::from_millis(200),
                desktop_silence: Duration::from_secs(60),
            });
        codec::write_message(
            &mut stream_client,
            &Envelope {
                id: 1,
                request: Request::Hello {
                    client: "stream-open-test".into(),
                    version: thurm_proto::PROTOCOL_VERSION,
                    ui: false,
                    capabilities: Vec::new(),
                },
            },
        )
        .unwrap();
        let _hello: ServerMessage = codec::read_message(&mut stream_client).unwrap().unwrap();
        // Verify write_timeout IS set while writer is active.
        assert_eq!(
            stream_server_ref.write_timeout().unwrap(),
            Some(Duration::from_millis(200))
        );
        // Reserve a stream ticket pointing to a dummy local TCP listener so StreamOpen succeeds.
        let tcp_ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_port = tcp_ln.local_addr().unwrap().port();
        let (ticket, _) = daemon
            .streams
            .reserve(
                crate::streams::Kind::Tcp { port: tcp_port },
                0,
                thurm_proto::Principal {
                    display: "local".into(),
                    uid: thurm_config::peer_uid(&stream_server_ref),
                    ..Default::default()
                },
            )
            .unwrap();
        codec::write_message(
            &mut stream_client,
            &Envelope {
                id: 2,
                request: Request::StreamOpen { ticket },
            },
        )
        .unwrap();
        let resp: ServerMessage = codec::read_message(&mut stream_client).unwrap().unwrap();
        assert!(matches!(
            resp,
            ServerMessage::Response {
                id: 2,
                result: Ok(Response::Ok)
            }
        ));
        assert_eq!(
            stream_server_ref.write_timeout().unwrap(),
            None,
            "StreamOpen must clear SO_SNDTIMEO"
        );
        drop(stream_client);
        drop(tcp_ln);
        done_rx3.recv_timeout(Duration::from_secs(2)).unwrap();
        join3.join().unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_ping_seen_enables_idle_eviction() {
        let dir = std::env::temp_dir().join(format!("thurm-server-dping-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let daemon = Daemon::new(
            thurm_config::Config::default(),
            sock.clone(),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let client_stream = UnixStream::connect(&sock).unwrap();
        let (server_end, _) = listener.accept().unwrap();
        let d = daemon.clone();
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let join = std::thread::spawn(move || {
            handle_client_with_timeouts(
                d,
                server_end,
                ClientTimeouts {
                    handshake: Duration::from_secs(5),
                    write_stall: Duration::from_secs(30),
                    desktop_silence: Duration::from_millis(200),
                },
            );
            let _ = done_tx.send(());
        });

        let (disconnect_tx, disconnect_rx) = crossbeam_channel::bounded(1);
        let client = thurm_client::Client::from_stream(
            client_stream,
            "desktop",
            false,
            &[],
            |_| {},
            move || {
                let _ = disconnect_tx.send(());
            },
        )
        .expect("hello");
        // Without any Ping, desktop client stays alive past desktop_silence (200 ms).
        std::thread::sleep(Duration::from_millis(320));
        assert!(client.is_alive());
        assert!(matches!(
            client.request(Request::ListPanes),
            Ok(Response::Panes(_))
        ));

        // Sending Ping latches ping_seen = true -> idle eviction activates.
        assert!(matches!(client.request(Request::Ping), Ok(Response::Ok)));
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("desktop client with ping_seen should be evicted when silent");
        join.join().unwrap();
        disconnect_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("client reader thread should observe disconnect");
        assert!(!client.is_alive());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claimed_upload_stream_drop_before_ok_fails_batch_promptly() {
        let dir =
            std::env::temp_dir().join(format!("thurm-server-claimdrop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let daemon = Daemon::new(
            thurm_config::Config::default(),
            sock.clone(),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let drops_dir = dir.join("state/drops/1");

        // Repeat > MAX_WAITING_BATCHES_PER_CLIENT (8) times to prove abandoned post-claim
        // batches are cleaned up immediately rather than lingering for ticket_ttl (60s).
        for i in 0..10usize {
            let mut stream_client = UnixStream::connect(&sock).unwrap();
            let (server_end, _) = listener.accept().unwrap();
            let server_ref = server_end.try_clone().unwrap();
            let d = daemon.clone();
            let (done_tx, done_rx) = crossbeam_channel::bounded(1);
            let join = std::thread::spawn(move || {
                handle_client_with_timeouts(
                    d,
                    server_end,
                    ClientTimeouts {
                        handshake: Duration::from_secs(5),
                        write_stall: Duration::from_secs(30),
                        desktop_silence: Duration::from_secs(60),
                    },
                );
                let _ = done_tx.send(());
            });

            codec::write_message(
                &mut stream_client,
                &Envelope {
                    id: 1,
                    request: Request::Hello {
                        client: "stream".into(),
                        version: thurm_proto::PROTOCOL_VERSION,
                        ui: false,
                        capabilities: vec![thurm_proto::CAP_STREAMS.into()],
                    },
                },
            )
            .unwrap();
            let _hello: ServerMessage = codec::read_message(&mut stream_client).unwrap().unwrap();

            let principal = thurm_proto::Principal {
                display: "local".into(),
                uid: thurm_config::peer_uid(&server_ref),
                ..Default::default()
            };
            let (ticket, _) = daemon
                .transfers
                .upload_begin(
                    &daemon,
                    42,
                    principal.clone(),
                    1,
                    &format!("drop-{i}.bin"),
                    128,
                    None,
                )
                .expect("upload_begin");
            assert_eq!(
                std::fs::read_dir(&drops_dir).unwrap().count(),
                1,
                "round {i}: upload_begin should create batch directory"
            );

            // Shut down our read half before sending StreamOpen so `write_message(&mut &stream, &ok)`
            // at the StreamOpen -> Response::Ok handoff fails with BrokenPipe after `streams.claim`.
            stream_client
                .shutdown(std::net::Shutdown::Read)
                .expect("shutdown read half");
            codec::write_message(
                &mut stream_client,
                &Envelope {
                    id: 2,
                    request: Request::StreamOpen {
                        ticket: ticket.clone(),
                    },
                },
            )
            .unwrap();
            drop(stream_client);

            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("handler should exit promptly on dropped stream");
            join.join().unwrap();

            assert!(
                daemon.streams.claim(&ticket, &principal).is_err(),
                "round {i}: ticket should have been claimed before Response::Ok failed"
            );
            assert_eq!(
                std::fs::read_dir(&drops_dir).unwrap().count(),
                0,
                "round {i}: failed post-claim batch must be cleaned up immediately"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
