//! Byte streams through the daemon connection (see `thurm_proto::stream`): the tickets that
//! reserve them, and carrying an opened one.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use thurm_proto::Principal;
use thurm_proto::stream::{self, Loopback, MAX_DATA, StreamClose, StreamFrame};

use crate::server::DaemonStream;

/// Tickets one client may hold unused.
pub const MAX_PENDING_PER_CLIENT: usize = 64;

/// Tickets held unused, over all clients.
pub const MAX_PENDING: usize = 1024;

/// Streams open at once, over all clients.
pub const MAX_OPEN: usize = 256;

/// What a stream connects to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A TCP port on this host's loopback.
    Tcp { port: u16 },
    /// A TCP port on one of this host's loopback addresses.
    TcpAt { port: u16, at: Loopback },
    /// A file coming in: the `index`th of an upload batch (`crate::transfer`).
    Upload { batch: u64, index: u32 },
    /// A file going out (`crate::transfer`): `path`, of `size` bytes, whose metadata
    /// (`crate::transfer::stamp`) was `stamp` when reserved.
    Download {
        pane: u64,
        path: std::path::PathBuf,
        size: u64,
        stamp: u64,
    },
    /// A file coming in to a place its sender named (`crate::transfer`): `size` bytes for
    /// `path`, with the permission bits `mode`, replacing a file there only with `replace`.
    Put {
        path: std::path::PathBuf,
        size: u64,
        mode: u32,
        replace: bool,
    },
}

/// A stream reserved by a ticket.
#[derive(Debug)]
pub struct Reservation {
    pub kind: Kind,
    /// Who reserved it; only they may open it.
    pub principal: Principal,
    /// The connection that reserved it, for the per-client cap.
    pub client: u64,
    pub expires: Instant,
}

/// The daemon's streams: tickets not yet used, and how many are open.
pub struct Streams {
    pending: Mutex<HashMap<String, Reservation>>,
    open: Arc<AtomicUsize>,
    ttl: Duration,
}

/// Counts an open stream until dropped.
pub struct OpenStream {
    open: Arc<AtomicUsize>,
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        self.open.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Default for Streams {
    fn default() -> Self {
        Self::with_ttl(ticket_ttl())
    }
}

/// [`stream::TICKET_TTL_MS`], or `THURM_STREAM_TICKET_MS` (tests).
pub(crate) fn ticket_ttl() -> Duration {
    let ms = std::env::var("THURM_STREAM_TICKET_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(stream::TICKET_TTL_MS);
    Duration::from_millis(ms.into())
}

/// Whether `a` and `b` are the same caller: the same local user, or the same tailnet user.
fn same_principal(a: &Principal, b: &Principal) -> bool {
    use thurm_proto::PrincipalKind;
    a.kind == b.kind
        && match a.kind {
            PrincipalKind::Peer => a.uid == b.uid,
            PrincipalKind::Tailscale => {
                (a.user_id.is_some_and(|id| id != 0) && a.user_id == b.user_id)
                    || (a.user_id.is_none()
                        && b.user_id.is_none()
                        && a.via.as_deref() == Some("serve")
                        && b.via.as_deref() == Some("serve")
                        && a.login_name.as_deref().is_some_and(|l| {
                            !l.trim().is_empty()
                                && b.login_name
                                    .as_deref()
                                    .is_some_and(|r| l.eq_ignore_ascii_case(r))
                        }))
            }
            PrincipalKind::WireGuard | PrincipalKind::Iroh => {
                a.node.as_deref().is_some_and(|k| !k.is_empty()) && a.node == b.node
            }
        }
}

fn new_ticket() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("no random source for the ticket: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

impl Streams {
    pub fn with_ttl(ttl: Duration) -> Streams {
        Streams {
            pending: Mutex::new(HashMap::new()),
            open: Arc::new(AtomicUsize::new(0)),
            ttl,
        }
    }

    /// Reserves a stream for `client`, connected as `principal`: its ticket and how long it is
    /// valid.
    pub fn reserve(
        &self,
        kind: Kind,
        client: u64,
        principal: Principal,
    ) -> Result<(String, u32), String> {
        if self.open.load(Ordering::Acquire) >= MAX_OPEN {
            return Err(format!("too many open streams (at most {MAX_OPEN})"));
        }
        let now = Instant::now();
        let mut pending = self.pending.lock();
        pending.retain(|_, r| r.expires > now);
        if pending.len() >= MAX_PENDING {
            return Err(format!(
                "too many streams waiting to open (at most {MAX_PENDING} in all)"
            ));
        }
        if pending.values().filter(|r| r.client == client).count() >= MAX_PENDING_PER_CLIENT {
            return Err(format!(
                "too many streams waiting to open (at most {MAX_PENDING_PER_CLIENT})"
            ));
        }
        let ticket = new_ticket()?;
        pending.insert(
            ticket.clone(),
            Reservation {
                kind,
                principal,
                client,
                expires: now + self.ttl,
            },
        );
        Ok((ticket, self.ttl.as_millis().min(u32::MAX as u128) as u32))
    }

    /// Forgets the tickets `client` reserved and did not use: a ticket lasts only while the
    /// connection that reserved it stays open.
    pub fn client_gone(&self, client: u64) {
        self.pending.lock().retain(|_, r| r.client != client);
    }

    /// Takes the reservation for `ticket`, presented by `principal`. Any attempt uses the ticket
    /// up: a wrong principal or a late one leaves nothing to try again.
    pub fn claim(
        &self,
        ticket: &str,
        principal: &Principal,
    ) -> Result<(Reservation, OpenStream), String> {
        let r = self
            .pending
            .lock()
            .remove(ticket)
            .ok_or("unknown or used stream ticket")?;
        if r.expires <= Instant::now() {
            return Err("the stream ticket expired".into());
        }
        if !same_principal(&r.principal, principal) {
            return Err("the stream ticket belongs to another caller".into());
        }
        let open = self.open.fetch_add(1, Ordering::AcqRel);
        let guard = OpenStream {
            open: self.open.clone(),
        };
        if open >= MAX_OPEN {
            return Err(format!("too many open streams (at most {MAX_OPEN})"));
        }
        Ok((r, guard))
    }

    #[cfg(test)]
    fn pending(&self) -> usize {
        self.pending.lock().len()
    }
}

/// How far each direction got, and whether the stream is over; behind the socket's writer.
struct Out {
    socket: DaemonStream,
    /// This side sent `End`.
    sent_end: bool,
    /// The other side sent `End`.
    got_end: bool,
    /// A `Close` went out (or the socket failed): nothing more is sent.
    closed: bool,
}

impl Out {
    fn send(&mut self, frame: &StreamFrame) {
        if self.closed {
            return;
        }
        if stream::write_frame(&mut self.socket, frame).is_err() {
            self.closed = true;
        }
    }

    fn send_data(&mut self, data: &[u8]) -> bool {
        if self.closed {
            return false;
        }
        if stream::write_data(&mut self.socket, data).is_err() {
            self.closed = true;
        }
        !self.closed
    }

    /// Closes the stream with `why` (once).
    fn close(&mut self, why: StreamClose) {
        self.send(&StreamFrame::Close(why));
        self.closed = true;
        let _ = self.socket.shutdown(Shutdown::Both);
    }

    /// Closes the stream when both directions have ended.
    fn close_if_done(&mut self) {
        if self.sent_end && self.got_end && !self.closed {
            self.close(StreamClose::Ok);
        }
    }
}

/// Carries an opened stream: `reader` and `writer` are the connection's two halves (the reader
/// may hold bytes already read past the `StreamOpen`). Returns once the stream is over.
pub(crate) fn serve<R: Read>(
    kind: Kind,
    reader: R,
    writer: impl Into<DaemonStream>,
    open: OpenStream,
) {
    serve_with(kind, reader, writer.into(), open, |name, pump| {
        std::thread::Builder::new().name(name).spawn(pump)
    });
}

type Pump = Box<dyn FnOnce() + Send>;

/// [`serve`], starting the target-to-caller thread with `spawn`.
fn serve_with<R: Read>(
    kind: Kind,
    mut reader: R,
    writer: impl Into<DaemonStream>,
    _open: OpenStream,
    spawn: impl FnOnce(String, Pump) -> std::io::Result<std::thread::JoinHandle<()>>,
) {
    let writer: DaemonStream = writer.into();
    let writer_ctl = match writer.try_clone() {
        Ok(w) => w,
        Err(e) => {
            let mut out = Out {
                socket: writer,
                sent_end: false,
                got_end: false,
                closed: false,
            };
            out.close(StreamClose::Internal(format!(
                "cloning the stream writer: {e}"
            )));
            return;
        }
    };
    let aborted = Arc::new(AtomicBool::new(false));
    let out = Arc::new(Mutex::new(Out {
        socket: writer,
        sent_end: false,
        got_end: false,
        closed: false,
    }));
    let (port, at) = match kind {
        Kind::Tcp { port } => (port, Loopback::Any),
        Kind::TcpAt { port, at } => (port, at),
        _ => {
            out.lock()
                .close(StreamClose::Internal("not a TCP stream".into()));
            return;
        }
    };
    let tcp = match dial_loopback(port, at) {
        Ok(tcp) => tcp,
        Err(e) => {
            out.lock().close(StreamClose::Refused(e));
            return;
        }
    };
    let Ok(tcp_rd) = tcp.try_clone() else {
        out.lock()
            .close(StreamClose::Internal("cloning the connection".into()));
        return;
    };
    // The target to the caller.
    let up = {
        let out = out.clone();
        let aborted = aborted.clone();
        spawn(
            format!("stream-{port}"),
            Box::new(move || pump_target(tcp_rd, &out, &aborted)),
        )
    };
    // Without it nothing would ever end the caller's side: say so and stop.
    let up = match up {
        Ok(up) => up,
        Err(e) => {
            let _ = tcp.shutdown(Shutdown::Both);
            out.lock().close(StreamClose::Internal(format!(
                "starting the stream's thread: {e}"
            )));
            return;
        }
    };
    // The caller to the target.
    loop {
        match stream::read_frame(&mut reader) {
            Ok(Some(StreamFrame::Data(data))) => {
                if let Err(e) = (&tcp).write_all(&data) {
                    aborted.store(true, Ordering::Release);
                    let _ = tcp.shutdown(Shutdown::Both);
                    close_out(&out, &writer_ctl, StreamClose::Internal(e.to_string()));
                    break;
                }
            }
            Ok(Some(StreamFrame::End)) => {
                let _ = tcp.shutdown(Shutdown::Write);
                let mut o = out.lock();
                o.got_end = true;
                o.close_if_done();
            }
            Ok(Some(StreamFrame::Close(_))) => {
                aborted.store(true, Ordering::Release);
                let _ = tcp.shutdown(Shutdown::Both);
                close_out(&out, &writer_ctl, StreamClose::Aborted);
                break;
            }
            // Gone without a word, or out of step: nothing it sent can be trusted to be whole.
            Ok(None) | Err(_) => {
                aborted.store(true, Ordering::Release);
                let _ = tcp.shutdown(Shutdown::Both);
                let _ = writer_ctl.shutdown(Shutdown::Both);
                let mut o = out.lock();
                o.closed = true;
                let _ = o.socket.shutdown(Shutdown::Both);
                break;
            }
        }
    }
    aborted.store(true, Ordering::Release);
    let _ = tcp.shutdown(Shutdown::Both);
    let _ = up.join();
}

/// Closes `out` with `why`, briefly giving an active reader a chance to drain `pump_target`'s
/// current write before shutting down `writer_ctl` to break a stalled-socket deadlock.
fn close_out(out: &Mutex<Out>, writer_ctl: &DaemonStream, why: StreamClose) {
    let deadline = Instant::now() + Duration::from_millis(50);
    loop {
        if let Some(mut o) = out.try_lock() {
            o.close(why);
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = writer_ctl.shutdown(Shutdown::Both);
    out.lock().close(why);
}

/// Copies what the target sends into `Data` frames, then `End` (or a close on an error).
fn pump_target(mut tcp: TcpStream, out: &Mutex<Out>, aborted: &AtomicBool) {
    let mut buf = vec![0u8; MAX_DATA];
    loop {
        if aborted.load(Ordering::Acquire) {
            let _ = tcp.shutdown(Shutdown::Both);
            return;
        }
        match tcp.read(&mut buf) {
            Ok(0) => {
                if aborted.load(Ordering::Acquire) {
                    return;
                }
                let mut o = out.lock();
                if !o.closed && !aborted.load(Ordering::Acquire) {
                    o.send(&StreamFrame::End);
                    o.sent_end = true;
                    o.close_if_done();
                }
                return;
            }
            Ok(n) => {
                if aborted.load(Ordering::Acquire) || !out.lock().send_data(&buf[..n]) {
                    let _ = tcp.shutdown(Shutdown::Both);
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                if !aborted.load(Ordering::Acquire) {
                    out.lock().close(StreamClose::Internal(e.to_string()));
                }
                return;
            }
        }
    }
}

/// Connects to `port` on the loopback address `at` (`Any`: IPv4, then IPv6). Never another
/// address.
fn dial_loopback(port: u16, at: Loopback) -> Result<TcpStream, String> {
    let v4: SocketAddr = (std::net::Ipv4Addr::LOCALHOST, port).into();
    let v6: SocketAddr = (std::net::Ipv6Addr::LOCALHOST, port).into();
    let addrs = match at {
        Loopback::Any => vec![v4, v6],
        Loopback::V4 => vec![v4],
        Loopback::V6 => vec![v6],
    };
    let mut last = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(format!(
        "nothing accepts connections on port {port}: {}",
        last.map_or_else(String::new, |e| e.to_string())
    ))
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;
    use thurm_proto::PrincipalKind;

    fn peer(uid: u32) -> Principal {
        Principal {
            kind: PrincipalKind::Peer,
            uid: Some(uid),
            ..Default::default()
        }
    }

    fn tailnet(user: i64) -> Principal {
        Principal {
            kind: PrincipalKind::Tailscale,
            user_id: Some(user),
            ..Default::default()
        }
    }

    #[test]
    fn a_ticket_is_used_once() {
        let s = Streams::with_ttl(Duration::from_secs(60));
        let (t, ms) = s.reserve(Kind::Tcp { port: 1 }, 1, peer(501)).unwrap();
        assert_eq!(t.len(), 64);
        assert_eq!(ms, 60_000);
        let (r, _open) = s.claim(&t, &peer(501)).unwrap();
        assert_eq!(r.kind, Kind::Tcp { port: 1 });
        assert!(s.claim(&t, &peer(501)).is_err());
    }

    #[test]
    fn another_principal_uses_the_ticket_up() {
        let s = Streams::with_ttl(Duration::from_secs(60));
        let (t, _) = s.reserve(Kind::Tcp { port: 1 }, 1, tailnet(7)).unwrap();
        assert!(s.claim(&t, &tailnet(8)).is_err());
        assert!(s.claim(&t, &tailnet(7)).is_err());
        let (t, _) = s.reserve(Kind::Tcp { port: 1 }, 1, peer(501)).unwrap();
        assert!(s.claim(&t, &tailnet(7)).is_err());
        let (t, _) = s.reserve(Kind::Tcp { port: 1 }, 1, peer(501)).unwrap();
        assert!(s.claim(&t, &peer(502)).is_err());
    }

    #[test]
    fn a_tailnet_caller_without_a_user_matches_nobody() {
        let none = Principal {
            kind: PrincipalKind::Tailscale,
            ..Default::default()
        };
        assert!(!same_principal(&none, &none));
    }

    fn tailnet_serve(login_name: Option<&str>) -> Principal {
        Principal {
            kind: PrincipalKind::Tailscale,
            via: Some("serve".into()),
            login_name: login_name.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn tailnet_serve_callers_match_by_case_insensitive_login_name() {
        let s = Streams::with_ttl(Duration::from_secs(60));
        let owner = tailnet_serve(Some("Alice@Example.com"));
        let same_case = tailnet_serve(Some("Alice@Example.com"));
        let diff_case = tailnet_serve(Some("alice@example.com"));
        assert!(same_principal(&owner, &same_case));
        assert!(same_principal(&owner, &diff_case));

        let (t, _) = s.reserve(Kind::Tcp { port: 1 }, 1, owner).unwrap();
        let (r, _open) = s.claim(&t, &diff_case).unwrap();
        assert_eq!(r.kind, Kind::Tcp { port: 1 });
    }

    #[test]
    fn tailnet_serve_callers_fail_closed_on_missing_empty_mismatched_or_cross_mode_principals() {
        let alice = tailnet_serve(Some("alice@example.com"));
        let bob = tailnet_serve(Some("bob@example.com"));
        let empty = tailnet_serve(Some(""));
        let whitespace = tailnet_serve(Some("   "));
        let tabs_newlines = tailnet_serve(Some("\t\n"));
        let missing = tailnet_serve(None);
        let non_serve_same_login = Principal {
            kind: PrincipalKind::Tailscale,
            via: Some("node".into()),
            login_name: Some("alice@example.com".into()),
            ..Default::default()
        };
        let user_id_caller = Principal {
            kind: PrincipalKind::Tailscale,
            user_id: Some(7),
            via: Some("node".into()),
            login_name: Some("alice@example.com".into()),
            ..Default::default()
        };
        let serve_with_user_id = Principal {
            kind: PrincipalKind::Tailscale,
            user_id: Some(7),
            via: Some("serve".into()),
            login_name: Some("alice@example.com".into()),
            ..Default::default()
        };
        let zero_user_id_a = Principal {
            kind: PrincipalKind::Tailscale,
            user_id: Some(0),
            via: Some("serve".into()),
            login_name: Some("alice@example.com".into()),
            ..Default::default()
        };
        let zero_user_id_b = Principal {
            kind: PrincipalKind::Tailscale,
            user_id: Some(0),
            via: Some("serve".into()),
            login_name: Some("bob@example.com".into()),
            ..Default::default()
        };

        assert!(!same_principal(&alice, &bob));
        assert!(!same_principal(&alice, &empty));
        assert!(!same_principal(&empty, &empty));
        assert!(!same_principal(&alice, &whitespace));
        assert!(!same_principal(&whitespace, &whitespace));
        assert!(!same_principal(&tabs_newlines, &tabs_newlines));
        assert!(!same_principal(&alice, &missing));
        assert!(!same_principal(&missing, &missing));
        assert!(!same_principal(&alice, &non_serve_same_login));
        assert!(!same_principal(&non_serve_same_login, &non_serve_same_login));
        assert!(!same_principal(&alice, &user_id_caller));
        assert!(!same_principal(&alice, &serve_with_user_id));
        assert!(!same_principal(&tailnet(0), &tailnet(0)));
        assert!(!same_principal(&zero_user_id_a, &zero_user_id_a));
        assert!(!same_principal(&zero_user_id_a, &zero_user_id_b));
    }

    #[test]
    fn an_expired_ticket_is_refused_and_pruned() {
        let s = Streams::with_ttl(Duration::from_millis(1));
        let (t, _) = s.reserve(Kind::Tcp { port: 1 }, 1, peer(501)).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        assert!(s.claim(&t, &peer(501)).is_err());
        s.reserve(Kind::Tcp { port: 1 }, 1, peer(501)).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        s.reserve(Kind::Tcp { port: 1 }, 1, peer(501)).unwrap();
        assert_eq!(s.pending(), 1);
    }

    #[test]
    fn pending_tickets_are_capped_per_client() {
        let s = Streams::with_ttl(Duration::from_secs(60));
        for _ in 0..MAX_PENDING_PER_CLIENT {
            s.reserve(Kind::Tcp { port: 1 }, 1, peer(501)).unwrap();
        }
        assert!(s.reserve(Kind::Tcp { port: 1 }, 1, peer(501)).is_err());
        s.reserve(Kind::Tcp { port: 1 }, 2, peer(501)).unwrap();
    }

    #[test]
    fn pending_tickets_are_capped_in_all() {
        let s = Streams::with_ttl(Duration::from_secs(60));
        let clients = (MAX_PENDING / MAX_PENDING_PER_CLIENT) as u64;
        for client in 0..clients {
            for _ in 0..MAX_PENDING_PER_CLIENT {
                s.reserve(Kind::Tcp { port: 1 }, client, peer(501)).unwrap();
            }
        }
        let e = s
            .reserve(Kind::Tcp { port: 1 }, clients, peer(501))
            .unwrap_err();
        assert!(e.contains("in all"), "{e}");
        s.client_gone(0);
        s.reserve(Kind::Tcp { port: 1 }, clients, peer(501))
            .unwrap();
    }

    #[test]
    fn a_gone_client_leaves_no_tickets() {
        let s = Streams::with_ttl(Duration::from_secs(60));
        let (mine, _) = s.reserve(Kind::Tcp { port: 1 }, 1, peer(501)).unwrap();
        let (theirs, _) = s.reserve(Kind::Tcp { port: 1 }, 2, peer(501)).unwrap();
        s.client_gone(1);
        assert_eq!(s.pending(), 1);
        let Err(e) = s.claim(&mine, &peer(501)) else {
            panic!("a gone client's ticket opened");
        };
        assert!(e.contains("unknown or used"), "{e}");
        s.claim(&theirs, &peer(501)).unwrap();
    }

    #[test]
    fn a_dial_to_one_loopback_reaches_only_that_one() {
        // Two programs on the same port, one per loopback address.
        let v4 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = v4.local_addr().unwrap().port();
        // Hold `SPAWN_LOCK` around binding and dropping `v6`: on macOS, `TcpListener::bind`
        // sets `FIOCLEX` after `socket()`, and in-flight `posix_spawn`/`fork` calls temporarily
        // duplicate even `FD_CLOEXEC` descriptors until `exec` completes — either can keep
        // `[::1]:port` listening past `drop(v6)`.
        let v6 = {
            let _spawning = crate::pty::SPAWN_LOCK.lock();
            std::net::TcpListener::bind(("::1", port))
        };
        let Ok(v6) = v6 else {
            return; // No IPv6 here, or the port is taken there.
        };
        let peer_of = |at| dial_loopback(port, at).unwrap().peer_addr().unwrap();
        assert!(peer_of(Loopback::V6).is_ipv6());
        assert!(peer_of(Loopback::V4).is_ipv4());
        assert!(peer_of(Loopback::Any).is_ipv4());
        // Nothing on IPv6: a dial to it is refused, not sent to the IPv4 one.
        {
            let _spawning = crate::pty::SPAWN_LOCK.lock();
            drop(v6);
        }
        assert!(dial_loopback(port, Loopback::V6).is_err());
        assert!(
            dial_loopback(port, Loopback::Any)
                .unwrap()
                .peer_addr()
                .unwrap()
                .is_ipv4()
        );
    }

    #[test]
    fn dropped_loopback_listener_is_immediately_refused_during_concurrent_spawns() {
        let v6_available = {
            let _spawning = crate::pty::SPAWN_LOCK.lock();
            std::net::TcpListener::bind(("::1", 0)).is_ok()
        };
        if !v6_available {
            return;
        }

        struct Spawners {
            stop: Arc<AtomicBool>,
            threads: Vec<std::thread::JoinHandle<()>>,
        }
        impl Drop for Spawners {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Relaxed);
                for t in self.threads.drain(..) {
                    let _ = t.join();
                }
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let mut cmd = std::process::Command::new("/bin/sh");
                        cmd.args(["-c", ""])
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null());
                        if let Ok(mut child) = crate::pty::spawn_locked(&mut cmd) {
                            let _ = child.wait();
                        }
                    }
                })
            })
            .collect();
        let _spawners = Spawners { stop, threads };

        for _ in 0..40 {
            let v4 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = v4.local_addr().unwrap().port();
            let v6 = {
                let _spawning = crate::pty::SPAWN_LOCK.lock();
                std::net::TcpListener::bind(("::1", port))
            };
            let Ok(v6) = v6 else {
                continue;
            };
            assert!(
                dial_loopback(port, Loopback::V6)
                    .unwrap()
                    .peer_addr()
                    .unwrap()
                    .is_ipv6()
            );
            {
                let _spawning = crate::pty::SPAWN_LOCK.lock();
                drop(v6);
            }
            assert!(
                dial_loopback(port, Loopback::V6).is_err(),
                "dropped IPv6 listener on port {port} stayed reachable during concurrent spawns"
            );
        }
    }

    #[test]
    fn a_stream_whose_thread_cannot_start_closes_with_the_reason() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let s = Streams::with_ttl(Duration::from_secs(60));
        let (t, _) = s.reserve(Kind::Tcp { port }, 1, peer(501)).unwrap();
        let (r, open) = s.claim(&t, &peer(501)).unwrap();
        let (mut caller, daemon) = UnixStream::pair().unwrap();
        let reader = daemon.try_clone().unwrap();
        let server = std::thread::spawn(move || {
            serve_with(r.kind, reader, daemon, open, |_, _| {
                Err(std::io::Error::other("no threads left"))
            })
        });
        let Some(StreamFrame::Close(StreamClose::Internal(why))) =
            stream::read_frame(&mut caller).unwrap()
        else {
            panic!("no Internal close");
        };
        assert!(why.contains("no threads left"), "{why}");
        assert_eq!(stream::read_frame(&mut caller).unwrap(), None);
        server.join().unwrap();
        assert_eq!(s.open.load(Ordering::Acquire), 0);
    }

    #[test]
    fn open_streams_are_capped_and_counted_down() {
        let s = Streams::with_ttl(Duration::from_secs(60));
        let mut open = Vec::new();
        for i in 0..MAX_OPEN as u64 {
            let (t, _) = s.reserve(Kind::Tcp { port: 1 }, i, peer(501)).unwrap();
            open.push(s.claim(&t, &peer(501)).unwrap().1);
        }
        assert!(s.reserve(Kind::Tcp { port: 1 }, 0, peer(501)).is_err());
        open.pop();
        let (t, _) = s.reserve(Kind::Tcp { port: 1 }, 0, peer(501)).unwrap();
        s.claim(&t, &peer(501)).unwrap();
    }

    #[test]
    fn stalled_caller_disconnect_or_close_never_deadlocks_teardown() {
        for send_close in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let (accepted_tx, accepted_rx) = crossbeam_channel::bounded(1);
            let target = std::thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                let _ = accepted_tx.send(());
                let chunk = vec![0x5a; 64 * 1024];
                while sock.write_all(&chunk).is_ok() {}
            });

            let s = Streams::with_ttl(Duration::from_secs(60));
            let (t, _) = s.reserve(Kind::Tcp { port }, 1, peer(501)).unwrap();
            let (r, open) = s.claim(&t, &peer(501)).unwrap();
            let (mut caller, daemon) = UnixStream::pair().unwrap();
            let reader = daemon.try_clone().unwrap();
            let (done_tx, done_rx) = crossbeam_channel::bounded(1);
            let server = std::thread::spawn(move || {
                serve(r.kind, reader, daemon, open);
                let _ = done_tx.send(());
            });

            accepted_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            // Let the TCP flood fill the UnixStream send buffer so `pump_target` blocks inside
            // `out.lock().send_data(...)`.
            std::thread::sleep(Duration::from_millis(150));

            if send_close {
                let _ = stream::write_frame(&mut caller, &StreamFrame::Close(StreamClose::Aborted));
            }
            drop(caller);

            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("serve deadlocked on stalled caller teardown");
            server.join().unwrap();
            let _ = target.join();
            assert_eq!(s.open.load(Ordering::Acquire), 0);
        }
    }

    #[test]
    fn same_principal_for_wireguard_requires_matching_non_empty_pubkey() {
        fn wg(node: Option<&str>) -> Principal {
            Principal {
                kind: thurm_proto::PrincipalKind::WireGuard,
                display: "peer".into(),
                node: node.map(str::to_owned),
                via: Some("wireguard".into()),
                ..Default::default()
            }
        }
        assert!(same_principal(&wg(Some("PubKeyA=")), &wg(Some("PubKeyA="))));
        assert!(!same_principal(&wg(Some("PubKeyA=")), &wg(Some("PubKeyB="))));
        assert!(!same_principal(&wg(None), &wg(None)));
        assert!(!same_principal(&wg(Some("")), &wg(Some(""))));
        assert!(!same_principal(&wg(Some("PubKeyA=")), &peer(501)));
    }

    #[test]
    fn same_principal_for_iroh_requires_matching_non_empty_endpoint_id() {
        fn iroh(node: Option<&str>) -> Principal {
            Principal {
                kind: thurm_proto::PrincipalKind::Iroh,
                display: "iphone".into(),
                node: node.map(str::to_owned),
                via: Some("iroh".into()),
                ..Default::default()
            }
        }
        fn wg(node: Option<&str>) -> Principal {
            Principal {
                kind: thurm_proto::PrincipalKind::WireGuard,
                display: "wg".into(),
                node: node.map(str::to_owned),
                via: Some("wireguard".into()),
                ..Default::default()
            }
        }
        let id_a = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        let id_b = "1111111111111111111111111111111111111111111111111111111111111111";

        assert!(same_principal(&iroh(Some(id_a)), &iroh(Some(id_a))));
        assert!(!same_principal(&iroh(Some(id_a)), &iroh(Some(id_b))));
        assert!(!same_principal(&iroh(None), &iroh(None)));
        assert!(!same_principal(&iroh(Some("")), &iroh(Some(""))));
        assert!(!same_principal(&iroh(Some(id_a)), &iroh(None)));
        assert!(!same_principal(&iroh(Some(id_a)), &iroh(Some(""))));
        // Same node string on a different transport must never match.
        assert!(!same_principal(&iroh(Some(id_a)), &wg(Some(id_a))));
        assert!(!same_principal(&iroh(Some(id_a)), &peer(501)));

        // Stream ticket reserve/claim enforces PrincipalKind::Iroh identity boundaries.
        let s = Streams::with_ttl(Duration::from_secs(60));
        let (t_ok, _) = s.reserve(Kind::Tcp { port: 1 }, 1, iroh(Some(id_a))).unwrap();
        let (r, _open) = s.claim(&t_ok, &iroh(Some(id_a))).unwrap();
        assert_eq!(r.kind, Kind::Tcp { port: 1 });

        let (t_mismatch, _) = s.reserve(Kind::Tcp { port: 1 }, 1, iroh(Some(id_a))).unwrap();
        assert!(s.claim(&t_mismatch, &iroh(Some(id_b))).is_err());
        // Failed claim consumes the ticket.
        assert!(s.claim(&t_mismatch, &iroh(Some(id_a))).is_err());

        let (t_none, _) = s.reserve(Kind::Tcp { port: 1 }, 1, iroh(None)).unwrap();
        assert!(s.claim(&t_none, &iroh(None)).is_err());
    }
}
