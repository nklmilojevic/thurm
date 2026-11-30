//! One supervised tunnel per `[[remote]]` host: `ssh -N -L <local.sock>:<remote.sock>`, or for
//! a host with `tailnet` a relay from `<local.sock>` over the tailnet ([`crate::tailnet`]),
//! reconnected with exponential backoff (capped at two minutes, reset after a minute of
//! healthy connection) and on demand ([`Supervisor::kick`]: wake from sleep, network change,
//! the app's connection dropping).
//!
//! Every state change is reported to the app and written to `<name>.state` (JSON) next to the
//! local socket, where `thurm --remote` reads it. Background reconnects never install
//! anything: a host without Thurm or with another protocol only reports that.

use std::collections::HashMap;
use std::io::{BufReader, Read};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use thurm_config::{RemoteConfig, TailnetTarget};
use thurm_proto::{Envelope, PROTOCOL_VERSION, Request, Response, ServerMessage, codec};

use crate::ssh::{Ssh, SshError};
use crate::tailnet::{self as tn, OpenError, Via};
use crate::{HostInfo, probe, start_daemon};
use thurm_tailnet_client::ConnectError;

pub const MAX_BACKOFF: Duration = Duration::from_secs(120);
/// A connection that lasted this long resets the backoff.
pub const HEALTHY_AFTER: Duration = Duration::from_secs(60);
/// How long a probe of the daemon behind a connected tunnel may take. A saturated link queues
/// the answer behind the output it carries, so this is as long as the relay's own probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Connecting,
    Connected,
    /// Lost or not reached yet; retrying on its own.
    Reconnecting,
    /// ssh needs the user (host key, authentication, config); retried, but it won't pass
    /// by itself.
    NeedsAttention,
    /// Thurm is not installed on the host.
    NotInstalled,
    /// The host's daemon (or its `thurm`) speaks another protocol: install our build.
    UpgradeNeeded,
    /// `enabled = false`.
    Disabled,
    Stopped,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Phase::Connecting => "connecting",
            Phase::Connected => "connected",
            Phase::Reconnecting => "reconnecting",
            Phase::NeedsAttention => "needs attention",
            Phase::NotInstalled => "not installed",
            Phase::UpgradeNeeded => "upgrade needed",
            Phase::Disabled => "disabled",
            Phase::Stopped => "stopped",
        }
    }
}

/// How a host is reached.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    #[default]
    Ssh,
    Tailnet,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub name: String,
    pub host: String,
    pub phase: Phase,
    /// What went wrong (ssh's stderr, the protocol mismatch...).
    pub message: Option<String>,
    /// Local end of the tunnel.
    pub socket: String,
    /// Unix seconds of the next retry, while waiting for one.
    pub retry_at: Option<u64>,
    /// Unix seconds this phase started.
    pub since: u64,
    /// The host's daemon build and protocol, once known.
    pub remote_build: Option<String>,
    pub remote_protocol: Option<u32>,
    /// Connected to another build of the same protocol: an upgrade is available.
    pub upgrade_available: bool,
    /// Platform, for the install offer.
    pub os: Option<String>,
    pub arch: Option<String>,
    /// logind removes the runtime directory (and the daemon's socket) at logout unless
    /// lingering is on.
    pub linger: Option<String>,
    /// pid of the app process that owns the tunnel (stale state files are ignored).
    pub owner_pid: u32,
    /// The `ssh` process of a connected tunnel.
    #[serde(default)]
    pub tunnel_pid: Option<u32>,
    #[serde(default)]
    pub transport: Transport,
    /// How a tailnet host's connection reached the tailnet, once connected.
    #[serde(default)]
    pub via: Option<Via>,
    /// Which destination settings the connection was made with: 0 at start, one more each time
    /// the host's ssh target, socket or tailnet address changes ([`Supervisor::settings`]).
    #[serde(default)]
    pub settings: u64,
    /// The daemon's identifier, once connected to one that says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_id: Option<String>,
}

impl Status {
    fn new(remote: &RemoteConfig) -> Status {
        Status {
            name: remote.name.clone(),
            host: remote.host.clone(),
            phase: if remote.enabled {
                Phase::Connecting
            } else {
                Phase::Disabled
            },
            message: None,
            socket: thurm_config::remote_socket_path(&remote.name)
                .display()
                .to_string(),
            retry_at: None,
            since: now_secs(),
            remote_build: None,
            remote_protocol: None,
            upgrade_available: false,
            os: None,
            arch: None,
            linger: None,
            owner_pid: std::process::id(),
            tunnel_pid: None,
            settings: 0,
            transport: transport_of(remote),
            via: None,
            daemon_id: None,
        }
    }

    /// Reads `name`'s state file, when a live process owns it.
    pub fn read(name: &str) -> Option<Status> {
        let text = std::fs::read_to_string(thurm_config::remote_state_path(name)).ok()?;
        let s: Status = serde_json::from_str(&text).ok()?;
        let alive = unsafe { libc::kill(s.owner_pid as libc::pid_t, 0) } == 0;
        alive.then_some(s)
    }
}

fn transport_of(remote: &RemoteConfig) -> Transport {
    if remote.tailnet.is_some() {
        Transport::Tailnet
    } else {
        Transport::Ssh
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Delay before retry number `attempt` (0-based): 1, 2, 4 ... seconds, at most two minutes.
pub fn backoff(attempt: u32) -> Duration {
    let secs = 1u64.checked_shl(attempt.min(16)).unwrap_or(u64::MAX);
    Duration::from_secs(secs).min(MAX_BACKOFF)
}

/// Asks the daemon behind `socket` for its protocol and build, giving up after `timeout`
/// (a tunnel whose network is gone accepts the connection and then never answers).
pub fn ping(socket: &Path, timeout: Duration) -> Result<(u32, String), PingError> {
    let stream = UnixStream::connect(socket).map_err(|e| PingError::Unreachable(e.to_string()))?;
    ping_stream(stream, timeout)
}

/// Like [`ping`], over a connection already open to the daemon.
pub fn ping_stream(stream: UnixStream, timeout: Duration) -> Result<(u32, String), PingError> {
    hello_stream(stream, timeout, false).map(|h| (h.version, h.build))
}

/// What a daemon said to Hello.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub version: u32,
    pub build: String,
    /// Its [`Request::DaemonId`], when asked for and it has one (a daemon from before
    /// [`thurm_proto::CAP_DAEMON_ID`] doesn't).
    pub daemon_id: Option<String>,
}

/// Like [`ping`], also asking for the daemon's identifier.
pub fn identify(socket: &Path, timeout: Duration) -> Result<Hello, PingError> {
    let stream = UnixStream::connect(socket).map_err(|e| PingError::Unreachable(e.to_string()))?;
    hello_stream(stream, timeout, true)
}

/// Says Hello on `stream`; with `identify`, then asks a daemon that can say for its identifier.
pub fn hello_stream(
    stream: UnixStream,
    timeout: Duration,
    identify: bool,
) -> Result<Hello, PingError> {
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    let mut w = stream
        .try_clone()
        .map_err(|e| PingError::Unreachable(e.to_string()))?;
    codec::write_message(
        &mut w,
        &Envelope {
            id: 1,
            request: Request::Hello {
                client: "thurm-remote-ping".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: Vec::new(),
            },
        },
    )
    .map_err(|e| PingError::Unreachable(e.to_string()))?;
    let mut r = BufReader::new(stream);
    let (version, build, capabilities) = loop {
        match codec::read_message::<_, ServerMessage>(&mut r) {
            Ok(Some(ServerMessage::Response { id: 1, result })) => {
                break match result {
                    Ok(Response::Hello {
                        version,
                        build,
                        capabilities,
                        ..
                    }) if thurm_proto::hello_compatible(version, &capabilities) => {
                        (version, build, capabilities)
                    }
                    Ok(Response::Hello { version, .. }) => {
                        return Err(PingError::Protocol(version));
                    }
                    Ok(other) => {
                        return Err(PingError::Unreachable(format!("unexpected {other:?}")));
                    }
                    Err(e) => match mismatched_protocol(&e) {
                        Some(v) => return Err(PingError::Protocol(v)),
                        None => return Err(PingError::Unreachable(e)),
                    },
                };
            }
            Ok(Some(_)) => continue,
            Ok(None) => return Err(PingError::Unreachable("connection closed".into())),
            Err(e) => return Err(PingError::Unreachable(e.to_string())),
        }
    };
    let mut hello = Hello {
        version,
        build,
        daemon_id: None,
    };
    if !identify || !capabilities.iter().any(|c| c == thurm_proto::CAP_DAEMON_ID) {
        return Ok(hello);
    }
    // Answered or not, the daemon is there: an identifier it can't give is an unknown one.
    let asked = codec::write_message(
        &mut w,
        &Envelope {
            id: 2,
            request: Request::DaemonId,
        },
    );
    if asked.is_ok() {
        loop {
            match codec::read_message::<_, ServerMessage>(&mut r) {
                Ok(Some(ServerMessage::Response { id: 2, result })) => {
                    if let Ok(Response::Text(id)) = result {
                        hello.daemon_id = Some(id).filter(|i| !i.trim().is_empty());
                    }
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
    }
    Ok(hello)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingError {
    Unreachable(String),
    /// The daemon speaks this other protocol.
    Protocol(u32),
}

fn mismatched_protocol(error: &str) -> Option<u32> {
    let rest = error.split("protocol mismatch: daemon ").nth(1)?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

type Listener = Box<dyn Fn(&Status) + Send + Sync>;

struct Inner {
    remote: Mutex<RemoteConfig>,
    /// `None` for a host reached over the tailnet only.
    ssh: Mutex<Option<Ssh>>,
    status: Mutex<Status>,
    /// Retry now; with `restart`, also drop a connected tunnel first.
    wake: Mutex<Option<bool>>,
    /// The host or socket was edited: a connected tunnel goes to the old one, replace it.
    reconfigured: AtomicBool,
    /// Bumped, under the `remote` lock, each time the destination settings change; `ssh` is
    /// replaced under that lock too, so the three always describe the same destination.
    settings: AtomicU64,
    /// The destination the connection being made (or held) uses, taken whole by `connect`.
    connecting: Mutex<Option<Destination>>,
    cond: Condvar,
    stop: AtomicBool,
    listener: Listener,
    write_state: bool,
}

/// Where one connection attempt goes, read at once ([`Inner::destination`]).
#[derive(Clone, Debug)]
struct Destination {
    settings: u64,
    ssh: Option<Ssh>,
    socket: Option<String>,
    tailnet: Option<String>,
}

/// Keeps one host's tunnel up on a background thread.
pub struct Supervisor {
    inner: Arc<Inner>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Supervisor {
    /// Starts supervising `remote`, with `ssh` to its ssh target (`None` for a host reached
    /// over the tailnet only). `listener` runs on the supervisor thread after every change.
    /// With `write_state`, the state file for `thurm --remote` is kept up to date.
    pub fn start(
        remote: RemoteConfig,
        ssh: Option<Ssh>,
        write_state: bool,
        listener: impl Fn(&Status) + Send + Sync + 'static,
    ) -> Supervisor {
        let inner = Arc::new(Inner {
            status: Mutex::new(Status::new(&remote)),
            remote: Mutex::new(remote),
            ssh: Mutex::new(ssh),
            wake: Mutex::new(None),
            reconfigured: AtomicBool::new(false),
            settings: AtomicU64::new(0),
            connecting: Mutex::new(None),
            cond: Condvar::new(),
            stop: AtomicBool::new(false),
            listener: Box::new(listener),
            write_state,
        });
        let run = inner.clone();
        let name = run.remote.lock().name.clone();
        let thread = std::thread::Builder::new()
            .name(format!("tunnel-{name}"))
            .spawn(move || run.run())
            .expect("spawn tunnel thread");
        Supervisor {
            inner,
            thread: Some(thread),
        }
    }

    pub fn status(&self) -> Status {
        self.inner.status.lock().clone()
    }

    pub fn name(&self) -> String {
        self.inner.remote.lock().name.clone()
    }

    /// Retry now instead of waiting out the backoff. With `restart`, a connected tunnel is
    /// checked and replaced when it no longer answers (after sleep or a network change).
    pub fn kick(&self, restart: bool) {
        let mut w = self.inner.wake.lock();
        *w = Some(w.unwrap_or(false) || restart);
        self.inner.cond.notify_all();
    }

    /// The destination settings now in force; a status of a connection made with them, or later
    /// ones, says so in [`Status::settings`].
    pub fn settings(&self) -> u64 {
        self.inner.settings.load(Ordering::SeqCst)
    }

    /// Picks up an edited `[[remote]]` entry (the tunnel is replaced when the host or the
    /// socket changed).
    pub fn update(&self, remote: RemoteConfig) -> Result<(), String> {
        let ssh = remote.ssh_target().map(Ssh::new).transpose()?;
        let (changed, moved) = {
            // The ssh target, the remote entry and the settings number change together, under
            // the lock `connect` takes its destination under: a connection never pairs the new
            // number with the old target.
            let mut cur = self.inner.remote.lock();
            let moved = cur.host != remote.host
                || cur.socket != remote.socket
                || cur.tailnet != remote.tailnet;
            let changed = moved || cur.enabled != remote.enabled;
            if moved {
                let mut current = self.inner.ssh.lock();
                let extra = current.as_ref().map(|c| c.extra.clone());
                *current = ssh.map(|ssh| Ssh {
                    extra: extra.unwrap_or(ssh.extra.clone()),
                    ..ssh
                });
                self.inner.settings.fetch_add(1, Ordering::SeqCst);
            }
            *cur = remote.clone();
            (changed, moved)
        };
        if moved {
            {
                let mut status = self.inner.status.lock();
                status.transport = transport_of(&remote);
                status.host = remote.host;
                status.via = None;
                // The old destination's daemon; the next connection says the new one's.
                status.daemon_id = None;
            }
            self.inner.reconfigured.store(true, Ordering::SeqCst);
        }
        if changed {
            self.kick(true);
        }
        Ok(())
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _w = self.inner.wake.lock();
        self.inner.stop.store(true, Ordering::Release);
        self.inner.cond.notify_all();
        drop(_w);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

enum Failure {
    Attention(String),
    Transient(String),
    NotInstalled(String),
    Upgrade(String),
    /// The host's daemon was down and has been started: try again right away.
    Restarted(String),
}

impl From<SshError> for Failure {
    fn from(e: SshError) -> Self {
        match e {
            SshError::Attention(m) => Failure::Attention(m),
            SshError::Transient(m) => Failure::Transient(m),
            e @ SshError::Remote { .. } => Failure::Transient(e.to_string()),
        }
    }
}

struct Tunnel {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Tunnel {
    fn stderr(&self) -> String {
        self.stderr.lock().trim().to_owned()
    }

    /// `Some(exit code)` once ssh is gone.
    fn exited(&mut self) -> Option<Option<i32>> {
        match self.child.try_wait() {
            Ok(Some(s)) => Some(s.code()),
            Ok(None) => None,
            Err(_) => Some(None),
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A connected host's tunnel.
enum Link {
    Ssh(Tunnel),
    Tailnet(Relay),
}

/// A tailnet host's tunnel: each connection to the local socket gets its own connection over
/// the tailnet, as `ssh -L` gives each its own channel. Dropping it closes them all.
struct Relay {
    shared: Arc<RelayShared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Why a relay couldn't carry a connection.
enum RelayFailure {
    /// Opening it over the tailnet: classified like the first connection's failure.
    Open(OpenError),
    /// Accepting it on the local socket.
    Local(String),
}

/// What a relay's connections tell it, and the supervisor reads.
#[derive(Default)]
struct RelayShared {
    stop: AtomicBool,
    /// Why the last connection couldn't be opened, until the supervisor looks.
    failure: Mutex<Option<RelayFailure>>,
    /// The route the last connection took, until the supervisor looks: the embedded node can
    /// go off (or come back) while the relay runs.
    route: Mutex<Option<Via>>,
    /// Every accepted local connection, from accept on, so stopping closes each one, even one
    /// still dialing.
    conns: Mutex<HashMap<u64, UnixStream>>,
}

impl Relay {
    fn start(
        listener: UnixListener,
        target: TailnetTarget,
        dial_socket: PathBuf,
        name: &str,
    ) -> std::io::Result<Relay> {
        // Polled, so stopping doesn't wait for a connection.
        listener.set_nonblocking(true)?;
        let shared = Arc::new(RelayShared::default());
        let ours = shared.clone();
        let target = Arc::new(target);
        let dial_socket = Arc::new(dial_socket);
        let thread = std::thread::Builder::new()
            .name(format!("relay-{name}"))
            .spawn(move || {
                let next = AtomicU64::new(0);
                while !ours.stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            let id = next.fetch_add(1, Ordering::Relaxed);
                            match conn.try_clone() {
                                Ok(c) => ours.conns.lock().insert(id, c),
                                Err(_) => continue,
                            };
                            let (target, dial_socket) = (target.clone(), dial_socket.clone());
                            let shared = ours.clone();
                            std::thread::spawn(move || {
                                relay_one(conn, &target, &dial_socket, &shared);
                                shared.conns.lock().remove(&id);
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(e) => {
                            *ours.failure.lock() =
                                Some(RelayFailure::Local(format!("the local socket: {e}")));
                            std::thread::sleep(Duration::from_millis(500));
                        }
                    }
                }
            })?;
        Ok(Relay {
            shared,
            thread: Some(thread),
        })
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        for (_, conn) in self.shared.conns.lock().drain() {
            let _ = conn.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Carries one local connection over its own tailnet connection until either side ends, unless
/// the relay stopped meanwhile.
fn relay_one(conn: UnixStream, target: &TailnetTarget, dial_socket: &Path, shared: &RelayShared) {
    // An accepted socket inherits the listener's non-blocking mode on macOS.
    if conn.set_nonblocking(false).is_err() {
        return;
    }
    let opened = match tn::open(target, dial_socket, thurm_tailnet_client::CONNECT_TIMEOUT) {
        Ok(o) => o,
        Err(e) => {
            *shared.failure.lock() = Some(RelayFailure::Open(e));
            return;
        }
    };
    // Stopped while dialing: the host was disabled, removed or moved; don't reach the old one.
    if shared.stop.load(Ordering::SeqCst) {
        return;
    }
    let tn::Opened {
        stream,
        session,
        via,
        ..
    } = opened;
    *shared.route.lock() = Some(via);
    splice(conn, stream);
    drop(session);
}

/// Copies both ways until either side ends, then closes both.
fn splice(a: UnixStream, b: UnixStream) {
    let (Ok(mut a_rd), Ok(mut b_rd)) = (a.try_clone(), b.try_clone()) else {
        return;
    };
    let (Ok(a2), Ok(b2)) = (a.try_clone(), b.try_clone()) else {
        return;
    };
    let close = move |x: &UnixStream, y: &UnixStream| {
        let _ = x.shutdown(std::net::Shutdown::Both);
        let _ = y.shutdown(std::net::Shutdown::Both);
    };
    let up = std::thread::spawn(move || {
        let mut b_wr = &b2;
        let _ = std::io::copy(&mut a_rd, &mut b_wr);
        close(&a2, &b2);
    });
    let mut a_wr = &a;
    let _ = std::io::copy(&mut b_rd, &mut a_wr);
    close(&a, &b);
    let _ = up.join();
}

impl Inner {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn set(&self, f: impl FnOnce(&mut Status)) {
        let snapshot = {
            let mut s = self.status.lock();
            let before = s.phase;
            f(&mut s);
            if s.phase != before {
                s.since = now_secs();
            }
            s.clone()
        };
        if self.write_state {
            write_state_file(&snapshot);
        }
        (self.listener)(&snapshot);
    }

    fn local_socket(&self) -> PathBuf {
        thurm_config::remote_socket_path(&self.remote.lock().name)
    }

    fn run(self: Arc<Self>) {
        let name = self.remote.lock().name.clone();
        if self.write_state {
            reap_stale_tunnel(&name);
        }
        let mut attempt = 0u32;
        loop {
            if self.stopped() {
                break;
            }
            if !self.remote.lock().enabled {
                self.set(|s| {
                    s.phase = Phase::Disabled;
                    s.message = None;
                    s.retry_at = None;
                });
                self.wait(None);
                continue;
            }
            self.set(|s| {
                if s.phase != Phase::NeedsAttention && s.phase != Phase::UpgradeNeeded {
                    s.phase = if attempt == 0 {
                        Phase::Connecting
                    } else {
                        Phase::Reconnecting
                    };
                }
                s.retry_at = None;
            });
            match self.connect() {
                Ok(link) => {
                    let connected = Instant::now();
                    let ended = match link {
                        Link::Ssh(tunnel) => Ok(self.hold(tunnel)),
                        Link::Tailnet(relay) => self.hold_relay(relay),
                    };
                    if connected.elapsed() >= HEALTHY_AFTER {
                        attempt = 0;
                    }
                    if self.stopped() {
                        break;
                    }
                    let reason = match ended {
                        Ok(reason) => reason,
                        // The host refused, or its daemon went down: as on the first connection.
                        Err(f) => {
                            self.set(|s| {
                                s.tunnel_pid = None;
                                s.via = None;
                            });
                            if self.report(f) {
                                attempt = 0;
                            }
                            let delay = backoff(attempt);
                            attempt = attempt.saturating_add(1);
                            let retry_at = now_secs() + delay.as_secs();
                            self.set(|s| s.retry_at = Some(retry_at));
                            self.wait(Some(delay));
                            continue;
                        }
                    };
                    self.set(|s| {
                        s.phase = Phase::Reconnecting;
                        s.message = Some(reason);
                        s.tunnel_pid = None;
                        s.via = None;
                    });
                    // A settings edit requests a new destination now. Do not apply the
                    // retry delay left over from failures at the previous destination.
                    if self.reconfigured.swap(false, Ordering::SeqCst) {
                        attempt = 0;
                        continue;
                    }
                }
                Err(f) => {
                    if self.report(f) {
                        attempt = 0;
                    }
                }
            }
            let delay = backoff(attempt);
            attempt = attempt.saturating_add(1);
            let retry_at = now_secs() + delay.as_secs();
            self.set(|s| s.retry_at = Some(retry_at));
            self.wait(Some(delay));
        }
        let _ = std::fs::remove_file(self.local_socket());
        self.set(|s| {
            s.phase = Phase::Stopped;
            s.retry_at = None;
        });
    }

    /// Sleeps until `timeout`, a kick or stop. Returns whether a restart was asked for.
    fn wait(&self, timeout: Option<Duration>) -> bool {
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        let mut w = self.wake.lock();
        while w.is_none() && !self.stopped() {
            match deadline {
                Some(d) => {
                    if self.cond.wait_until(&mut w, d).timed_out() {
                        break;
                    }
                }
                None => self.cond.wait(&mut w),
            }
        }
        w.take().unwrap_or(false)
    }

    /// The destination now: its ssh target, socket, tailnet address and settings number, all
    /// read under the one lock `update` changes them under.
    fn destination(&self) -> Destination {
        let remote = self.remote.lock();
        Destination {
            settings: self.settings.load(Ordering::SeqCst),
            ssh: self.ssh.lock().clone(),
            socket: remote.socket.clone(),
            tailnet: remote.tailnet.clone(),
        }
    }

    /// The settings number of the destination the current connection was made with.
    fn connected_settings(&self) -> u64 {
        self.connecting.lock().as_ref().map_or(0, |d| d.settings)
    }

    fn connect(&self) -> Result<Link, Failure> {
        // This attempt uses one destination throughout, and its status says which.
        self.reconfigured.store(false, Ordering::SeqCst);
        let dest = self.destination();
        *self.connecting.lock() = Some(dest.clone());
        match &dest.tailnet {
            Some(t) => self.connect_tailnet(t).map(Link::Tailnet),
            None => self.connect_ssh(&dest).map(Link::Ssh),
        }
    }

    /// Opens one connection over the tailnet to check the daemon there, then relays the local
    /// socket to it.
    fn connect_tailnet(&self, tailnet: &str) -> Result<Relay, Failure> {
        let name = self.remote.lock().name.clone();
        let target = thurm_config::parse_remote_tailnet(tailnet).map_err(Failure::Attention)?;
        crate::ssh::prepare_dir().map_err(|e| Failure::Attention(e.to_string()))?;
        let dial_socket = thurm_config::tailnet_dial_socket_path();
        let opened = match tn::open(&target, &dial_socket, thurm_tailnet_client::CONNECT_TIMEOUT) {
            Ok(o) => o,
            Err(e) => return Err(self.tailnet_failure(e)),
        };
        let tn::Opened {
            stream,
            session,
            via,
            ..
        } = opened;
        let pinged = hello_stream(stream, Duration::from_secs(10), true);
        drop(session);
        let (version, build, daemon_id) = match pinged {
            Ok(h) => (h.version, h.build, h.daemon_id),
            Err(PingError::Protocol(v)) => (v, String::new(), None),
            Err(PingError::Unreachable(e)) => {
                return Err(Failure::Transient(format!(
                    "the daemon on {name} does not answer over the tailnet: {e}"
                )));
            }
        };
        if version != PROTOCOL_VERSION || build.is_empty() {
            return Err(Failure::Upgrade(format!(
                "the daemon on {name} speaks protocol {version}, this app {PROTOCOL_VERSION}; \
                 installing this build there needs ssh (`thurm remote install {name}`)"
            )));
        }
        let local = self.local_socket();
        let _ = std::fs::remove_file(&local);
        let listener = UnixListener::bind(&local)
            .map_err(|e| Failure::Attention(format!("{}: {e}", local.display())))?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| Failure::Attention(format!("{}: {e}", local.display())))?;
        }
        let relay = Relay::start(listener, target, dial_socket, &name)
            .map_err(|e| Failure::Attention(format!("starting the relay: {e}")))?;
        let upgrade_available = !crate::install::same_build(thurm_proto::BUILD, &build);
        self.set(|s| {
            s.tunnel_pid = None;
            s.phase = Phase::Connected;
            s.settings = self.connected_settings();
            s.message = None;
            s.retry_at = None;
            s.remote_build = Some(build);
            s.remote_protocol = Some(version);
            s.upgrade_available = upgrade_available;
            s.via = Some(via);
            s.daemon_id = daemon_id;
        });
        Ok(relay)
    }

    /// What a failed tailnet connection means for the host, the first one or a later one. A
    /// host listener that answers for a daemon that is down gets the daemon started over ssh.
    fn tailnet_failure(&self, e: OpenError) -> Failure {
        let name = self.remote.lock().name.clone();
        match e {
            OpenError::Connect(ConnectError::DaemonUnavailable) => {
                match self.start_daemon_over_ssh() {
                    Ok(()) => Failure::Restarted(format!(
                        "the daemon on {name} wasn't running; started it over ssh"
                    )),
                    Err(e) => Failure::Transient(format!(
                        "{name} answers over the tailnet, but its daemon doesn't, and starting it \
                         over ssh failed: {e}"
                    )),
                }
            }
            e => open_failure(&name, e),
        }
    }

    /// Shows `f` in the host's status. Returns whether to try again right away.
    fn report(&self, f: Failure) -> bool {
        let restarted = matches!(f, Failure::Restarted(_));
        let (phase, message) = match f {
            Failure::Attention(m) => (Phase::NeedsAttention, m),
            Failure::Transient(m) | Failure::Restarted(m) => (Phase::Reconnecting, m),
            Failure::NotInstalled(m) => (Phase::NotInstalled, m),
            Failure::Upgrade(m) => (Phase::UpgradeNeeded, m),
        };
        self.set(|s| {
            s.phase = phase;
            s.message = Some(message);
        });
        restarted
    }

    /// Starts the host's daemon over ssh, for a tailnet host whose listener answers for it.
    fn start_daemon_over_ssh(&self) -> Result<(), String> {
        // The host of the connection being made, not one the settings were changed to since.
        let dest = self
            .connecting
            .lock()
            .clone()
            .unwrap_or_else(|| self.destination());
        let name = self.remote.lock().name.clone();
        let (ssh, configured) = (dest.ssh, dest.socket);
        let ssh = ssh.ok_or_else(|| crate::no_ssh_target(&name))?;
        let host = probe(&ssh).map_err(|e| e.to_string())?;
        let socket = configured
            .or(host.info.map(|i| i.socket))
            .ok_or("the thurm there is too old to say where its daemon listens")?;
        start_daemon(&ssh, &socket).map_err(|e| e.to_string())
    }

    fn connect_ssh(&self, dest: &Destination) -> Result<Tunnel, Failure> {
        let Some(ssh) = dest.ssh.clone() else {
            return Err(Failure::Attention(crate::no_ssh_target(
                &self.remote.lock().name,
            )));
        };
        let configured_socket = dest.socket.clone();
        crate::ssh::prepare_dir().map_err(|e| Failure::Attention(e.to_string()))?;
        let effective = ssh.effective_config()?;
        crate::ssh::check_forwards(&effective).map_err(Failure::Attention)?;
        let host: HostInfo = probe(&ssh)?;
        self.set(|s| {
            s.os = Some(host.os.clone());
            s.arch = Some(host.arch.clone());
            s.linger = host.linger.clone();
        });
        if host.thurm.is_none() {
            return Err(Failure::NotInstalled(format!(
                "Thurm is not installed on {} ({} {})",
                ssh.target, host.os, host.arch
            )));
        }
        let remote_socket = match (&configured_socket, &host.info) {
            (Some(s), _) => s.clone(),
            (None, Some(info)) => info.socket.clone(),
            (None, None) => {
                return Err(Failure::Upgrade(format!(
                    "the thurm on {} predates remote workspaces; install this build",
                    ssh.target
                )));
            }
        };
        if let Some(info) = &host.info {
            self.set(|s| {
                s.remote_build = Some(info.build.clone());
                s.remote_protocol = Some(info.protocol);
            });
        }
        start_daemon(&ssh, &remote_socket)?;

        let local = self.local_socket();
        let _ = std::fs::remove_file(&local);
        let mut cmd = ssh.tunnel_command(&local, &remote_socket);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| Failure::Attention(format!("cannot run ssh: {e}")))?;
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut pipe) = child.stderr.take() {
            let sink = stderr.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = pipe.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut s = sink.lock();
                    s.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if s.len() > 16 * 1024 {
                        let cut = s.len() - 8 * 1024;
                        let cut = (cut..s.len()).find(|&i| s.is_char_boundary(i)).unwrap_or(0);
                        s.drain(..cut);
                    }
                }
            });
        }
        let mut tunnel = Tunnel { child, stderr };
        let (version, build, daemon_id) = self.await_tunnel(&mut tunnel, &local)?;
        let daemon_id = daemon_id.or(host.info.as_ref().and_then(|i| i.daemon_id.clone()));
        if version != PROTOCOL_VERSION {
            return Err(Failure::Upgrade(format!(
                "the daemon on {} speaks protocol {version}, this app {PROTOCOL_VERSION}",
                ssh.target
            )));
        }
        if build.is_empty() {
            return Err(Failure::Upgrade(format!(
                "the daemon on {} is an older build this app cannot talk to",
                ssh.target
            )));
        }
        let upgrade_available = !crate::install::same_build(thurm_proto::BUILD, &build);
        let pid = tunnel.child.id();
        self.set(|s| {
            s.tunnel_pid = Some(pid);
            s.phase = Phase::Connected;
            s.settings = self.connected_settings();
            s.message = None;
            s.retry_at = None;
            s.remote_build = Some(build);
            s.remote_protocol = Some(version);
            s.upgrade_available = upgrade_available;
            s.daemon_id = daemon_id;
        });
        Ok(tunnel)
    }

    /// Waits for the forward to answer. Returns the daemon's protocol, build and identifier.
    fn await_tunnel(
        &self,
        t: &mut Tunnel,
        local: &Path,
    ) -> Result<(u32, String, Option<String>), Failure> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if self.stopped() {
                return Err(Failure::Transient("stopped".into()));
            }
            if let Some(code) = t.exited() {
                // Let the reader thread collect ssh's last words.
                std::thread::sleep(Duration::from_millis(50));
                let err = t.stderr();
                return Err(match code {
                    Some(255) | None => crate::ssh::classify(&err).into(),
                    Some(code) => Failure::Transient(format!("ssh exited ({code}): {err}")),
                });
            }
            if local.exists() {
                match identify(local, Duration::from_secs(5)) {
                    Ok(h) => return Ok((h.version, h.build, h.daemon_id)),
                    Err(PingError::Protocol(v)) => return Ok((v, String::new(), None)),
                    Err(PingError::Unreachable(e)) if Instant::now() > deadline => {
                        return Err(Failure::Transient(format!(
                            "the tunnel is up but the daemon does not answer: {e} (an ssh server \
                             that cannot forward Unix sockets looks like this; `thurm remote \
                             doctor {}` checks)",
                            self.remote.lock().name
                        )));
                    }
                    Err(_) => {}
                }
            }
            if Instant::now() > deadline {
                return Err(Failure::Transient("timed out setting up the tunnel".into()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Watches a connected tailnet relay until a restart or a failed connection finds the
    /// host gone, or stop. Returns why it ended, or a failure classified like a first
    /// connection's (the host refused this Mac, its daemon went down).
    fn hold_relay(&self, relay: Relay) -> Result<String, Failure> {
        let local = self.local_socket();
        loop {
            let restart = self.wait(Some(Duration::from_millis(500)));
            if self.stopped() {
                return Ok("stopped".into());
            }
            if !self.remote.lock().enabled {
                return Ok("disabled".into());
            }
            if self.reconfigured.load(Ordering::SeqCst) {
                return Ok("the host's settings changed".into());
            }
            if let Some(via) = relay.shared.route.lock().take()
                && self.status.lock().via != Some(via)
            {
                self.set(|s| s.via = Some(via));
            }
            let failed = relay.shared.failure.lock().take();
            if !restart && failed.is_none() {
                continue;
            }
            // One connection failing may be a blip: the host is gone once a fresh one fails.
            match ping(&local, PROBE_TIMEOUT) {
                Ok((_, build)) => self.note_build(build),
                Err(PingError::Protocol(_)) => {
                    return Ok("the daemon there now speaks another protocol".into());
                }
                Err(e) => {
                    // The fresh connection's own failure says best what happened.
                    let latest = relay.shared.failure.lock().take().or(failed);
                    return match latest {
                        Some(RelayFailure::Open(e)) => Err(self.tailnet_failure(e)),
                        Some(RelayFailure::Local(m)) => Ok(m),
                        None => Ok(format!("the connection stopped answering ({e:?})")),
                    };
                }
            }
        }
    }

    /// Still up, though the daemon may have been replaced in place (an upgrade): say so again
    /// with its build, so a client whose connection dropped with the old daemon connects again.
    fn note_build(&self, build: String) {
        let upgrade_available = !crate::install::same_build(thurm_proto::BUILD, &build);
        self.set(|s| {
            s.remote_build = Some(build);
            s.upgrade_available = upgrade_available;
        });
    }

    /// Watches a connected tunnel until ssh exits, a restart finds it dead, or stop.
    /// Returns why it ended.
    fn hold(&self, mut tunnel: Tunnel) -> String {
        let local = self.local_socket();
        loop {
            if let Ok(Some(status)) = tunnel.child.try_wait() {
                let err = tunnel.stderr();
                return if err.is_empty() {
                    format!("ssh exited ({status})")
                } else {
                    last_line(&err)
                };
            }
            let restart = self.wait(Some(Duration::from_millis(500)));
            if self.stopped() {
                return "stopped".into();
            }
            if !self.remote.lock().enabled {
                return "disabled".into();
            }
            if self.reconfigured.load(Ordering::SeqCst) {
                return "the host's settings changed".into();
            }
            if restart {
                match ping(&local, PROBE_TIMEOUT) {
                    Ok((_, build)) => self.note_build(build),
                    Err(PingError::Protocol(_)) => {
                        return "the daemon there now speaks another protocol".into();
                    }
                    Err(_) => return "the connection stopped answering".into(),
                }
            }
        }
    }
}

/// What a failed tailnet connection means for the host's phase.
fn open_failure(name: &str, e: OpenError) -> Failure {
    match e {
        OpenError::Connect(ConnectError::Unreachable(m)) => {
            Failure::Transient(format!("{name} does not answer over the tailnet: {m}"))
        }
        OpenError::Connect(ConnectError::Forbidden(m)) => Failure::Attention(format!(
            "{name} does not let this Mac in over the tailnet: {m}"
        )),
        OpenError::Connect(ConnectError::DaemonUnavailable) => Failure::Transient(format!(
            "{name} answers over the tailnet, but its daemon doesn't"
        )),
        e => Failure::Attention(e.to_string()),
    }
}

fn last_line(s: &str) -> String {
    s.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(s)
        .trim()
        .to_owned()
}

/// The app that owned `name`'s tunnel went away without closing it (killed, crashed): its
/// `ssh -N` would keep a connection open forever. Stops it, when it is still that tunnel.
fn reap_stale_tunnel(name: &str) {
    let Ok(text) = std::fs::read_to_string(thurm_config::remote_state_path(name)) else {
        return;
    };
    let Ok(old) = serde_json::from_str::<Status>(&text) else {
        return;
    };
    let alive = |pid: u32| unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
    let Some(pid) = old.tunnel_pid else { return };
    if old.owner_pid == std::process::id() || alive(old.owner_pid) || !alive(pid) {
        return;
    }
    // Only an ssh forwarding this tunnel's socket (the pid may have been reused).
    let args = std::process::Command::new("ps")
        .args(["-o", "args=", "-p", &pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    if is_stale_tunnel(&args, &old.socket) {
        log::info!("stopping the tunnel ssh (pid {pid}) left by a previous Thurm");
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    }
}

fn is_stale_tunnel(args: &str, socket: &str) -> bool {
    let first = args.split_whitespace().next().unwrap_or("");
    (first == "ssh" || first.ends_with("/ssh"))
        && args.contains(" -N ")
        && args.contains(&format!("-L {socket}:"))
}

fn write_state_file(s: &Status) {
    let path = thurm_config::remote_state_path(&s.name);
    if let Ok(json) = serde_json::to_string(s) {
        let tmp = path.with_extension(format!("state.tmp{}", std::process::id()));
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/tailnet_fakes.rs"]
#[allow(dead_code)]
mod fakes;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_destination_never_pairs_new_settings_with_the_old_target() {
        // Turned off: the supervisor makes no connection, and only the settings move.
        let remote = |host: &str| RemoteConfig {
            name: "flip".into(),
            host: host.into(),
            socket: None,
            enabled: false,
            clipboard_read: Default::default(),
            tailnet: None,
            forward_links: true,
            daemon_id: None,
            icon: None,
        };
        let sup = Supervisor::start(
            remote("me@one"),
            Some(Ssh::new("me@one").unwrap()),
            false,
            |_| {},
        );
        let inner = sup.inner.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let (inner, stop) = (inner.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut seen = 0u64;
                while !stop.load(Ordering::Acquire) {
                    let d = inner.destination();
                    // Even settings numbers are "one", odd ones "two" (each update flips).
                    let want = if d.settings % 2 == 0 {
                        "me@one"
                    } else {
                        "me@two"
                    };
                    let target = d.ssh.map(|s| s.target).unwrap_or_default();
                    assert_eq!(target, want, "settings {} with {target}", d.settings);
                    seen += 1;
                }
                seen
            })
        };
        for i in 0..20_000 {
            let host = if i % 2 == 0 { "me@two" } else { "me@one" };
            sup.update(remote(host)).unwrap();
        }
        stop.store(true, Ordering::Release);
        assert!(reader.join().unwrap() > 0);
        assert_eq!(sup.settings(), 20_000);
    }

    #[test]
    fn a_moved_host_forgets_the_old_daemon() {
        use thurm_config::ClipboardRead;
        let remote = |host: &str, clipboard_read: ClipboardRead| RemoteConfig {
            name: "moved".into(),
            host: host.into(),
            socket: None,
            enabled: false,
            clipboard_read,
            tailnet: None,
            forward_links: true,
            daemon_id: None,
            icon: None,
        };
        let sup = Supervisor::start(
            remote("me@one", ClipboardRead::Ask),
            Some(Ssh::new("me@one").unwrap()),
            false,
            |_| {},
        );
        sup.inner.status.lock().daemon_id = Some("aaaa".into());
        // Another setting: still the same daemon.
        sup.update(remote("me@one", ClipboardRead::Always)).unwrap();
        assert_eq!(sup.status().daemon_id.as_deref(), Some("aaaa"));
        // Another destination: not known until it connects.
        sup.update(remote("me@two", ClipboardRead::Always)).unwrap();
        assert_eq!(sup.status().daemon_id, None);
    }

    /// A scratch directory short enough for socket paths.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("thr{}{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn stopping_closes_a_client_still_dialing() {
        let dir = scratch("stall");
        // A dial socket that takes the request and never answers.
        let dial = dir.join("d.sock");
        let ln = UnixListener::bind(&dial).unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for c in ln.incoming().flatten() {
                held.push(c);
            }
        });
        let local = dir.join("l.sock");
        let target = thurm_config::parse_remote_tailnet("ws://127.0.0.1:1").unwrap();
        let relay = Relay::start(UnixListener::bind(&local).unwrap(), target, dial, "t").unwrap();
        let mut client = UnixStream::connect(&local).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // Accepted and registered before its dial finishes.
        let deadline = Instant::now() + Duration::from_secs(5);
        while relay.shared.conns.lock().is_empty() {
            assert!(Instant::now() < deadline, "never accepted");
            std::thread::sleep(Duration::from_millis(10));
        }
        let started = Instant::now();
        drop(relay);
        let mut buf = [0u8; 1];
        assert_eq!(client.read(&mut buf).unwrap(), 0);
        // Closed by the stop, not by the dial's own timeout.
        assert!(started.elapsed() < thurm_tailnet_client::CONNECT_TIMEOUT);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_connection_reports_its_route() {
        let dir = scratch("route");
        fakes::daemon(&dir.join("daemon.sock"));
        let (port, _stop) = fakes::gateway(dir.join("daemon.sock"), None);
        fakes::dial_socket(&dir.join("d.sock"));
        let local = dir.join("l.sock");
        let target = thurm_config::parse_remote_tailnet(&format!("ws://127.0.0.1:{port}")).unwrap();
        let relay = Relay::start(
            UnixListener::bind(&local).unwrap(),
            target,
            dir.join("d.sock"),
            "t",
        )
        .unwrap();
        let (version, _) = ping(&local, Duration::from_secs(10)).unwrap();
        assert_eq!(version, PROTOCOL_VERSION);
        assert_eq!(*relay.shared.route.lock(), Some(Via::Node));
        assert!(relay.shared.failure.lock().is_none());
        drop(relay);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backoff_doubles_up_to_two_minutes() {
        let secs: Vec<u64> = (0..10).map(|a| backoff(a).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 4, 8, 16, 32, 64, 120, 120, 120]);
        assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    }

    #[test]
    fn stale_tunnels_recognized() {
        let args = "ssh -F /c -o BatchMode=yes -N -T -L /x/loop.sock:/r.sock devbox";
        assert!(is_stale_tunnel(args, "/x/loop.sock"));
        assert!(!is_stale_tunnel(args, "/x/other.sock"));
        assert!(!is_stale_tunnel("vim -N -L /x/loop.sock:", "/x/loop.sock"));
        assert!(!is_stale_tunnel("", "/x/loop.sock"));
    }

    #[test]
    fn status_json_shape() {
        let r = RemoteConfig {
            name: "devbox".into(),
            host: "devbox".into(),
            socket: None,
            enabled: true,
            clipboard_read: Default::default(),
            tailnet: None,
            forward_links: true,
            daemon_id: None,
            icon: None,
        };
        let s = Status::new(&r);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""phase":"connecting""#));
        assert_eq!(serde_json::from_str::<Status>(&json).unwrap(), s);
        assert_eq!(Phase::NeedsAttention.label(), "needs attention");
    }

    #[test]
    fn drop_never_loses_stop_wakeup() {
        let disabled_remote = |name: &str| RemoteConfig {
            name: name.into(),
            host: "me@nowhere".into(),
            socket: None,
            enabled: false,
            clipboard_read: Default::default(),
            tailnet: None,
            forward_links: true,
            daemon_id: None,
            icon: None,
        };

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            // (a) Spawn and immediately drop 200 disabled supervisors in a tight loop.
            for _ in 0..200 {
                let sup = Supervisor::start(
                    disabled_remote("drop-wakeup-test-immediate"),
                    None,
                    false,
                    |_| {},
                );
                drop(sup);
            }

            // (b) Drop immediately on the `Phase::Disabled` notification (fired right before
            // `Inner::wait(None)`) to target the race window between `set(Disabled)` and `cond.wait`.
            for _ in 0..200 {
                let (disabled_tx, disabled_rx) = std::sync::mpsc::channel();
                let disabled_tx = Mutex::new(Some(disabled_tx));
                let sup = Supervisor::start(
                    disabled_remote("drop-wakeup-test-disabled"),
                    None,
                    false,
                    move |s| {
                        if s.phase == Phase::Disabled {
                            let tx = disabled_tx.lock().take();
                            if let Some(tx) = tx {
                                let _ = tx.send(());
                            }
                        }
                    },
                );
                disabled_rx.recv().expect("disabled signal");
                drop(sup);
            }

            let _ = done_tx.send(());
        });

        match done_rx.recv_timeout(Duration::from_secs(15)) {
            Ok(()) => worker.join().unwrap(),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                worker.join().unwrap();
                panic!("stress worker exited without completing");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("Supervisor::drop deadlocked (lost wakeup) within 15s");
            }
        }
    }
}
