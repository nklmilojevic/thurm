//! The UDP side of a mosh session, on a tokio runtime. The socket can be replaced at any time
//! (a new local port, the same key and sequence numbers): the server follows the newest address
//! it hears from, which is how a session survives changing networks and the app's suspension.

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use thurm_wg::{WgTunnel, WgUdpSocket};

use crate::crypto::{Crypto, NO_TIMESTAMP, Packet, TO_CLIENT};
use crate::fragment::{self, Assembly};
use crate::ssp::{Apply, Engine};
use crate::wire::{self, HostEvent, UserEvent};

/// How long a closed session goes on asking the host to end (resending on the retransmission
/// timer) before it gives up; a host that is unreachable then is left to its idle timeout.
pub const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// After this long without hearing from the server, move to a new socket.
const RESOCKET_AFTER: Duration = Duration::from_secs(6);
/// After this long, stop calling it reconnecting (it may come back; [`MoshSession::wake`]
/// tries again at once).
const STALLED_AFTER: Duration = Duration::from_secs(60);
/// How often a stalled session still tries a new socket.
const STALLED_RESOCKET: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Not heard from the server yet.
    Connecting,
    Connected,
    /// Not heard from the server for a while; trying new sockets.
    Reconnecting,
    /// Not heard from the server for a long while.
    Stalled,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MoshEvent {
    /// The host's screen moved from state `old_num` to `new_num`: apply `bytes` to the screen
    /// of `old_num`, the one shown or a snapshot (see [`Apply`]). Snapshots of states older than
    /// `oldest` are no longer needed.
    Screen {
        old_num: u64,
        new_num: u64,
        oldest: u64,
        bytes: Vec<u8>,
    },
    /// Keep a snapshot of the screen shown now, host state `num`: a later diff may start there.
    Snapshot {
        num: u64,
    },
    Status(Status),
    /// The host ended the session (the shell exited); nothing follows.
    Ended,
}

enum Cmd {
    Event(UserEvent),
    Wake(Option<IpAddr>),
    WakeWg(Arc<WgTunnel>),
    Close,
}

enum SocketBackend {
    Udp(UdpSocket),
    Wg {
        tunnel: Arc<WgTunnel>,
        socket: WgUdpSocket,
    },
}

impl SocketBackend {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Udp(socket) => socket.recv(buf).await,
            Self::Wg { socket, .. } => socket.recv(buf).await,
        }
    }

    async fn send(&self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Udp(socket) => socket.send(buf).await,
            Self::Wg { socket, .. } => socket.send(buf).await,
        }
    }

    fn resocket(&mut self, addr: SocketAddr) -> io::Result<()> {
        match self {
            Self::Udp(socket) => {
                *socket = socket_for(addr)?;
                Ok(())
            }
            Self::Wg { tunnel, socket } => {
                *socket = tunnel.connect_udp(addr).map_err(io::Error::from)?;
                Ok(())
            }
        }
    }

    fn switch_wg(&mut self, new_tunnel: Arc<WgTunnel>, addr: SocketAddr) -> io::Result<()> {
        match self {
            Self::Wg { tunnel, socket } => {
                let next = new_tunnel.connect_udp(addr).map_err(io::Error::from)?;
                *tunnel = new_tunnel;
                *socket = next;
                Ok(())
            }
            Self::Udp(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot switch an OS UDP mosh session to a WireGuard tunnel",
            )),
        }
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        match self {
            Self::Udp(_) => None,
            Self::Wg { socket, .. } => socket.peer_addr(),
        }
    }
}

/// A running session. Dropping it ends the session's task (the server lives on until its own
/// timeout, as mosh-server does when a client goes away).
pub struct MoshSession {
    tx: mpsc::UnboundedSender<Cmd>,
    /// Last peer IP successfully bound by the driver's UDP socket.
    peer: Arc<Mutex<IpAddr>>,
}

fn socket_for(addr: SocketAddr) -> io::Result<UdpSocket> {
    let local: SocketAddr = if addr.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    let s = StdUdpSocket::bind(local)?;
    s.connect(addr)?;
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s)
}

impl MoshSession {
    /// Starts talking to `mosh-server` at `addr` with session `key`, telling it the terminal is
    /// `size` (columns, rows). `on_event` runs on the runtime.
    pub fn start(
        rt: &tokio::runtime::Handle,
        addr: SocketAddr,
        key: [u8; 16],
        size: (u16, u16),
        on_event: impl FnMut(MoshEvent) + Send + 'static,
    ) -> io::Result<MoshSession> {
        let socket = {
            let _guard = rt.enter();
            socket_for(addr)?
        };
        Ok(Self::spawn_driver(
            rt,
            addr,
            SocketBackend::Udp(socket),
            key,
            size,
            on_event,
        ))
    }

    /// Starts talking to `mosh-server` at `addr` strictly over `tunnel`'s userspace WireGuard
    /// UDP stack (`WgTunnel::connect_udp`), never opening an OS UDP socket or performing DNS.
    pub fn start_wg(
        rt: &tokio::runtime::Handle,
        tunnel: Arc<WgTunnel>,
        addr: SocketAddr,
        key: [u8; 16],
        size: (u16, u16),
        on_event: impl FnMut(MoshEvent) + Send + 'static,
    ) -> io::Result<MoshSession> {
        let socket = tunnel.connect_udp(addr).map_err(io::Error::from)?;
        let normalized_addr = socket.peer_addr().unwrap_or(addr);
        Ok(Self::spawn_driver(
            rt,
            normalized_addr,
            SocketBackend::Wg { tunnel, socket },
            key,
            size,
            on_event,
        ))
    }

    fn spawn_driver(
        rt: &tokio::runtime::Handle,
        addr: SocketAddr,
        socket: SocketBackend,
        key: [u8; 16],
        size: (u16, u16),
        on_event: impl FnMut(MoshEvent) + Send + 'static,
    ) -> MoshSession {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut engine = Engine::new(Instant::now());
        engine.push(UserEvent::Resize {
            width: size.0,
            height: size.1,
        });
        let peer = Arc::new(Mutex::new(addr.ip()));
        let driver = Driver {
            addr,
            peer: peer.clone(),
            socket,
            crypto: Crypto::new(&key),
            engine,
            assembly: Assembly::default(),
            replay: ReplayWindow::default(),
            seq: 0,
            instruction_id: 0,
            started: Instant::now(),
            server_timestamp: None,
            last_resocket: Instant::now(),
            status: Status::Connecting,
            on_event: Box::new(on_event),
        };
        rt.spawn(driver.run(rx));
        MoshSession { tx, peer }
    }

    /// The peer IP currently installed on the driver's UDP socket (updated only after `socket_for`
    /// succeeds for a new address).
    pub fn peer_ip(&self) -> IpAddr {
        *self.peer.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn send_keys(&self, keys: &[u8]) {
        let _ = self.tx.send(Cmd::Event(UserEvent::Keys(keys.to_vec())));
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.tx.send(Cmd::Event(UserEvent::Resize {
            width: cols,
            height: rows,
        }));
    }

    /// The network may have changed (or the app woke up): move to a new socket and say hello.
    pub fn wake(&self) {
        let _ = self.tx.send(Cmd::Wake(None));
    }

    /// Like [`wake`], also updating the peer IP address (e.g. Wi-Fi IPv4 <-> cellular NAT64 IPv6)
    /// if a fresh socket can be opened to it.
    pub fn wake_at(&self, ip: IpAddr) {
        let _ = self.tx.send(Cmd::Wake(Some(ip)));
    }

    /// Moves a WireGuard-backed mosh session onto a replacement [`WgTunnel`] while keeping all
    /// SSP, cryptographic, sequence, and anti-replay state intact.
    pub fn wake_wg(&self, tunnel: Arc<WgTunnel>) {
        let _ = self.tx.send(Cmd::WakeWg(tunnel));
    }

    pub fn close(&self) {
        let _ = self.tx.send(Cmd::Close);
    }
}

impl Drop for MoshSession {
    fn drop(&mut self) {
        self.close();
    }
}

/// 64-bit sliding anti-replay window over authenticated server packet sequence numbers.
#[derive(Default)]
struct ReplayWindow {
    max_seq: Option<u64>,
    window: u64,
}

impl ReplayWindow {
    fn accept(&mut self, seq: u64) -> bool {
        let Some(max) = self.max_seq else {
            self.max_seq = Some(seq);
            self.window = 1;
            return true;
        };
        if seq > max {
            let shift = seq - max;
            self.window = if shift >= 64 {
                1
            } else {
                (self.window << shift) | 1
            };
            self.max_seq = Some(seq);
            return true;
        }
        let diff = max - seq;
        if diff >= 64 {
            return false;
        }
        let bit = 1u64 << diff;
        if self.window & bit != 0 {
            return false;
        }
        self.window |= bit;
        true
    }
}

struct Driver {
    addr: SocketAddr,
    peer: Arc<Mutex<IpAddr>>,
    socket: SocketBackend,
    crypto: Crypto,
    engine: Engine,
    assembly: Assembly,
    replay: ReplayWindow,
    seq: u64,
    instruction_id: u64,
    started: Instant,
    /// The server's last timestamp and when it came, to send back (its round-trip estimate).
    server_timestamp: Option<(u16, Instant)>,
    last_resocket: Instant,
    status: Status,
    on_event: Box<dyn FnMut(MoshEvent) + Send>,
}

impl Driver {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        (self.on_event)(MoshEvent::Status(Status::Connecting));
        let mut buf = vec![0u8; 65536];
        // Set once closing: the shutdown exchange with the host ends by then at the latest.
        let mut closing: Option<Instant> = None;
        loop {
            let deadline = self.engine.next_deadline(Instant::now());
            let check = Instant::now() + Duration::from_secs(1);
            let check = closing.map_or(check, |c| check.min(c));
            tokio::select! {
                r = self.socket.recv(&mut buf) => match r {
                    Ok(n) => self.datagram(&buf[..n]),
                    // An ICMP error from an earlier send, or a socket the system took back
                    // while the app slept.
                    Err(e) => {
                        log::debug!("mosh: receive: {e}");
                        self.resocket();
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
                cmd = rx.recv(), if closing.is_none() => match cmd {
                    None | Some(Cmd::Close) => {
                        if self.engine.shut_down() {
                            return;
                        }
                        // End the host's side too, over this authenticated session: mosh-server
                        // exits once it acknowledges, and its shell with it. Nothing else can
                        // end it once the ssh session that started it is gone.
                        self.engine.start_shutdown();
                        closing = Some(Instant::now() + CLOSE_WAIT);
                    }
                    Some(Cmd::Event(ev)) => self.engine.push(ev),
                    Some(Cmd::Wake(ip)) => {
                        if let Some(ip) = ip {
                            let next = SocketAddr::new(ip, self.addr.port());
                            if next != self.addr {
                                match self.socket.resocket(next) {
                                    Ok(()) => {
                                        let actual = self.socket.peer_addr().unwrap_or(next);
                                        self.addr = actual;
                                        *self.peer.lock().unwrap_or_else(|e| e.into_inner()) =
                                            actual.ip();
                                        self.assembly.reset_partial();
                                        self.last_resocket = Instant::now();
                                    }
                                    Err(e) => {
                                        log::debug!("mosh: new socket for {next}: {e}");
                                        self.resocket();
                                    }
                                }
                            } else {
                                self.resocket();
                            }
                        } else {
                            self.resocket();
                        }
                        self.engine.force_send();
                    }
                    Some(Cmd::WakeWg(tunnel)) => {
                        self.resocket_wg(tunnel);
                        self.engine.force_send();
                    }
                },
                _ = tokio::time::sleep_until(deadline.min(check).into()) => {}
            }
            self.flush().await;
            if let Some(until) = closing {
                if self.engine.shutdown_acked() || self.engine.shut_down() {
                    return;
                }
                if Instant::now() >= until {
                    log::debug!("mosh: the host did not acknowledge the shutdown");
                    return;
                }
            }
            if self.engine.shut_down() {
                (self.on_event)(MoshEvent::Ended);
                return;
            }
            self.watch();
        }
    }

    fn resocket(&mut self) {
        match self.socket.resocket(self.addr) {
            Ok(()) => {
                self.assembly.reset_partial();
            }
            Err(e) => log::debug!("mosh: new socket: {e}"),
        }
        self.last_resocket = Instant::now();
    }

    fn resocket_wg(&mut self, tunnel: Arc<WgTunnel>) {
        match self.socket.switch_wg(tunnel, self.addr) {
            Ok(()) => {
                self.assembly.reset_partial();
            }
            Err(e) => log::debug!("mosh: new wg tunnel socket for {}: {e}", self.addr),
        }
        self.last_resocket = Instant::now();
    }

    fn set_status(&mut self, status: Status) {
        if self.status != status {
            self.status = status;
            (self.on_event)(MoshEvent::Status(status));
        }
    }

    /// Moves to a new socket when the server has gone quiet.
    fn watch(&mut self) {
        let now = Instant::now();
        let silence = self.engine.silence(now);
        if silence < RESOCKET_AFTER {
            return;
        }
        if silence >= STALLED_AFTER {
            self.set_status(Status::Stalled);
        } else if self.engine.heard() {
            self.set_status(Status::Reconnecting);
        }
        let every = if silence >= STALLED_AFTER {
            STALLED_RESOCKET
        } else {
            RESOCKET_AFTER
        };
        if now.saturating_duration_since(self.last_resocket) >= every {
            self.resocket();
            self.engine.force_send();
        }
    }

    fn timestamp(&self, now: Instant) -> u16 {
        now.saturating_duration_since(self.started).as_millis() as u16
    }

    async fn flush(&mut self) {
        let now = Instant::now();
        while let Some(inst) = self.engine.poll(now) {
            if let Some(num) = self.engine.take_snapshot_due() {
                (self.on_event)(MoshEvent::Snapshot { num });
            }
            let compressed = wire::compress(&inst.encode());
            let id = self.instruction_id;
            self.instruction_id += 1;
            let frags = match fragment::try_split(id, &compressed) {
                Ok(frags) => frags,
                Err(e) => {
                    log::warn!("mosh: skipping oversized instruction {id}: {e}");
                    continue;
                }
            };
            for frag in frags {
                let timestamp_reply = match self.server_timestamp {
                    Some((ts, at))
                        if now.saturating_duration_since(at) < Duration::from_secs(1) =>
                    {
                        ts.wrapping_add(now.saturating_duration_since(at).as_millis() as u16)
                    }
                    _ => NO_TIMESTAMP,
                };
                let packet = Packet {
                    seq: self.seq,
                    timestamp: self.timestamp(now),
                    timestamp_reply,
                    payload: frag,
                };
                self.seq += 1;
                let datagram = self.crypto.seal(0, &packet);
                if let Err(e) = self.socket.send(&datagram).await {
                    log::debug!("mosh: send: {e}");
                    self.resocket();
                    return;
                }
            }
        }
    }

    fn datagram(&mut self, d: &[u8]) {
        let packet = match self.crypto.open(TO_CLIENT, d) {
            Ok(p) => p,
            Err(e) => {
                log::debug!("{e}");
                return;
            }
        };
        if !self.replay.accept(packet.seq) {
            return;
        }
        let now = Instant::now();
        if packet.timestamp != NO_TIMESTAMP {
            self.server_timestamp = Some((packet.timestamp, now));
        }
        let whole = match self.assembly.add(&packet.payload) {
            Ok(Some(w)) => w,
            Ok(None) => return,
            Err(e) => {
                log::debug!("{e}");
                return;
            }
        };
        let applied = wire::decompress(&whole)
            .and_then(|raw| wire::Instruction::decode(&raw))
            .and_then(|inst| self.engine.receive(now, inst));
        match applied {
            Ok(apply) => {
                self.set_status(Status::Connected);
                if let Some(apply) = apply {
                    self.screen(apply);
                }
            }
            // A broken or incompatible server: not connected for all that.
            Err(e) => log::warn!("{e}"),
        }
    }

    fn screen(&mut self, apply: Apply) {
        let mut bytes = Vec::new();
        match wire::decode_host(&apply.diff) {
            Ok(events) => {
                for ev in events {
                    if let HostEvent::Bytes(b) = ev {
                        bytes.extend(b);
                    }
                }
            }
            Err(e) => log::warn!("{e}"),
        }
        (self.on_event)(MoshEvent::Screen {
            old_num: apply.old_num,
            new_num: apply.new_num,
            oldest: apply.oldest,
            bytes,
        });
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use crate::wire::Instruction;

    #[test]
    fn replay_window_handles_duplicates_reorder_boundaries_and_jumps() {
        let mut w = ReplayWindow::default();
        // First packet sets max_seq and rejects duplicate.
        assert!(w.accept(10));
        assert!(!w.accept(10));

        // Out-of-order within 64 accepted once, duplicate rejected.
        assert!(w.accept(5));
        assert!(!w.accept(5));

        // Advance max_seq from 10 to 73 (shift = 63): seq 10 is at diff == 63 (still in window).
        assert!(w.accept(73));
        assert!(!w.accept(10)); // already seen at diff == 63
        assert!(w.accept(11)); // unseen at diff == 62
        assert!(!w.accept(11)); // duplicate
        assert!(!w.accept(9)); // diff == 64 -> outside window

        // Large jump >= 64 resets window cleanly.
        assert!(w.accept(200));
        assert!(!w.accept(73));
        assert!(!w.accept(136)); // diff == 64 -> rejected
        assert!(w.accept(137)); // diff == 63 -> accepted once
        assert!(!w.accept(137));
    }

    fn host_inst(old_num: u64, new_num: u64, ack_num: u64, diff: &[u8]) -> Instruction {
        let mut host_bytes = Vec::new();
        if !diff.is_empty() {
            // HostMessage { instruction: [{ hoststring: { hoststring: diff } }] }
            // inner field 4 (bytes): tag 0x22, len, diff
            // field 2 (hoststring msg): tag 0x12, len, inner
            // field 1 (instruction): tag 0x0a, len, msg
            assert!(diff.len() < 120);
            let inner_len = 2 + diff.len() as u8;
            let outer_len = 2 + inner_len;
            host_bytes.extend_from_slice(&[
                0x0a,
                outer_len,
                0x12,
                inner_len,
                0x22,
                diff.len() as u8,
            ]);
            host_bytes.extend_from_slice(diff);
        }
        Instruction {
            protocol_version: wire::PROTOCOL_VERSION,
            old_num,
            new_num,
            ack_num,
            throwaway_num: 0,
            diff: host_bytes,
        }
    }

    #[test]
    fn replayed_server_datagram_dropped_across_resocket_without_touching_timestamp_or_events() {
        let server = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let key = [13u8; 16];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let session = MoshSession::start(
            rt.handle(),
            server.local_addr().unwrap(),
            key,
            (80, 24),
            move |ev| {
                let _ = tx.send(ev);
            },
        )
        .unwrap();

        let crypto = Crypto::new(&key);
        let mut buf = [0u8; 4096];
        let (n, client_addr) = server.recv_from(&mut buf).unwrap();
        let hello_pkt = crypto.open(0, &buf[..n]).unwrap();
        let mut client_asm = Assembly::default();
        let hello_raw = client_asm.add(&hello_pkt.payload).unwrap().unwrap();
        let hello = Instruction::decode(&wire::decompress(&hello_raw).unwrap()).unwrap();

        let mk_dgram = |seq: u64, ts: u16, inst: &Instruction| -> Vec<u8> {
            let frag = fragment::try_split(seq, &wire::compress(&inst.encode()))
                .unwrap()
                .remove(0);
            crypto.seal(
                TO_CLIENT,
                &Packet {
                    seq,
                    timestamp: ts,
                    timestamp_reply: NO_TIMESTAMP,
                    payload: frag,
                },
            )
        };

        // Packet seq=1 with distinctive timestamp 4242 -> Screen(0 -> 1).
        let d1 = mk_dgram(1, 4242, &host_inst(0, 1, hello.new_num, b"one"));
        server.send_to(&d1, client_addr).unwrap();
        loop {
            if let MoshEvent::Screen {
                new_num: 1, bytes, ..
            } = rx.recv_timeout(Duration::from_secs(2)).unwrap()
            {
                assert_eq!(bytes, b"one");
                break;
            }
        }

        // Packet seq=2 with timestamp 5555 -> Screen(1 -> 2).
        let d2 = mk_dgram(2, 5555, &host_inst(1, 2, hello.new_num, b"two"));
        server.send_to(&d2, client_addr).unwrap();
        loop {
            if let MoshEvent::Screen {
                new_num: 2, bytes, ..
            } = rx.recv_timeout(Duration::from_secs(2)).unwrap()
            {
                assert_eq!(bytes, b"two");
                break;
            }
        }

        // Resocket via session.wake() and capture the new client source port.
        session.wake();
        let new_client_addr = loop {
            let (n, src) = server.recv_from(&mut buf).unwrap();
            let pkt = crypto.open(0, &buf[..n]).unwrap();
            if src != client_addr {
                // Before replaying, server_timestamp came from seq=2 (5555..).
                assert_ne!(pkt.timestamp_reply, NO_TIMESTAMP);
                assert!(
                    pkt.timestamp_reply.wrapping_sub(5555) < 1000,
                    "unexpected ts reply before replay: {}",
                    pkt.timestamp_reply
                );
                break src;
            }
        };

        // Replay valid seq=1 (ts=4242) and seq=2 (ts=5555) to the new socket after resocket!
        server.send_to(&d1, new_client_addr).unwrap();
        server.send_to(&d2, new_client_addr).unwrap();
        std::thread::sleep(Duration::from_millis(50));

        // Force client to flush a packet; its timestamp_reply must still derive from 5555, NOT 4242!
        session.send_keys(b"z");
        loop {
            let (n, src) = server.recv_from(&mut buf).unwrap();
            if src == new_client_addr {
                let pkt = crypto.open(0, &buf[..n]).unwrap();
                assert_ne!(pkt.timestamp_reply, NO_TIMESTAMP);
                assert!(
                    pkt.timestamp_reply.wrapping_sub(5555) < 1000,
                    "replayed packet overwrote server_timestamp: {}",
                    pkt.timestamp_reply
                );
                break;
            }
        }
        // Drain any non-Screen events and verify no Screen event was re-delivered by replays.
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, MoshEvent::Screen { .. }),
                "replayed datagram emitted screen event: {ev:?}"
            );
        }

        // A genuinely new packet seq=3 after resocket still works normally.
        let d3 = mk_dgram(3, 7777, &host_inst(2, 3, hello.new_num, b"three"));
        server.send_to(&d3, new_client_addr).unwrap();
        loop {
            if let MoshEvent::Screen {
                old_num: 2,
                new_num: 3,
                bytes,
                ..
            } = rx.recv_timeout(Duration::from_secs(2)).unwrap()
            {
                assert_eq!(bytes, b"three");
                break;
            }
        }
    }
}
