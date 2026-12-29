//! Forwards: a remote host's TCP port opened on this Mac's loopback. Each connection to the
//! local port becomes a byte stream through the host's daemon ([`thurm_proto::stream`]), which
//! dials the port on the host's own loopback. The Mac only ever dials out to the host; a forward
//! listens on `127.0.0.1` only.
//!
//! A forward is opened by the user (a `localhost` link, a picked port, `thurm remote forward`),
//! never because a port appeared. It closes when the user closes it, when its host is removed
//! or disabled, or when the host's complete port lists have lacked its port for
//! [`GONE_GRACE`] and no connection is open. A forward to a port no pane ever listed (a
//! container, a system service) closes only by hand.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use thurm_client::proto::stream::Loopback;
use thurm_client::stream::{StreamOpener, UnixSocketOpener};
use thurm_client::{Client, ClientError, ConnectOptions};
use thurm_proto::{PaneId, PortEntry, PortEntryV2};

/// How long a forward outlives its port's disappearance from every complete list.
pub const GONE_GRACE: Duration = Duration::from_secs(30);

/// How long a temporary sign-in forward outlives its port disappearing from complete lists
/// (or refusing follow-up connections after serving a callback).
pub const TEMP_GONE_GRACE: Duration = Duration::from_secs(3);

/// How long a temporary sign-in forward stays open with no active connections after serving
/// a callback connection (covers short-lived callback servers that exit before port polling).
pub const TEMP_IDLE_AFTER_SERVE: Duration = Duration::from_secs(15);

/// Maximum lifetime of a temporary sign-in forward before it stops admitting new connections
/// and expires (so abandoned logins never linger forever).
pub const TEMP_TTL: Duration = Duration::from_secs(10 * 60);

/// Bounded drain window for already-open connections once a temporary sign-in forward reaches
/// [`TEMP_TTL`], after which it force-closes even if an inactive TCP peer stays connected.
pub const TEMP_EXPIRE_DRAIN: Duration = Duration::from_secs(5);

/// How long changes in the number of connections are gathered before they are told
/// ([`Forwards::on_connections`]): a page that loads opens and closes several at once.
pub const CONNECTIONS_TICK: Duration = Duration::from_millis(500);

/// The most connections one forward carries at once; more are closed as they arrive.
pub const MAX_CONNECTIONS: usize = 64;

/// Whether `r` may have forwards: a host that is turned off or uses `mode = "direct"` has none.
pub fn forwardable(r: &thurm_config::RemoteConfig) -> Result<(), String> {
    if !r.enabled {
        return Err(format!(
            "{} is turned off (enabled = false in its [[remote]])",
            r.name
        ));
    }
    if r.mode == thurm_config::RemoteMode::Direct {
        return Err(format!(
            "{} uses mode = \"direct\" (no thurmd daemon for port forwarding)",
            r.name
        ));
    }
    Ok(())
}

/// An open forward.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Forward {
    pub id: u64,
    /// The `[[remote]]` name.
    pub host: String,
    pub remote_port: u16,
    /// The host's loopback address it connects to: `V6` when opened for a link to `[::1]`,
    /// `V4` for one to `127.0.0.1`, else `Any` (`127.0.0.1`, then `[::1]`). A link to one
    /// address never reuses the forward of another.
    #[serde(default, skip_serializing_if = "Loopback::is_any")]
    pub at: Loopback,
    /// The port on this Mac's `127.0.0.1`.
    pub local: u16,
    /// Which local loopback families this forward currently listens on: `Any` (both `127.0.0.1`
    /// and `[::1]`), `V4` (`127.0.0.1` only), or `V6` (`[::1]` only).
    #[serde(default, skip_serializing_if = "Loopback::is_any")]
    pub local_at: Loopback,
    /// True when `local_at == Loopback::V4` only because IPv6 loopback (`[::1]`) is unavailable
    /// on this client, so `localhost` resolves to `127.0.0.1` and explicit `localhost` URLs
    /// (such as `https://localhost:8443/` with a `localhost` TLS cert) remain reachable under
    /// that hostname.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_v6_unavailable: bool,
    /// The link it was last opened for (`https://localhost:8443/app`), to open it again as such.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

impl Forward {
    /// Whether this forward listens locally on `127.0.0.1`.
    pub fn listens_v4(&self) -> bool {
        matches!(self.local_at, Loopback::Any | Loopback::V4)
    }

    /// Whether this forward listens locally on `[::1]`.
    pub fn listens_v6(&self) -> bool {
        matches!(self.local_at, Loopback::Any | Loopback::V6)
    }

    /// The local URL this forward opens at: `url` (or `self.link`) rewritten to match the bound
    /// local listener families, else its root over `http` on a bound local loopback address.
    ///
    /// When an ordinary forward listens on `127.0.0.1` alone because IPv6 loopback (`[::1]`) is
    /// unavailable on this client (`local_v6_unavailable`), an explicitly supplied `localhost`
    /// URL keeps the `localhost` hostname while IPv6 literals still rewrite to `127.0.0.1`.
    pub fn local_url(&self, url: Option<&str>) -> String {
        let rewrite_at = if self.local_at == Loopback::V4 && self.local_v6_unavailable {
            Loopback::Any
        } else {
            self.local_at
        };
        url.or(self.link.as_deref())
            .and_then(|u| rewrite_for(u, self.local, rewrite_at))
            .unwrap_or_else(|| match self.local_at {
                Loopback::V6 => format!("http://[::1]:{}/", self.local),
                Loopback::V4 => format!("http://127.0.0.1:{}/", self.local),
                Loopback::Any => format!("http://localhost:{}/", self.local),
            })
    }
}

fn local_loopback(bound_v4: bool, bound_v6: bool) -> Loopback {
    match (bound_v4, bound_v6) {
        (true, true) => Loopback::Any,
        (true, false) => Loopback::V4,
        (false, true) => Loopback::V6,
        (false, false) => unreachable!("a live forward always binds at least one local loopback"),
    }
}

/// What changed, for whoever shows forwards.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "change")]
pub enum Change {
    Opened {
        forward: Forward,
    },
    /// Opened again, for another link ([`Forward::link`]).
    Linked {
        forward: Forward,
    },
    /// `why`: `closed` (by the user), `host` (removed or disabled), `gone` (the port went away),
    /// or `expired` (temporary sign-in forward reached its idle TTL).
    Closed {
        forward: Forward,
        why: String,
    },
}

/// A port some pane of a host listens on, as the host last said.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct KnownPort {
    pub pane: PaneId,
    #[serde(flatten)]
    pub entry: PortEntry,
}

type OnChange = Arc<dyn Fn(Change) + Send + Sync>;
type OnConnections = Arc<dyn Fn() + Send + Sync>;
type Live = Arc<(Mutex<usize>, parking_lot::Condvar)>;

/// What a forward's accept loops share with it: [`Entry`]'s `stop`, `active`, `conns`, `live`.
struct Shared {
    stop: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
    conns: Conns,
    live: Live,
    loops: Loops,
}
type Conns = Arc<Mutex<HashMap<u64, Conn>>>;
/// One accept loop, of `127.0.0.1` (the first of [`Loops`]) or `[::1]`.
#[derive(Default)]
struct Loop {
    /// Set to end this loop and not the forward's other one.
    retired: AtomicBool,
    ended: AtomicBool,
    /// How often it looked and no connection waited.
    idle: std::sync::atomic::AtomicU64,
    /// Checks that it still runs ([`still_listens`]), by the address each connects from. The loop
    /// answers such a connection here instead of carrying it. The lock is held while connecting,
    /// so the loop never sees the connection before it is listed.
    probes: Mutex<HashMap<std::net::SocketAddr, std::sync::mpsc::Sender<()>>>,
}
type Loops = [Arc<Loop>; 2];

/// A connection a forward carries: the local socket, and once dialled, the socket of its stream
/// to the daemon. Closing the forward shuts both, so neither direction outlives it.
struct Conn {
    local: TcpStream,
    stream: Option<std::os::unix::net::UnixStream>,
}
#[cfg(test)]
type Hook = Box<dyn Fn() + Send>;
type SocketFor = Arc<dyn Fn(&str) -> PathBuf + Send + Sync>;

/// Lifecycle state for a temporary OAuth sign-in callback forward.
struct TempState {
    /// Upper bound on how long the temporary forward admits new connections.
    expires_at: Instant,
    /// When the most recent successfully dialled connection completed.
    served_at: Option<Instant>,
    /// When a post-serve dial was first refused (`ConnectionRefused`) in this sign-in attempt,
    /// proving the target loopback listener stopped accepting traffic even if an ambiguous
    /// wildcard (`::` without `v6_only`) remains in port reports. Tracked independently from
    /// inventory-based `missing_since` and cleared if a subsequent connection succeeds or a
    /// definite matching listener is reported.
    refused_since: Option<Instant>,
    /// Monotonic sign-in attempt generation; prevents stale connections from an earlier attempt
    /// from mutating lifecycle state after a retried sign-in refreshes the forward.
    attempt_gen: u64,
    /// Set once `expires_at` is reached while connections are still active; stops admitting new
    /// connections immediately during the bounded drain window.
    draining: bool,
}

struct Entry {
    forward: Forward,
    stop: Arc<AtomicBool>,
    /// Connections being carried now.
    active: Arc<AtomicUsize>,
    /// Those connections' local sockets, shut down when the forward closes.
    conns: Conns,
    /// Its accept loops still running, each holding a listening socket: closing waits for none.
    live: Live,
    loops: Loops,
    /// Held while its listeners are checked and bound again.
    reviving: Arc<Mutex<()>>,
    /// The port was in one of the host's lists at some point: it may close on its own.
    listed: bool,
    /// Since when every complete list of the host has lacked the port.
    missing_since: Option<Instant>,
    /// Present only for temporary sign-in forwards opened automatically for OAuth callbacks.
    temporary: Option<TempState>,
}

/// How confidently a host's reported port inventory matches a forward's `(port, at)` target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PortMatch {
    /// No listener can serve this `(port, at)` target (including known `IPV6_V6ONLY` `::` for `V4`).
    None,
    /// Only an IPv6 wildcard (`::`) with unknown `v6_only` exists for a `V4` target: cannot prove
    /// an IPv4 listener exists, so it never marks a forward definitely listed and cannot keep a
    /// previously definite IPv4 listener alive once that listener exits.
    AmbiguousWildcard,
    /// A listener is known (or, for empty/`*`/unknown addresses without an IP, conservatively
    /// assumed) to accept this `(port, at)` target.
    Definite,
}

#[derive(Default)]
struct HostPorts {
    /// Each pane's latest list, and whether it was complete.
    panes: BTreeMap<PaneId, (Vec<PortEntryV2>, bool)>,
}

impl HostPorts {
    fn lists(&self, port: u16) -> bool {
        self.panes
            .values()
            .any(|(ports, _)| ports.iter().any(|p| p.port == port))
    }

    /// Family-aware port lookup: for temporary V4/V6 forwards, classifies listeners by whether
    /// their reported `address` and optional `v6_only` flag definitely accept that loopback
    /// family, are an unverified IPv6 wildcard (`::` without `v6_only` for V4), or definitely do
    /// not match (including known `IPV6_V6ONLY` `::` for V4). Ordinary and `Loopback::Any`
    /// forwards keep number-only matching.
    fn match_for(&self, port: u16, at: Loopback, temporary: bool) -> PortMatch {
        if !temporary || at.is_any() {
            return if self.lists(port) {
                PortMatch::Definite
            } else {
                PortMatch::None
            };
        }
        let mut best = PortMatch::None;
        for (ports, _) in self.panes.values() {
            for p in ports.iter().filter(|p| p.port == port) {
                let m = entry_matches_loopback(p, at);
                if m > best {
                    best = m;
                    if best == PortMatch::Definite {
                        return PortMatch::Definite;
                    }
                }
            }
        }
        best
    }

    fn lists_for(&self, port: u16, at: Loopback, temporary: bool) -> bool {
        self.match_for(port, at, temporary) == PortMatch::Definite
    }

    fn all_complete(&self) -> bool {
        self.panes.values().all(|(_, complete)| *complete)
    }
}

/// Classifies whether a `PortEntryV2` can accept connections to loopback family `at` (`V4` or `V6`).
/// Known `IPV6_V6ONLY` wildcards (`::` with `v6_only == Some(true)`) are excluded from `V4`;
/// known dual-stack wildcards (`::` with `v6_only == Some(false)`) match `V4` definitely;
/// wildcards without `v6_only` metadata (`::` with `v6_only == None`) return `AmbiguousWildcard`
/// for `V4` so older daemons stay conservative before a callback is served while still releasing
/// the forward via disappearance (when a definite IPv4 listener exits) or the post-serve lifecycle.
fn entry_matches_loopback(entry: &PortEntryV2, at: Loopback) -> PortMatch {
    let raw = entry.address.trim();
    if raw.is_empty() || raw == "*" || raw.eq_ignore_ascii_case("localhost") {
        return PortMatch::Definite;
    }
    let unbracketed = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    let ip_str = unbracketed.split('%').next().unwrap_or(unbracketed);
    let Ok(ip) = ip_str.parse::<std::net::IpAddr>() else {
        return PortMatch::Definite;
    };
    match at {
        Loopback::Any => PortMatch::Definite,
        Loopback::V4 => match ip {
            std::net::IpAddr::V4(v4) => {
                if v4 == std::net::Ipv4Addr::LOCALHOST || v4.is_unspecified() {
                    PortMatch::Definite
                } else {
                    PortMatch::None
                }
            }
            std::net::IpAddr::V6(v6) => {
                if v6.is_unspecified() {
                    match entry.v6_only {
                        Some(true) => PortMatch::None,
                        Some(false) => PortMatch::Definite,
                        None => PortMatch::AmbiguousWildcard,
                    }
                } else if v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4 == std::net::Ipv4Addr::LOCALHOST || v4.is_unspecified())
                {
                    PortMatch::Definite
                } else {
                    PortMatch::None
                }
            }
        },
        Loopback::V6 => match ip {
            std::net::IpAddr::V6(v6) => {
                if v6 == std::net::Ipv6Addr::LOCALHOST || v6.is_unspecified() {
                    PortMatch::Definite
                } else {
                    PortMatch::None
                }
            }
            std::net::IpAddr::V4(_) => PortMatch::None,
        },
    }
}

/// Connection and secondary-stream opener for a host's daemon.
#[derive(Clone)]
pub struct Endpoint {
    pub client: Arc<Client>,
    pub opener: Arc<dyn StreamOpener>,
    pub epoch: u64,
}

/// Resolves the control [`Client`] and secondary [`StreamOpener`] for a forwarded host.
pub trait EndpointProvider: Send + Sync + 'static {
    fn control(&self, host: &str, fresh: bool, since: u64) -> Result<Endpoint, ClientError>;

    fn connected(&self, host: &str) -> bool {
        let _ = host;
        false
    }

    fn invalidate(&self, host: &str) {
        let _ = host;
    }

    fn retain_hosts(&self, hosts: &[&str]) {
        let _ = hosts;
    }

    /// Synchronously executes `commit` while holding any registration mutex, only if `host`'s
    /// currently attached live endpoint still matches `expected_epoch`. Returns `true` when
    /// `commit` ran and `false` otherwise.
    fn with_epoch_locked(&self, _host: &str, _expected_epoch: u64, _commit: &mut dyn FnMut()) -> bool {
        false
    }
}

/// Default [`EndpointProvider`] dialing a host's local Unix domain socket.
pub struct UnixEndpointProvider {
    socket_for: SocketFor,
    controls: Mutex<HashMap<String, Arc<Client>>>,
    generations: Mutex<HashMap<String, u64>>,
}

impl UnixEndpointProvider {
    pub fn new(socket_for: impl Fn(&str) -> PathBuf + Send + Sync + 'static) -> Self {
        Self {
            socket_for: Arc::new(socket_for),
            controls: Default::default(),
            generations: Default::default(),
        }
    }
}

impl EndpointProvider for UnixEndpointProvider {
    fn control(&self, host: &str, fresh: bool, since: u64) -> Result<Endpoint, ClientError> {
        let socket = (self.socket_for)(host);
        let generation = {
            let gens = self.generations.lock();
            let controls = self.controls.lock();
            if !fresh
                && let Some(c) = controls.get(host)
                && c.is_alive()
            {
                return Ok(Endpoint {
                    client: c.clone(),
                    opener: Arc::new(UnixSocketOpener(socket)),
                    epoch: since,
                });
            }
            gens.get(host).copied().unwrap_or(0)
        };
        let c = Client::connect(
            ConnectOptions {
                socket: socket.clone(),
                spawn_daemon: None,
                client_name: "thurm-forward",
                ui: false,
            },
            |_| {},
            || {},
        )?;
        let gens = self.generations.lock();
        if gens.get(host).copied().unwrap_or(0) != generation {
            return Err(ClientError::Daemon(format!(
                "{host} was pointed elsewhere while connecting to it"
            )));
        }
        self.controls.lock().insert(host.to_owned(), c.clone());
        Ok(Endpoint {
            client: c,
            opener: Arc::new(UnixSocketOpener(socket)),
            epoch: since,
        })
    }

    fn connected(&self, host: &str) -> bool {
        self.controls.lock().contains_key(host)
    }

    fn invalidate(&self, host: &str) {
        let mut gens = self.generations.lock();
        *gens.entry(host.to_owned()).or_default() += 1;
        self.controls.lock().remove(host);
    }

    fn retain_hosts(&self, hosts: &[&str]) {
        let mut gens = self.generations.lock();
        let mut controls = self.controls.lock();
        let dropped: Vec<String> = controls
            .keys()
            .filter(|h| !hosts.contains(&h.as_str()))
            .cloned()
            .collect();
        for h in dropped {
            *gens.entry(h).or_default() += 1;
        }
        controls.retain(|h, _| hosts.contains(&h.as_str()));
    }
}

/// [`EndpointProvider`] backed by explicit `(host, Endpoint)` registrations from an external
/// connection manager (such as mobile client connections).
#[derive(Default)]
pub struct ClientRegistryProvider {
    endpoints: Mutex<HashMap<String, Endpoint>>,
}

impl ClientRegistryProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `endpoint` for `host`, replacing any previous registration.
    pub fn attach(&self, host: &str, endpoint: Endpoint) {
        self.endpoints.lock().insert(host.to_owned(), endpoint);
    }

    /// Registers `endpoint` for `host` unless an endpoint with a strictly newer `epoch` is
    /// already attached.
    pub fn attach_if_newer(&self, host: &str, endpoint: Endpoint) {
        let mut g = self.endpoints.lock();
        if g.get(host).is_some_and(|e| e.epoch > endpoint.epoch) {
            return;
        }
        g.insert(host.to_owned(), endpoint);
    }

    /// Removes `host`'s endpoint only if its `epoch` matches. Returns `true` if removed.
    pub fn detach_if_epoch(&self, host: &str, epoch: u64) -> bool {
        let mut g = self.endpoints.lock();
        if g.get(host).is_some_and(|e| e.epoch == epoch) {
            g.remove(host);
            true
        } else {
            false
        }
    }

    /// Atomically handles a disconnect event for `(host, epoch)`: removes the endpoint and
    /// returns `true` when `epoch` matches (or when no endpoint is attached), and returns `false`
    /// without mutating state when a different `epoch` is currently attached.
    pub fn on_disconnect_epoch(&self, host: &str, epoch: u64) -> bool {
        let mut g = self.endpoints.lock();
        match g.get(host) {
            Some(e) if e.epoch == epoch => {
                g.remove(host);
                true
            }
            Some(_) => false,
            None => true,
        }
    }

    pub fn remove(&self, host: &str) {
        self.endpoints.lock().remove(host);
    }

    pub fn get(&self, host: &str) -> Option<Endpoint> {
        self.endpoints.lock().get(host).cloned()
    }
}

impl EndpointProvider for ClientRegistryProvider {
    fn control(&self, host: &str, _fresh: bool, _since: u64) -> Result<Endpoint, ClientError> {
        let g = self.endpoints.lock();
        match g.get(host) {
            Some(ep) if ep.client.is_alive() => Ok(ep.clone()),
            _ => Err(ClientError::Disconnected),
        }
    }

    fn with_epoch_locked(&self, host: &str, expected_epoch: u64, commit: &mut dyn FnMut()) -> bool {
        let g = self.endpoints.lock();
        if g.get(host)
            .is_some_and(|ep| ep.client.is_alive() && ep.epoch == expected_epoch)
        {
            commit();
            true
        } else {
            false
        }
    }

    fn connected(&self, host: &str) -> bool {
        self.endpoints
            .lock()
            .get(host)
            .is_some_and(|e| e.client.is_alive())
    }

    fn invalidate(&self, host: &str) {
        self.remove(host);
    }

    fn retain_hosts(&self, hosts: &[&str]) {
        self.endpoints
            .lock()
            .retain(|h, _| hosts.contains(&h.as_str()));
    }
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    open: BTreeMap<u64, Entry>,
    hosts: HashMap<String, HostPorts>,
    sweeping: bool,
    /// How many times each host has moved ([`Forwards::host_moved`]).
    epochs: HashMap<String, u64>,
    /// Hosts that moved, and the tunnel settings a connection to their new destination has:
    /// no forward opens for them before such a connection ([`Forwards::host_connected`]).
    /// `u64::MAX` until known ([`Forwards::await_settings`]).
    moving: HashMap<String, u64>,
    /// Of those, the hosts whose tunnel is making its first connection (just added, or every
    /// tunnel restarted), not reconnecting to a new address.
    starting: std::collections::HashSet<String>,
    /// Each host's tunnel (a token per supervisor started), and the newest settings it has
    /// connected with. Reports from a tunnel that has been replaced are not counted.
    tunnels: HashMap<String, (u64, Option<u64>)>,
    next_tunnel: u64,
}

impl Inner {
    fn epoch(&self, host: &str) -> u64 {
        self.epochs.get(host).copied().unwrap_or(0)
    }

    /// Why no forward may open for `host` now, if it may not.
    fn refuses(&self, host: &str, since: u64) -> Option<String> {
        if self.epoch(host) != since {
            return Some(format!(
                "{host} was pointed elsewhere while the forward was opening; open it again"
            ));
        }
        if !self.moving.contains_key(host) {
            return None;
        }
        Some(if self.starting.contains(host) {
            format!("{host} is still connecting; try again once it is connected")
        } else {
            format!("{host} is reconnecting to its new address; try again once it is connected")
        })
    }
}

/// Every forward of this process.
#[derive(Clone)]
pub struct Forwards {
    inner: Arc<Mutex<Inner>>,
    remembered: PathBuf,
    provider: Arc<dyn EndpointProvider>,
    on_change: Arc<Mutex<Option<OnChange>>>,
    on_connections: Arc<Mutex<Option<OnConnections>>>,
    /// A notice to `on_connections` is on its way.
    connections_due: Arc<AtomicBool>,
    grace: Duration,
    temp_grace: Duration,
    temp_idle_after_serve: Duration,
    temp_ttl: Duration,
    temp_expire_drain: Duration,
    max_connections: usize,
    /// Checks made whether a forward still listens (tests).
    #[cfg(test)]
    probed: Arc<AtomicUsize>,
    /// Runs in [`Forwards::sweep`] between finding forwards due and closing them (tests).
    #[cfg(test)]
    before_close: Arc<Mutex<Option<Hook>>>,
    /// Runs in [`Forwards::open_since`] before it looks for a forward to reuse (tests).
    #[cfg(test)]
    before_reuse: Arc<Mutex<Option<Hook>>>,
    /// Runs in [`Forwards::open_impl`] after binding local listeners and right before acquiring
    /// `inner` to commit the forward (tests).
    #[cfg(test)]
    before_commit: Arc<Mutex<Option<Hook>>>,
    /// Runs in [`Forwards::revive`] with the listeners bound again and no loop on them (tests).
    #[cfg(test)]
    before_relisten: Arc<Mutex<Option<Hook>>>,
    /// Closing makes no connection to wake the accept loops, as when it can't be made (tests).
    #[cfg(test)]
    no_wake: Arc<AtomicBool>,
}

/// The most open files [`raise_open_file_limit`] asks for (macOS refuses more than `OPEN_MAX`).
pub const OPEN_FILES: libc::rlim_t = 10_240;

/// Raises this process's soft limit on open files to its hard limit, up to [`OPEN_FILES`]. Each
/// connection a forward carries holds a few descriptors (the local socket, its clones, the
/// stream's), and a Mac app starts with a soft limit of 256: a few busy forwards would
/// otherwise leave the whole app unable to open a file, a terminal or a socket.
pub fn raise_open_file_limit() {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) } != 0 {
        return;
    }
    let want = l.rlim_max.min(OPEN_FILES);
    if l.rlim_cur < want {
        l.rlim_cur = want;
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &l) } != 0 {
            log::info!(
                "cannot raise the open file limit: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

impl Default for Forwards {
    /// Forwards to the hosts' tunnels, remembering local ports in the state directory. The
    /// process's open file limit is raised for them ([`raise_open_file_limit`]).
    fn default() -> Self {
        raise_open_file_limit();
        Forwards::new(
            thurm_config::state_dir().join("forwards.json"),
            thurm_config::remote_socket_path,
        )
    }
}

impl Forwards {
    /// Forwards remembering local ports in `remembered`, reaching host `name`'s daemon at
    /// `socket_for(name)`.
    pub fn new(
        remembered: PathBuf,
        socket_for: impl Fn(&str) -> PathBuf + Send + Sync + 'static,
    ) -> Forwards {
        Self::with_provider(remembered, Arc::new(UnixEndpointProvider::new(socket_for)))
    }

    /// Forwards remembering local ports in `remembered`, reaching each host via `provider`.
    pub fn with_provider(remembered: PathBuf, provider: Arc<dyn EndpointProvider>) -> Forwards {
        Forwards {
            inner: Default::default(),
            remembered,
            provider,
            on_change: Default::default(),
            on_connections: Default::default(),
            connections_due: Default::default(),
            grace: GONE_GRACE,
            temp_grace: TEMP_GONE_GRACE,
            temp_idle_after_serve: TEMP_IDLE_AFTER_SERVE,
            temp_ttl: TEMP_TTL,
            temp_expire_drain: TEMP_EXPIRE_DRAIN,
            max_connections: MAX_CONNECTIONS,
            #[cfg(test)]
            probed: Default::default(),
            #[cfg(test)]
            before_close: Default::default(),
            #[cfg(test)]
            before_reuse: Default::default(),
            #[cfg(test)]
            before_commit: Default::default(),
            #[cfg(test)]
            before_relisten: Default::default(),
            #[cfg(test)]
            no_wake: Default::default(),
        }
    }

    /// Like [`Forwards::new`], carrying at most `n` connections per forward (tests).
    pub fn with_max_connections(mut self, n: usize) -> Forwards {
        self.max_connections = n;
        self
    }

    /// Like [`Forwards::new`], closing forwards `grace` after their port went away (tests).
    pub fn with_grace(mut self, grace: Duration) -> Forwards {
        self.grace = grace;
        self
    }

    /// Configures how quickly temporary sign-in forwards close after their port disappears (tests).
    pub fn with_temp_grace(mut self, grace: Duration) -> Forwards {
        self.temp_grace = grace;
        self
    }

    /// Configures how long temporary sign-in forwards stay open after serving a callback (tests).
    pub fn with_temp_idle_after_serve(mut self, idle: Duration) -> Forwards {
        self.temp_idle_after_serve = idle;
        self
    }

    /// Configures the bounded TTL for temporary sign-in forwards (tests).
    pub fn with_temp_ttl(mut self, ttl: Duration) -> Forwards {
        self.temp_ttl = ttl;
        self
    }

    /// Configures how long already-open connections may drain after a temporary forward expires (tests).
    pub fn with_temp_expire_drain(mut self, drain: Duration) -> Forwards {
        self.temp_expire_drain = drain;
        self
    }

    /// `f` hears every forward opened and closed (on the thread that did it).
    pub fn on_change(&self, f: impl Fn(Change) + Send + Sync + 'static) {
        *self.on_change.lock() = Some(Arc::new(f));
    }

    fn changed(&self, c: Change) {
        let f = self.on_change.lock().clone();
        if let Some(f) = f {
            f(c);
        }
    }

    /// `f` hears that the number of connections some forward carries changed, a moment after
    /// it did and at most once per [`CONNECTIONS_TICK`], on a thread of its own:
    /// [`Forwards::connections`] has the numbers.
    pub fn on_connections(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.on_connections.lock() = Some(Arc::new(f));
    }

    /// A connection came or went: whoever listens hears of it within [`CONNECTIONS_TICK`],
    /// once for all that came and went until then.
    fn connections_changed(&self) {
        if self.on_connections.lock().is_none() || self.connections_due.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("forward-connections".into())
            .spawn(move || {
                std::thread::sleep(CONNECTIONS_TICK);
                // Cleared before the call: a change during it gets a notice of its own.
                me.connections_due.store(false, Ordering::Release);
                let f = me.on_connections.lock().clone();
                if let Some(f) = f {
                    f();
                }
            });
        if spawned.is_err() {
            self.connections_due.store(false, Ordering::Release);
        }
    }

    /// The connections each open forward carries now, by its id.
    pub fn connections(&self) -> HashMap<u64, usize> {
        self.inner
            .lock()
            .open
            .values()
            .map(|e| (e.forward.id, e.active.load(Ordering::Acquire)))
            .collect()
    }

    /// Forward `id` as it is now; `None` once it has closed.
    pub fn get(&self, id: u64) -> Option<Forward> {
        self.inner.lock().open.get(&id).map(|e| e.forward.clone())
    }

    pub fn list(&self) -> Vec<Forward> {
        self.inner
            .lock()
            .open
            .values()
            .map(|e| e.forward.clone())
            .collect()
    }

    /// The ports `host`'s panes listen on, as its last lists said, by port.
    pub fn known(&self, host: &str) -> Vec<KnownPort> {
        let g = self.inner.lock();
        let mut out: Vec<KnownPort> = g
            .hosts
            .get(host)
            .into_iter()
            .flat_map(|h| h.panes.iter())
            .flat_map(|(pane, (ports, _))| {
                ports.iter().map(|p| KnownPort {
                    pane: *pane,
                    entry: p.to_v1(),
                })
            })
            .collect();
        out.sort_by_key(|k| (k.entry.port, k.pane));
        out.dedup_by(|a, b| a.entry.port == b.entry.port);
        out
    }

    /// Opens `host`'s `remote_port` on this Mac, or returns the forward that has it already
    /// (`false`: not new). The local port is `preferred` when given (an error if it is taken),
    /// else the remote port's number, else the port remembered for it, else a free one; never
    /// below 1024 unless the remote port is. The port is this Mac's on both loopbacks
    /// (`127.0.0.1` and `[::1]`, where the system has IPv6), so `localhost` reaches the forward
    /// whichever address a browser tries first.
    pub fn open(
        &self,
        host: &str,
        remote_port: u16,
        preferred: Option<u16>,
    ) -> Result<(Forward, bool), String> {
        self.open_for(host, remote_port, preferred, None)
    }

    /// Like [`Forwards::open`], for `link` (the URL it opens at): the forward lists it from the
    /// first change it reports, and an existing one takes it as its link.
    pub fn open_for(
        &self,
        host: &str,
        remote_port: u16,
        preferred: Option<u16>,
        link: Option<&str>,
    ) -> Result<(Forward, bool), String> {
        let since = self.epoch(host);
        self.open_since(host, remote_port, preferred, link, since)
    }

    /// Like [`Forwards::open_for`], refused when `host` has moved since [`Forwards::epoch`]
    /// said `since`, or while it reconnects to where it moved: the check made before (that the
    /// host answers, and is the one the link came from) is about the old destination.
    pub fn open_since(
        &self,
        host: &str,
        remote_port: u16,
        preferred: Option<u16>,
        link: Option<&str>,
        since: u64,
    ) -> Result<(Forward, bool), String> {
        self.open_at_since(host, remote_port, preferred, loopback_of(link), link, since)
    }

    /// Like [`Forwards::open_since`], explicitly specifying the remote loopback target `at`.
    pub fn open_at_since(
        &self,
        host: &str,
        remote_port: u16,
        preferred: Option<u16>,
        at: Loopback,
        link: Option<&str>,
        since: u64,
    ) -> Result<(Forward, bool), String> {
        self.open_impl(host, remote_port, preferred, at, link, since, false, None)
    }

    /// Opens a temporary exact-port sign-in forward (e.g. for an OAuth loopback callback).
    /// Always binds the exact `remote_port` locally: `preferred` defaults to `remote_port` when
    /// omitted and is rejected if explicitly different (including `0`). If a non-temporary forward
    /// already exists for `(host, remote_port)` on `remote_port`, it is reused without converting
    /// it to temporary; otherwise the newly created forward closes promptly once the callback
    /// completes/exits or after its bounded TTL.
    pub fn open_temporary(
        &self,
        host: &str,
        remote_port: u16,
        preferred: Option<u16>,
    ) -> Result<(Forward, bool), String> {
        let since = self.epoch(host);
        self.open_temporary_since(host, remote_port, preferred, None, since)
    }

    /// Like [`Forwards::open_temporary`], targeting an explicit loopback family (`Any`, `V4`, or `V6`).
    pub fn open_temporary_at(
        &self,
        host: &str,
        remote_port: u16,
        preferred: Option<u16>,
        at: Loopback,
    ) -> Result<(Forward, bool), String> {
        let since = self.epoch(host);
        self.open_temporary_at_since(host, remote_port, preferred, at, None, since)
    }

    /// Like [`Forwards::open_temporary`], refused if `host` has moved since `since`.
    pub fn open_temporary_since(
        &self,
        host: &str,
        remote_port: u16,
        preferred: Option<u16>,
        link: Option<&str>,
        since: u64,
    ) -> Result<(Forward, bool), String> {
        self.open_temporary_at_since(host, remote_port, preferred, loopback_of(link), link, since)
    }

    /// Like [`Forwards::open_temporary_since`], targeting an explicit loopback family (`at`).
    pub fn open_temporary_at_since(
        &self,
        host: &str,
        remote_port: u16,
        preferred: Option<u16>,
        at: Loopback,
        link: Option<&str>,
        since: u64,
    ) -> Result<(Forward, bool), String> {
        if remote_port == 0 {
            return Err("port 0 is not a port to forward".into());
        }
        if let Some(p) = preferred
            && p != remote_port
        {
            return Err(format!(
                "temporary forwards require an exact local port ({remote_port}, not {p})"
            ));
        }
        self.open_temporary_at_since_for_epoch(host, remote_port, preferred, at, link, since, None)
    }

    /// Like [`Forwards::open_temporary_at_since`], also requiring `host`'s registered endpoint
    /// epoch to still equal `expected_epoch` at commit time (under `self.inner.lock()`).
    #[allow(clippy::too_many_arguments)]
    pub fn open_temporary_at_since_for_epoch(
        &self,
        host: &str,
        remote_port: u16,
        preferred: Option<u16>,
        at: Loopback,
        link: Option<&str>,
        since: u64,
        expected_epoch: Option<u64>,
    ) -> Result<(Forward, bool), String> {
        if remote_port == 0 {
            return Err("port 0 is not a port to forward".into());
        }
        if let Some(p) = preferred
            && p != remote_port
        {
            return Err(format!(
                "temporary forwards require an exact local port ({remote_port}, not {p})"
            ));
        }
        self.open_impl(
            host,
            remote_port,
            Some(remote_port),
            at,
            link,
            since,
            true,
            expected_epoch,
        )
    }

    fn run_with_epoch<R>(
        &self,
        host: &str,
        expected_epoch: Option<u64>,
        commit: impl FnOnce() -> R,
    ) -> Result<R, String> {
        match expected_epoch {
            None => Ok(commit()),
            Some(expected) => {
                let mut result = None;
                let mut commit = Some(commit);
                let matched = self.provider.with_epoch_locked(host, expected, &mut || {
                    if let Some(cb) = commit.take() {
                        result = Some(cb());
                    }
                });
                if matched {
                    Ok(result.expect("commit closure must run when epoch matches"))
                } else {
                    Err("not connected".into())
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_impl(
        &self,
        host: &str,
        remote_port: u16,
        preferred: Option<u16>,
        at: Loopback,
        link: Option<&str>,
        since: u64,
        temporary: bool,
        expected_epoch: Option<u64>,
    ) -> Result<(Forward, bool), String> {
        if remote_port == 0 {
            return Err("port 0 is not a port to forward".into());
        }
        #[cfg(test)]
        if let Some(hook) = self.before_reuse.lock().as_ref() {
            hook();
        }
        self.revive(host, remote_port, at, since, temporary, expected_epoch)?;
        let first_reuse = {
            let mut g = self.inner.lock();
            if let Some(why) = g.refuses(host, since) {
                return Err(why);
            }
            self.run_with_epoch(host, expected_epoch, || {
                reuse_locked(
                    &mut g,
                    host,
                    remote_port,
                    at,
                    preferred,
                    link,
                    temporary,
                    self.temp_ttl,
                )
            })?
        };
        if let Some(reused) = first_reuse {
            match reused? {
                ReuseAction::Reused(outcome) => return Ok(self.finish_reuse(outcome)),
                ReuseAction::Promote(plan) => {
                    if let Some(promoted) = self.promote_temporary(plan, preferred, link, since)? {
                        return Ok(promoted);
                    }
                }
            }
        }
        let listeners = match preferred {
            Some(p) => bind_for(p, at, temporary)
                .map_err(|e| self.preferred_bind_error(p, at, temporary, e))?,
            None => {
                // The remote port's own number is tried once (it is often this Mac's own dev
                // server's), the one remembered for it a moment longer (so the URL stays the same
                // after a close and reopen; see `bind`).
                let remembered = self
                    .remembered()
                    .get(&key_at(host, remote_port, at))
                    .copied();
                bind_once(remote_port)
                    .ok()
                    .or_else(|| {
                        remembered
                            .filter(|&p| p >= 1024 || p == remote_port)
                            .and_then(|p| bind(p).ok())
                    })
                    .map_or_else(|| bind(0), Ok)
                    .map_err(|e| format!("cannot listen on localhost: {e}"))?
            }
        };
        let local = listeners.port;
        let local_at = local_loopback(listeners.v4.is_some(), listeners.v6.is_some());
        let local_v6_unavailable = listeners.ipv6_unavailable;
        #[cfg(test)]
        if let Some(hook) = self.before_commit.lock().as_ref() {
            hook();
        }
        enum CommitOutcome {
            Reuse(Result<ReuseAction, String>),
            Inserted {
                forward: Forward,
                stop: Arc<AtomicBool>,
                active: Arc<AtomicUsize>,
                conns: Conns,
                live: Live,
                loops: Loops,
            },
        }
        let committed = {
            let mut g = self.inner.lock();
            // Checked again with the listener bound, under the lock `host_moved` takes: a forward
            // opened before a move is closed by it, one after it is refused here. When an explicit
            // registration epoch is required, the registry mutex is held alongside `inner` through
            // both the reuse check and the final insertion so detach/replacement cannot race commit.
            if let Some(why) = g.refuses(host, since) {
                Err(why)
            } else {
                self.run_with_epoch(host, expected_epoch, || {
                    if let Some(reused) = reuse_locked(
                        &mut g,
                        host,
                        remote_port,
                        at,
                        preferred,
                        link,
                        temporary,
                        self.temp_ttl,
                    ) {
                        return CommitOutcome::Reuse(reused);
                    }
                    g.next_id += 1;
                    let forward = Forward {
                        id: g.next_id,
                        host: host.to_owned(),
                        remote_port,
                        at,
                        local,
                        local_at,
                        local_v6_unavailable,
                        link: link.map(str::to_owned),
                    };
                    let stop = Arc::new(AtomicBool::new(false));
                    let active = Arc::new(AtomicUsize::new(0));
                    let conns: Conns = Default::default();
                    let live: Live = Default::default();
                    let loops: Loops = Default::default();
                    let listed = g
                        .hosts
                        .get(host)
                        .is_some_and(|h| h.lists_for(remote_port, at, temporary));
                    let now = Instant::now();
                    let temp_state = temporary.then(|| TempState {
                        expires_at: now.checked_add(self.temp_ttl).unwrap_or(now),
                        served_at: None,
                        refused_since: None,
                        attempt_gen: 0,
                        draining: false,
                    });
                    g.open.insert(
                        forward.id,
                        Entry {
                            forward: forward.clone(),
                            stop: stop.clone(),
                            active: active.clone(),
                            conns: conns.clone(),
                            live: live.clone(),
                            loops: loops.clone(),
                            reviving: Default::default(),
                            listed,
                            missing_since: None,
                            temporary: temp_state,
                        },
                    );
                    CommitOutcome::Inserted {
                        forward,
                        stop,
                        active,
                        conns,
                        live,
                        loops,
                    }
                })
            }
        };
        let (forward, stop, active, conns, live, loops) = match committed {
            Ok(CommitOutcome::Reuse(reused)) => {
                drop(listeners);
                match reused? {
                    ReuseAction::Reused(outcome) => return Ok(self.finish_reuse(outcome)),
                    ReuseAction::Promote(plan) => {
                        return self
                            .promote_temporary(plan, preferred, link, since)?
                            .ok_or_else(|| {
                                "that forward closed while being opened; try again".into()
                            });
                    }
                }
            }
            Ok(CommitOutcome::Inserted {
                forward,
                stop,
                active,
                conns,
                live,
                loops,
            }) => (forward, stop, active, conns, live, loops),
            Err(e) => {
                drop(listeners);
                return Err(e);
            }
        };
        for listener in listeners.all() {
            let me = self.clone();
            let (h, accepting) = (host.to_owned(), forward.clone());
            let shared = Shared {
                stop: stop.clone(),
                active: active.clone(),
                conns: conns.clone(),
                live: live.clone(),
                loops: loops.clone(),
            };
            *live.0.lock() += 1;
            let spawned = std::thread::Builder::new()
                .name(format!("forward-{host}-{remote_port}"))
                .spawn(move || me.accept_loop(listener, h, accepting, shared));
            if let Err(e) = spawned {
                // Not started: its listener went with the closure.
                *live.0.lock() -= 1;
                if let Some(e) = self.inner.lock().open.remove(&forward.id) {
                    stop_listening(&e);
                }
                return Err(format!("cannot start the forward: {e}"));
            }
        }
        if !temporary {
            self.remember(host, remote_port, at, local);
        } else {
            self.ensure_sweeping();
        }
        self.changed(Change::Opened {
            forward: forward.clone(),
        });
        Ok((forward, true))
    }

    fn preferred_bind_error(
        &self,
        port: u16,
        at: Loopback,
        temporary: bool,
        err: std::io::Error,
    ) -> String {
        let target = if temporary {
            match at {
                Loopback::V4 => format!("127.0.0.1:{port}"),
                Loopback::V6 => format!("[::1]:{port}"),
                Loopback::Any => format!("localhost:{port}"),
            }
        } else {
            format!("localhost:{port}")
        };
        let wants_v4 = !temporary || matches!(at, Loopback::Any | Loopback::V4);
        let wants_v6 = !temporary || matches!(at, Loopback::Any | Loopback::V6);
        if err.kind() == std::io::ErrorKind::AddrInUse {
            let g = self.inner.lock();
            if let Some(other) = g.open.values().find(|e| {
                e.forward.local == port
                    && ((wants_v4 && e.forward.listens_v4())
                        || (wants_v6 && e.forward.listens_v6()))
            }) {
                return format!(
                    "{target} is already forwarded to {}:{}; close that forward to use port {port}",
                    other.forward.host, other.forward.remote_port
                );
            }
        }
        format!("cannot listen on {target}: {err}")
    }

    fn promotion_bind_error(
        &self,
        promoting_id: u64,
        port: u16,
        family: Loopback,
        err: std::io::Error,
    ) -> String {
        let target = match family {
            Loopback::V4 => format!("127.0.0.1:{port}"),
            Loopback::V6 => format!("[::1]:{port}"),
            Loopback::Any => format!("localhost:{port}"),
        };
        if err.kind() == std::io::ErrorKind::AddrInUse {
            let g = self.inner.lock();
            if let Some(other) = g.open.values().find(|e| {
                e.forward.id != promoting_id
                    && e.forward.local == port
                    && match family {
                        Loopback::V4 => e.forward.listens_v4(),
                        Loopback::V6 => e.forward.listens_v6(),
                        Loopback::Any => e.forward.listens_v4() || e.forward.listens_v6(),
                    }
            }) {
                return format!(
                    "{target} is already forwarded to {}:{}; close that forward to use port {port}",
                    other.forward.host, other.forward.remote_port
                );
            }
        }
        format!("cannot listen on {target}: {err}")
    }

    /// Whether `host`'s daemon answers and carries streams: what a forward needs, checked
    /// before opening one so the user hears why it can't work.
    pub fn check(&self, host: &str) -> Result<(), String> {
        self.check_for(host, Loopback::Any, false)
    }

    /// Like [`Forwards::check`], also requiring [`thurm_proto::CAP_DIAL_AT`] when opening an
    /// exact-family (`V4` or `V6`) temporary callback forward so older streams-only daemons cannot
    /// silently fall back to `DialBegin`.
    pub fn check_for(&self, host: &str, at: Loopback, temporary: bool) -> Result<(), String> {
        self.check_for_epoch(host, at, temporary, None)
    }

    /// Like [`Forwards::check_for`], also requiring the resolved endpoint's registration epoch to
    /// match `expected_epoch` so a concurrent replacement cannot validate a different connection.
    pub fn check_for_epoch(
        &self,
        host: &str,
        at: Loopback,
        temporary: bool,
        expected_epoch: Option<u64>,
    ) -> Result<(), String> {
        let ep = match self.control(host, false) {
            Ok(ep) => ep,
            // Refused (the host moved meanwhile, another protocol): no use asking again.
            Err(ClientError::Daemon(why)) => return Err(why),
            // The kept connection dropped: once more, afresh.
            Err(_) => self
                .control(host, true)
                .map_err(|e| format!("{host} is not connected: {e}"))?,
        };
        if let Some(expected) = expected_epoch
            && ep.epoch != expected
        {
            return Err("not connected".into());
        }
        if !ep.client.has_capability(thurm_proto::CAP_STREAMS) {
            return Err(format!(
                "Thurm on {host} is too old to forward ports; upgrade it (Thurm › Remotes…)"
            ));
        }
        if temporary && !at.is_any() && !ep.client.has_capability(thurm_proto::CAP_DIAL_AT) {
            let family = match at {
                Loopback::V4 => "127.0.0.1",
                Loopback::V6 => "[::1]",
                Loopback::Any => "localhost",
            };
            return Err(format!(
                "Thurm on {host} is too old to forward {family} callbacks precisely; upgrade it (Thurm › Remotes…)"
            ));
        }
        Ok(())
    }

    /// Listens again on the port of the forward a request would reuse, where that has stopped.
    /// iOS takes the listeners of an app in the background away without an error on them. The
    /// forward stays the same one, with its link and the connections it carries. If another
    /// program has the port now, the forward closes, for the request to open one on another port;
    /// a temporary request needs this port and is refused. Temporary forwards are left alone.
    fn revive(
        &self,
        host: &str,
        remote_port: u16,
        at: Loopback,
        since: u64,
        temporary: bool,
        expected_epoch: Option<u64>,
    ) -> Result<(), String> {
        let found = {
            let g = self.inner.lock();
            if let Some(why) = g.refuses(host, since) {
                return Err(why);
            }
            self.run_with_epoch(host, expected_epoch, || {
                g.open
                    .values()
                    .find(|e| {
                        e.temporary.is_none()
                            && e.forward.host == host
                            && e.forward.remote_port == remote_port
                            && e.forward.at == at
                    })
                    .map(|e| (e.forward.id, e.reviving.clone()))
            })?
        };
        let Some((id, reviving)) = found else {
            return Ok(());
        };
        let _one_at_a_time = reviving.lock();
        let Some((forward, loops)) = self
            .inner
            .lock()
            .open
            .get(&id)
            .map(|e| (e.forward.clone(), e.loops.clone()))
        else {
            return Ok(());
        };
        #[cfg(test)]
        self.probed.fetch_add(1, Ordering::SeqCst);
        let lost: Vec<usize> = [forward.listens_v4(), forward.listens_v6()]
            .into_iter()
            .enumerate()
            .filter(|&(i, listens)| listens && !still_listens(i, forward.local, &loops[i]))
            .map(|(i, _)| i)
            .collect();
        if lost.is_empty() {
            return Ok(());
        }
        log::info!("forward {host}:{remote_port}: its listener is gone, listening again");
        // Counted from before they are bound: a close meanwhile waits for them, too.
        let (shared, fresh) = {
            let mut g = self.inner.lock();
            let Some(e) = g.open.get_mut(&id) else {
                return Ok(());
            };
            let fresh: Vec<Arc<Loop>> = lost.iter().map(|_| Arc::default()).collect();
            for (&i, new) in lost.iter().zip(&fresh) {
                e.loops[i] = new.clone();
            }
            *e.live.0.lock() += lost.len();
            let shared = Shared {
                stop: e.stop.clone(),
                active: e.active.clone(),
                conns: e.conns.clone(),
                live: e.live.clone(),
                loops: e.loops.clone(),
            };
            (shared, fresh)
        };
        // Those that do not start are over, and no longer waited for.
        let give_up = |not_started: &[Arc<Loop>]| {
            for l in not_started {
                l.ended.store(true, Ordering::Release);
            }
            let (count, released) = &*shared.live;
            *count.lock() -= not_started.len();
            released.notify_all();
        };
        for &i in &lost {
            loops[i].retired.store(true, Ordering::Release);
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while lost.iter().any(|&i| !loops[i].ended.load(Ordering::Acquire))
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let bound: Result<Vec<TcpListener>, _> = lost
            .iter()
            .map(|&i| match i {
                0 => bind_v4_only(forward.local),
                _ => bind_v6_only(forward.local),
            })
            .collect();
        let listeners = match bound {
            Ok(listeners) => listeners,
            Err(e) => {
                give_up(&fresh);
                if temporary {
                    return Err(format!("cannot listen on localhost:{}: {e}", forward.local));
                }
                self.close_why(id, "closed");
                return Ok(());
            }
        };
        #[cfg(test)]
        if let Some(hook) = self.before_relisten.lock().as_ref() {
            hook();
        }
        let mut listeners = listeners.into_iter().enumerate();
        while let Some((started, listener)) = listeners.next() {
            let me = self.clone();
            let (h, fwd) = (host.to_owned(), forward.clone());
            let sh = Shared {
                stop: shared.stop.clone(),
                active: shared.active.clone(),
                conns: shared.conns.clone(),
                live: shared.live.clone(),
                loops: shared.loops.clone(),
            };
            // One that starts for a forward closed meanwhile finds `stop` set and ends.
            let spawned = std::thread::Builder::new()
                .name(format!("forward-{host}-{remote_port}"))
                .spawn(move || me.accept_loop(listener, h, fwd, sh));
            if let Err(e) = spawned {
                // Closed first: a close that waits for these takes the port to be free after.
                drop(listeners);
                give_up(&fresh[started..]);
                return Err(format!("cannot start the forward: {e}"));
            }
        }
        Ok(())
    }

    /// Reports what reusing a forward changed, outside the lock.
    fn finish_reuse(&self, outcome: ReuseOutcome) -> (Forward, bool) {
        let ReuseOutcome {
            forward: f,
            linked,
            promoted,
        } = outcome;
        if promoted {
            self.remember(&f.host, f.remote_port, f.at, f.local);
        }
        if linked {
            self.changed(Change::Linked { forward: f.clone() });
        }
        (f, false)
    }

    /// If another thread finished promoting `plan` while our bind attempt got `AddrInUse`, reuse
    /// that already-promoted entry instead of failing spuriously.
    fn try_reuse_already_promoted(
        &self,
        plan: &PromotePlan,
        preferred: Option<u16>,
        link: Option<&str>,
        since: u64,
    ) -> Option<Result<(Forward, bool), String>> {
        let mut g = self.inner.lock();
        if let Some(why) = g.refuses(&plan.forward.host, since) {
            return Some(Err(why));
        }
        let e = g.open.get_mut(&plan.id)?;
        if e.temporary.is_some()
            || (plan.need_v4 && !e.forward.listens_v4())
            || (plan.need_v6 && !e.forward.listens_v6())
        {
            return None;
        }
        if let Err(err) = may_reuse(&e.forward, preferred) {
            return Some(Err(err));
        }
        let linked = link.is_some_and(|l| e.forward.link.as_deref() != Some(l));
        if let Some(l) = link {
            e.forward.link = Some(l.to_owned());
        }
        let forward = e.forward.clone();
        drop(g);
        Some(Ok(self.finish_reuse(ReuseOutcome {
            forward,
            linked,
            promoted: false,
        })))
    }

    /// Establishes any local loopback listeners missing from a temporary forward (`127.0.0.1` for a
    /// V6-only callback forward, or `[::1]` for a V4-only callback forward when IPv6 loopback is
    /// available) BEFORE clearing temporary state or remembering the port. Returns `Ok(None)` if
    /// the temporary entry closed while setting up listeners so the caller can open a fresh one.
    fn promote_temporary(
        &self,
        plan: PromotePlan,
        preferred: Option<u16>,
        link: Option<&str>,
        since: u64,
    ) -> Result<Option<(Forward, bool)>, String> {
        let mut extra_v4 = None;
        let mut extra_v6 = None;
        let mut v6_unavailable = false;
        if plan.need_v4 {
            match bind_v4_only(plan.forward.local) {
                Ok(v4) => extra_v4 = Some(v4),
                Err(err) => {
                    if err.kind() == std::io::ErrorKind::AddrInUse
                        && let Some(res) =
                            self.try_reuse_already_promoted(&plan, preferred, link, since)
                    {
                        return res.map(Some);
                    }
                    return Err(self.promotion_bind_error(
                        plan.id,
                        plan.forward.local,
                        Loopback::V4,
                        err,
                    ));
                }
            }
        }
        if plan.need_v6 {
            match bind_v6_only(plan.forward.local) {
                Ok(v6) => extra_v6 = Some(v6),
                Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                    if let Some(res) =
                        self.try_reuse_already_promoted(&plan, preferred, link, since)
                    {
                        return res.map(Some);
                    }
                    return Err(self.promotion_bind_error(
                        plan.id,
                        plan.forward.local,
                        Loopback::V6,
                        err,
                    ));
                }
                // No IPv6 loopback on this host: `127.0.0.1` alone is the normal listener set,
                // matching `bind_once`.
                Err(err) if is_ipv6_loopback_unavailable(&err) => {
                    v6_unavailable = true;
                }
                Err(err) => {
                    return Err(self.promotion_bind_error(
                        plan.id,
                        plan.forward.local,
                        Loopback::V6,
                        err,
                    ));
                }
            }
        }

        // Revalidate under lock before spawning accept loops and reserve `live` slots so
        // concurrent teardown waits for any thread we start.
        let (to_spawn, shared, accepting) = {
            let mut g = self.inner.lock();
            if let Some(why) = g.refuses(&plan.forward.host, since) {
                return Err(why);
            }
            let Some(e) = g.open.get(&plan.id) else {
                return Ok(None);
            };
            may_reuse(&e.forward, preferred)?;
            if e.forward.listens_v4() {
                extra_v4 = None;
            }
            if e.forward.listens_v6() {
                extra_v6 = None;
            }
            let mut list: Vec<(TcpListener, bool)> = Vec::new();
            if let Some(v4) = extra_v4 {
                list.push((v4, true));
            }
            if let Some(v6) = extra_v6 {
                list.push((v6, false));
            }
            if list.is_empty() {
                let host_lists_any = g
                    .hosts
                    .get(&plan.forward.host)
                    .is_some_and(|h| h.lists(plan.forward.remote_port));
                let e = g.open.get_mut(&plan.id).expect("checked present above");
                if !e.forward.listens_v6() && v6_unavailable {
                    e.forward.local_v6_unavailable = true;
                }
                let promoted = e.temporary.take().is_some();
                let linked = link.is_some_and(|l| e.forward.link.as_deref() != Some(l));
                if let Some(l) = link {
                    e.forward.link = Some(l.to_owned());
                }
                if promoted && host_lists_any {
                    e.listed = true;
                    e.missing_since = None;
                }
                let forward = e.forward.clone();
                drop(g);
                return Ok(Some(self.finish_reuse(ReuseOutcome {
                    forward,
                    linked,
                    promoted,
                })));
            }
            let shared = Shared {
                stop: e.stop.clone(),
                active: e.active.clone(),
                conns: e.conns.clone(),
                live: e.live.clone(),
                loops: e.loops.clone(),
            };
            let accepting = e.forward.clone();
            *shared.live.0.lock() += list.len();
            (list, shared, accepting)
        };

        let mut spawned_v4 = false;
        let mut spawned_v6 = false;
        let total = to_spawn.len();
        for (idx, (listener, is_v4)) in to_spawn.into_iter().enumerate() {
            let me = self.clone();
            let (h, fwd) = (accepting.host.clone(), accepting.clone());
            let sh = Shared {
                stop: shared.stop.clone(),
                active: shared.active.clone(),
                conns: shared.conns.clone(),
                live: shared.live.clone(),
                loops: shared.loops.clone(),
            };
            let spawned = std::thread::Builder::new()
                .name(format!("forward-{}-{}", accepting.host, accepting.remote_port))
                .spawn(move || me.accept_loop(listener, h, fwd, sh));
            if let Err(err) = spawned {
                let remaining = total - idx;
                let (count, released) = &*shared.live;
                *count.lock() -= remaining;
                released.notify_all();
                return Err(format!("cannot start the forward: {err}"));
            }
            if is_v4 {
                spawned_v4 = true;
            } else {
                spawned_v6 = true;
            }
        }

        // Revalidate and commit promotion atomically under the lock.
        let commit = {
            let mut g = self.inner.lock();
            if let Some(why) = g.refuses(&plan.forward.host, since) {
                Err(Some(why))
            } else if let Some(e) = g.open.get(&plan.id) {
                if let Err(err) = may_reuse(&e.forward, preferred) {
                    Err(Some(err))
                } else {
                    let host_lists_any = g
                        .hosts
                        .get(&plan.forward.host)
                        .is_some_and(|h| h.lists(plan.forward.remote_port));
                    let e = g.open.get_mut(&plan.id).expect("checked present above");
                    e.forward.local_at = local_loopback(
                        e.forward.listens_v4() || spawned_v4,
                        e.forward.listens_v6() || spawned_v6,
                    );
                    e.forward.local_v6_unavailable = !e.forward.listens_v6()
                        && (e.forward.local_v6_unavailable || v6_unavailable);
                    let promoted = e.temporary.take().is_some();
                    let linked = link.is_some_and(|l| e.forward.link.as_deref() != Some(l));
                    if let Some(l) = link {
                        e.forward.link = Some(l.to_owned());
                    }
                    if promoted && host_lists_any {
                        e.listed = true;
                        e.missing_since = None;
                    }
                    Ok(ReuseOutcome {
                        forward: e.forward.clone(),
                        linked,
                        promoted,
                    })
                }
            } else {
                Err(None)
            }
        };

        match commit {
            Ok(outcome) => Ok(Some(self.finish_reuse(outcome))),
            Err(maybe_err) => {
                // Entry closed or host moved while spawning; wake any newly spawned accept loops
                // whose `stop` flag is already set so they exit promptly.
                if shared.stop.load(Ordering::Acquire) {
                    if spawned_v4 {
                        let addr: std::net::SocketAddr =
                            (std::net::Ipv4Addr::LOCALHOST, plan.forward.local).into();
                        let _ = TcpStream::connect_timeout(&addr, Duration::from_secs(1));
                    }
                    if spawned_v6 {
                        let addr: std::net::SocketAddr =
                            (std::net::Ipv6Addr::LOCALHOST, plan.forward.local).into();
                        let _ = TcpStream::connect_timeout(&addr, Duration::from_secs(1));
                    }
                }
                match maybe_err {
                    Some(err) => Err(err),
                    None => Ok(None),
                }
            }
        }
    }

    /// Closes forward `id` (by the user).
    pub fn close(&self, id: u64) -> Result<Forward, String> {
        self.close_why(id, "closed")
            .ok_or_else(|| format!("no forward {id}"))
    }

    /// Stops accepting and ends every connection the forward carries: closing it revokes the
    /// access of programs connected already.
    fn close_why(&self, id: u64, why: &str) -> Option<Forward> {
        let e = self.inner.lock().open.remove(&id)?;
        Some(self.closed(e, why))
    }

    /// Takes forwards `ids` out at once (no new connection, none listed) and stops them on a
    /// thread of their own: for a caller that must not wait for their listeners (the app's
    /// config sync, under its lock).
    fn close_soon(&self, ids: &[u64], why: &'static str) {
        let taken: Vec<Entry> = {
            let mut g = self.inner.lock();
            ids.iter().filter_map(|id| g.open.remove(id)).collect()
        };
        if taken.is_empty() {
            return;
        }
        for e in &taken {
            // Ended now, as a closed forward's are, even before its listeners stop.
            e.stop.store(true, Ordering::Release);
            for conn in e.conns.lock().values() {
                let _ = conn.local.shutdown(Shutdown::Both);
                if let Some(s) = &conn.stream {
                    let _ = s.shutdown(Shutdown::Both);
                }
            }
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("forward-close".into())
            .spawn(move || {
                for e in taken {
                    me.closed(e, why);
                }
            });
        if let Err(e) = spawned {
            log::warn!("cannot close forwards in the background: {e}");
        }
    }

    /// Whether a forward for `host` may open now: why not, if it may not (moving, connecting).
    pub fn opens(&self, host: &str) -> Result<(), String> {
        let g = self.inner.lock();
        match g.refuses(host, g.epoch(host)) {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }

    /// Stops `e`, taken out of the open forwards, and reports it.
    fn closed(&self, e: Entry, why: &str) -> Forward {
        #[cfg(test)]
        if self.no_wake.load(Ordering::Relaxed) {
            e.stop.store(true, Ordering::Release);
        } else {
            stop_listening(&e);
        }
        #[cfg(not(test))]
        stop_listening(&e);
        for conn in e.conns.lock().values() {
            let _ = conn.local.shutdown(Shutdown::Both);
            if let Some(s) = &conn.stream {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        // Its listeners released before this returns: the port is free again for whoever opens
        // it next (a forward reopened, `thurm remote forward` run again), not still ours for a
        // moment.
        let (count, released) = &*e.live;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut n = count.lock();
        while *n > 0 && !released.wait_until(&mut n, deadline).timed_out() {}
        drop(n);
        self.changed(Change::Closed {
            forward: e.forward.clone(),
            why: why.to_owned(),
        });
        e.forward
    }

    /// `host` points somewhere else now (its ssh target, socket or tailnet address changed):
    /// its forwards close, and its kept connection and port lists are forgotten, so nothing
    /// opened for the old destination reaches the new one. New forwards open on demand.
    pub fn host_moved(&self, host: &str) {
        let ids: Vec<u64> = {
            let mut g = self.inner.lock();
            *g.epochs.entry(host.to_owned()).or_default() += 1;
            g.moving.insert(host.to_owned(), u64::MAX);
            g.starting.remove(host);
            g.hosts.remove(host);
            self.provider.invalidate(host);
            g.open
                .values()
                .filter(|e| e.forward.host == host)
                .map(|e| e.forward.id)
                .collect()
        };
        self.close_soon(&ids, "host");
    }

    /// Clears any pending move or startup gate for `host` once an external transport endpoint
    /// is attached.
    pub fn clear_moving(&self, host: &str) {
        let mut g = self.inner.lock();
        g.moving.remove(host);
        g.starting.remove(host);
    }

    /// Shuts down all currently open connections carried by forwards of `host` without closing
    /// the loopback listeners themselves.
    pub fn close_active_connections(&self, host: &str) {
        let conns_list: Vec<Conns> = {
            let g = self.inner.lock();
            g.open
                .values()
                .filter(|e| e.forward.host == host)
                .map(|e| e.conns.clone())
                .collect()
        };
        for conns in conns_list {
            for conn in conns.lock().values() {
                let _ = conn.local.shutdown(Shutdown::Both);
                if let Some(s) = &conn.stream {
                    let _ = s.shutdown(Shutdown::Both);
                }
            }
        }
    }

    /// `host`, moved, reaches its new destination once its tunnel connects with `settings`
    /// ([`crate::tunnel::Supervisor::settings`]) or later ones.
    pub fn await_settings(&self, host: &str, settings: u64) {
        let mut g = self.inner.lock();
        if let Some(want) = g.moving.get_mut(host) {
            *want = settings;
        }
        settle(&mut g, host);
    }

    /// A tunnel to `host` is being started (the host is new, or every tunnel is restarted): the
    /// token its reports carry. Until it connects, no forward opens for `host`, and a forward
    /// checked before is refused: an older tunnel may still be up while this one starts.
    pub fn host_started(&self, host: &str) -> u64 {
        let mut g = self.inner.lock();
        g.next_tunnel += 1;
        let token = g.next_tunnel;
        g.tunnels.insert(host.to_owned(), (token, None));
        *g.epochs.entry(host.to_owned()).or_default() += 1;
        g.moving.insert(host.to_owned(), 0);
        g.starting.insert(host.to_owned());
        token
    }

    /// The tunnel `token` of `host` connected with `settings` ([`crate::tunnel::Status::settings`]).
    pub fn host_connected(&self, host: &str, token: u64, settings: u64) {
        let mut g = self.inner.lock();
        match g.tunnels.get_mut(host) {
            Some((t, have)) if *t == token => {
                *have = Some(have.map_or(settings, |h| h.max(settings)));
            }
            _ => return,
        }
        settle(&mut g, host);
    }

    /// How many times `host` has moved: taken before checking a host for a forward and given
    /// to [`Forwards::open_since`], so a forward checked against the old destination is not
    /// opened after the move.
    pub fn epoch(&self, host: &str) -> u64 {
        self.inner.lock().epoch(host)
    }

    /// Whether a connection to `host`'s daemon is kept.
    pub fn connected(&self, host: &str) -> bool {
        self.provider.connected(host)
    }

    /// Closes the forwards of hosts not in `hosts` (removed or disabled), and forgets their
    /// ports and connections.
    pub fn retain_hosts(&self, hosts: &[&str]) {
        let ids: Vec<u64> = {
            let mut g = self.inner.lock();
            g.hosts.retain(|h, _| hosts.contains(&h.as_str()));
            self.provider.retain_hosts(hosts);
            // A forward being opened for a host now gone (or turned off) is refused when it gets
            // there, as one checked before a move is.
            let dropped: Vec<String> = g
                .epochs
                .keys()
                .chain(g.tunnels.keys())
                .filter(|h| !hosts.contains(&h.as_str()))
                .cloned()
                .collect();
            for h in dropped {
                *g.epochs.entry(h).or_default() += 1;
            }
            g.open
                .values()
                .filter(|e| !hosts.contains(&e.forward.host.as_str()))
                .map(|e| e.forward.id)
                .collect()
        };
        self.close_soon(&ids, "host");
    }

    /// `host`'s pane `pane` listens on `ports` now (its whole list; `complete`: all of its
    /// process tree was read). Starts the clock on forwards whose port no list has any more.
    pub fn ports_changed(
        &self,
        host: &str,
        pane: PaneId,
        ports: Vec<PortEntryV2>,
        complete: bool,
    ) {
        self.ports_changed_at(Instant::now(), host, pane, ports, complete);
        self.ensure_sweeping();
    }

    /// [`Forwards::ports_changed`] at `now` (tests).
    pub fn ports_changed_at(
        &self,
        now: Instant,
        host: &str,
        pane: PaneId,
        ports: Vec<PortEntryV2>,
        complete: bool,
    ) {
        let mut g = self.inner.lock();
        g.hosts
            .entry(host.to_owned())
            .or_default()
            .panes
            .insert(pane, (ports, complete));
        recompute(&mut g, host, now);
    }

    /// The connection to `host` dropped: what its panes listened on is unknown until the lists
    /// its daemon sends a client that joins the watch (every pane's, `initial`) come in again.
    /// Its forwards stay, and none of them closes meanwhile.
    pub fn host_disconnected(&self, host: &str) {
        let mut g = self.inner.lock();
        g.hosts.remove(host);
        for e in g.open.values_mut().filter(|e| e.forward.host == host) {
            e.missing_since = None;
        }
    }

    /// `host`'s panes are exactly `panes` (as its daemon listed them on connecting): the lists
    /// of panes not among them are dropped, a pane whose first list has not come yet counts as
    /// unread (no clock until it comes), and every forward of the host is looked at again.
    /// A host with no pane left sends a joining client no list at all, so without this a forward
    /// listed before a reconnect would never close on its own.
    pub fn host_panes(&self, host: &str, panes: &[PaneId]) {
        self.host_panes_at(Instant::now(), host, panes);
        self.ensure_sweeping();
    }

    /// [`Forwards::host_panes`] at `now` (tests).
    pub fn host_panes_at(&self, now: Instant, host: &str, panes: &[PaneId]) {
        let mut g = self.inner.lock();
        let h = g.hosts.entry(host.to_owned()).or_default();
        h.panes.retain(|p, _| panes.contains(p));
        for &p in panes {
            h.panes.entry(p).or_insert_with(|| (Vec::new(), false));
        }
        recompute(&mut g, host, now);
    }

    /// Closes the forwards whose port has been gone for the grace period (with no connection open)
    /// or whose temporary sign-in lifetime has ended; returns the ones closed.
    pub fn sweep(&self, now: Instant) -> Vec<Forward> {
        let due = |g: &Inner, e: &Entry| -> Option<&'static str> {
            let active = e.active.load(Ordering::Acquire);
            if let Some(temp) = &e.temporary {
                // Bounded expiry: close immediately once idle past `expires_at`, or force-close
                // after the bounded drain window even if an inactive TCP client holds a socket open.
                let drain = self.temp_expire_drain.min(self.temp_ttl);
                let hard_deadline = temp.expires_at.checked_add(drain).unwrap_or(temp.expires_at);
                if now >= hard_deadline || (active == 0 && now >= temp.expires_at) {
                    return Some("expired");
                }
            }
            if active != 0 {
                return None;
            }
            let grace = if e.temporary.is_some() {
                self.temp_grace
            } else {
                self.grace
            };
            if e.missing_since
                .is_some_and(|t| t.checked_add(grace).is_some_and(|deadline| now >= deadline))
            {
                return Some("gone");
            }
            if let Some(temp) = &e.temporary {
                if temp.refused_since.is_some_and(|t| {
                    t.checked_add(self.temp_grace)
                        .is_some_and(|deadline| now >= deadline)
                }) {
                    return Some("gone");
                }
                // Post-serve idle heuristic applies only when port polling has NO matching or
                // ambiguous-wildcard listener (e.g. no port inventory at all or PortMatch::None);
                // while a definite or ambiguous dual-stack wildcard listener is still reported,
                // rely on disappearance, refusal, or the bounded TTL so a zero-byte browser
                // preconnection cannot close a live older-daemon dual-stack sign-in callback.
                let currently_listed_or_ambiguous = g.hosts.get(&e.forward.host).is_some_and(|h| {
                    !matches!(
                        h.match_for(e.forward.remote_port, e.forward.at, true),
                        PortMatch::None
                    )
                });
                if !currently_listed_or_ambiguous
                    && !e.listed
                    && temp.served_at.is_some_and(|t| {
                        t.checked_add(self.temp_idle_after_serve)
                            .is_some_and(|deadline| now >= deadline)
                    })
                {
                    return Some("gone");
                }
            }
            None
        };
        let ids: Vec<u64> = {
            let mut g = self.inner.lock();
            for e in g.open.values_mut() {
                if let Some(temp) = e.temporary.as_mut()
                    && now >= temp.expires_at
                {
                    temp.draining = true;
                }
            }
            g.open
                .values()
                .filter(|e| due(&g, e).is_some())
                .map(|e| e.forward.id)
                .collect()
        };
        #[cfg(test)]
        if let Some(hook) = self.before_close.lock().as_ref() {
            hook();
        }
        let mut closed = Vec::new();
        for id in ids {
            // Again, under the lock that removes it and that registers connections: the port
            // may be back, or a connection accepted, since the forward was found due.
            let taken = {
                let mut g = self.inner.lock();
                match g.open.get(&id).and_then(|e| due(&g, e)) {
                    Some(why) => g.open.remove(&id).map(|e| (e, why)),
                    None => None,
                }
            };
            if let Some((e, why)) = taken {
                closed.push(self.closed(e, why));
            }
        }
        closed
    }

    fn note_temporary_served(&self, id: u64, attempt_gen: u64, now: Instant) {
        let should_sweep = {
            let mut g = self.inner.lock();
            if let Some(e) = g.open.get_mut(&id)
                && let Some(temp) = e.temporary.as_mut()
                && temp.attempt_gen == attempt_gen
            {
                temp.served_at = Some(now);
                temp.refused_since = None;
                true
            } else {
                false
            }
        };
        if should_sweep {
            self.ensure_sweeping();
        }
    }

    fn note_temporary_refused(&self, id: u64, attempt_gen: u64, now: Instant) {
        let should_sweep = {
            let mut g = self.inner.lock();
            if let Some(e) = g.open.get_mut(&id)
                && let Some(temp) = e.temporary.as_mut()
                && temp.attempt_gen == attempt_gen
                && temp.served_at.is_some()
            {
                temp.refused_since.get_or_insert(now);
                true
            } else {
                false
            }
        };
        if should_sweep {
            self.ensure_sweeping();
        }
    }

    /// Runs [`Forwards::sweep`] periodically while a forward waits to close or is temporary.
    fn ensure_sweeping(&self) {
        let mut g = self.inner.lock();
        if g.sweeping || !needs_sweep(&g) {
            return;
        }
        g.sweeping = true;
        drop(g);
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("forward-sweep".into())
            .spawn(move || {
                let tick = sweep_tick(
                    me.grace
                        .min(me.temp_grace)
                        .min(me.temp_idle_after_serve)
                        .min(me.temp_ttl)
                        .min(me.temp_expire_drain.max(Duration::from_millis(10))),
                );
                loop {
                    std::thread::sleep(tick);
                    me.sweep(Instant::now());
                    let mut g = me.inner.lock();
                    if !needs_sweep(&g) {
                        g.sweeping = false;
                        return;
                    }
                }
            });
        if spawned.is_err() {
            self.inner.lock().sweeping = false;
        }
    }

    fn accept_loop(&self, listener: TcpListener, host: String, forward: Forward, shared: Shared) {
        let Shared {
            stop,
            active,
            conns,
            live,
            loops,
        } = shared;
        /// Counts this loop out once its listener is closed (declared first, dropped last).
        struct Out(Live);
        impl Drop for Out {
            fn drop(&mut self) {
                let (count, released) = &*self.0;
                *count.lock() -= 1;
                released.notify_all();
            }
        }
        let _out = Out(live);
        /// Says that this loop ended, once its listener is closed.
        struct Ended(Arc<Loop>);
        impl Drop for Ended {
            fn drop(&mut self) {
                self.0.ended.store(true, Ordering::Release);
            }
        }
        let v6 = listener.local_addr().is_ok_and(|a| a.is_ipv6());
        let this = loops[usize::from(v6)].clone();
        let _ended = Ended(this.clone());
        let listener = listener;
        // Waited on with a timeout, not blocked in: closing stops it within moments even when
        // the connection that wakes it can't be made (out of descriptors), or accepting fails.
        let waits = listener.set_nonblocking(true).is_ok();
        static NEXT_CONN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        // Accepting failing over and over (out of descriptors) is said once, not every time.
        let mut failing = false;
        loop {
            if stop.load(Ordering::Acquire) || this.retired.load(Ordering::Acquire) {
                return;
            }
            let conn = match listener.accept() {
                Ok((c, from)) => {
                    failing = false;
                    if let Some(probe) = this.probes.lock().remove(&from) {
                        let _ = probe.send(());
                        continue;
                    }
                    // Accepted sockets may inherit the listener's non-blocking mode (BSD).
                    let _ = c.set_nonblocking(false);
                    c
                }
                Err(e) if waits && e.kind() == std::io::ErrorKind::WouldBlock => {
                    this.idle.fetch_add(1, Ordering::AcqRel);
                    wait_readable(&listener, ACCEPT_TICK);
                    continue;
                }
                // No listener any more: the next request for this forward makes a new one.
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EINVAL | libc::EBADF | libc::ENOTSOCK | libc::EOPNOTSUPP)
                    ) =>
                {
                    log::warn!("forward {host}:{}: {e}", forward.remote_port);
                    return;
                }
                Err(e) => {
                    if !failing {
                        log::warn!("forward {host}:{}: {e}", forward.remote_port);
                    }
                    failing = true;
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let Ok(registered) = conn.try_clone() else {
                continue;
            };
            let conn_id = NEXT_CONN.fetch_add(1, Ordering::Relaxed);
            // Registered under the lock that closes forwards: a forward closed (or swept/expiring)
            // meanwhile takes no more connections, and one with a connection is not swept for
            // disappearance.
            let admitted = {
                let g = self.inner.lock();
                if let Some(entry) = g.open.get(&forward.id) {
                    if entry
                        .temporary
                        .as_ref()
                        .is_some_and(|t| t.draining || Instant::now() >= t.expires_at)
                    {
                        None
                    } else if !reserve(&active, self.max_connections) {
                        // Any program on this machine can connect: a bounded number get a worker
                        // each, counted across both loopbacks' listeners.
                        log::info!(
                            "forward {host}:{}: {} connections open, refusing another",
                            forward.remote_port,
                            self.max_connections
                        );
                        None
                    } else {
                        let attempt_gen = entry.temporary.as_ref().map(|t| t.attempt_gen);
                        let require_dial_at =
                            entry.temporary.is_some() && !forward.at.is_any();
                        conns.lock().insert(
                            conn_id,
                            Conn {
                                local: registered,
                                stream: None,
                            },
                        );
                        Some((attempt_gen, require_dial_at))
                    }
                } else {
                    None
                }
            };
            let Some((attempt_gen, require_dial_at)) = admitted else {
                let _ = conn.shutdown(Shutdown::Both);
                continue;
            };
            self.connections_changed();
            let me = self.clone();
            let (host, port, target) = (host.clone(), forward.remote_port, forward.clone());
            let (theirs_active, theirs_conns, theirs_stop) =
                (active.clone(), conns.clone(), stop.clone());
            let spawned = std::thread::Builder::new()
                .name(format!("forward-{host}-{port}-conn"))
                .spawn(move || {
                    match me.carry(
                        &target,
                        conn,
                        &theirs_stop,
                        &theirs_conns,
                        conn_id,
                        require_dial_at,
                    ) {
                        CarryOutcome::Served { error } => {
                            if let Some(e) = error {
                                log::info!("forward {host}:{port}: {e}");
                            }
                            if let Some(attempt) = attempt_gen {
                                me.note_temporary_served(target.id, attempt, Instant::now());
                            }
                        }
                        CarryOutcome::Refused(why) => {
                            log::info!("forward {host}:{port}: {why}");
                            if let Some(attempt) = attempt_gen {
                                me.note_temporary_refused(target.id, attempt, Instant::now());
                            }
                        }
                        CarryOutcome::Failed(why) => {
                            log::info!("forward {host}:{port}: {why}");
                        }
                    }
                    theirs_conns.lock().remove(&conn_id);
                    theirs_active.fetch_sub(1, Ordering::AcqRel);
                    me.connections_changed();
                });
            if spawned.is_err() {
                conns.lock().remove(&conn_id);
                active.fetch_sub(1, Ordering::AcqRel);
                self.connections_changed();
            }
        }
    }

    /// A control connection and stream opener for `host`'s daemon.
    fn control(&self, host: &str, fresh: bool) -> Result<Endpoint, ClientError> {
        let since = self.inner.lock().epoch(host);
        let ep = self.provider.control(host, fresh, since)?;
        // Made while the host was pointed elsewhere (or removed): it may reach the old
        // destination, so it is neither kept nor used.
        if self.inner.lock().epoch(host) != since {
            self.provider.invalidate(host);
            return Err(ClientError::Daemon(format!(
                "{host} was pointed elsewhere while connecting to it"
            )));
        }
        Ok(ep)
    }

    /// One connection to `forward`: a stream to its port on its host, spliced both ways.
    fn carry(
        &self,
        forward: &Forward,
        conn: TcpStream,
        closed: &AtomicBool,
        conns: &Conns,
        conn_id: u64,
        require_dial_at: bool,
    ) -> CarryOutcome {
        let (host, port) = (forward.host.as_str(), forward.remote_port);
        // A forward closed (by hand, the sweep, its host moving) between accepting this
        // connection and here asks nothing of the host: no stream is dialled to its port, on the
        // old destination or the new one.
        let gone = || {
            closed
                .load(Ordering::Acquire)
                .then(|| "the forward closed".to_owned())
        };
        if let Some(why) = gone() {
            return CarryOutcome::Failed(why);
        }
        // Checked again once the connection to the daemon is made (that can take a while), just
        // before asking it to dial.
        let dial = |fresh: bool| -> Result<_, String> {
            let ep = self.control(host, fresh).map_err(|e| e.to_string())?;
            if let Some(why) = gone() {
                return Err(why);
            }
            if require_dial_at && !ep.client.has_capability(thurm_proto::CAP_DIAL_AT) {
                let family = match forward.at {
                    Loopback::V4 => "127.0.0.1",
                    Loopback::V6 => "[::1]",
                    Loopback::Any => "localhost",
                };
                return Err(format!(
                    "Thurm on {host} is too old to forward {family} callbacks precisely; upgrade it (Thurm › Remotes…)"
                ));
            }
            let ticket = ep
                .client
                .dial_at_timeout(port, forward.at, Some(thurm_client::stream::OPEN_TIMEOUT))
                .map_err(|e| e.to_string())?;
            Ok((ep, ticket))
        };
        let (ep, ticket) = match dial(false) {
            Ok(pair) => pair,
            Err(why) if closed.load(Ordering::Acquire) => return CarryOutcome::Failed(why),
            // The kept connection may be gone (the tunnel reconnected): once more, afresh.
            Err(_) => match dial(true) {
                Ok(pair) => pair,
                Err(why) => return CarryOutcome::Failed(why),
            },
        };
        if let Some(why) = gone() {
            return CarryOutcome::Failed(why);
        }
        // The stream's socket is registered beside the local one before it is used, so closing
        // the forward cuts it too: a client that already sent all it had (its side ended) would
        // otherwise leave the host's side waiting on the service for good.
        let to_daemon = match ep
            .opener
            .open_raw(thurm_client::stream::OPEN_TIMEOUT)
            .map_err(|e| e.to_string())
        {
            Ok(s) => s,
            Err(why) => return CarryOutcome::Failed(why),
        };
        let closer = match to_daemon.try_clone().map_err(|e| e.to_string()) {
            Ok(c) => c,
            Err(why) => return CarryOutcome::Failed(why),
        };
        if let Some(c) = conns.lock().get_mut(&conn_id) {
            c.stream = Some(closer);
        }
        // Closed between the check above and the registration: `close` did not see it.
        if let Some(why) = gone() {
            let _ = to_daemon.shutdown(Shutdown::Both);
            return CarryOutcome::Failed(why);
        }
        let (mut down, up) = match thurm_client::stream::open_on_timeout(
            to_daemon,
            &ticket.ticket,
            thurm_client::stream::OPEN_TIMEOUT,
        ) {
            Ok(pair) => pair,
            Err(e) => return CarryOutcome::Failed(e.to_string()),
        };
        let _ = conn.set_nodelay(true);
        splice(conn, &mut down, up, closed)
    }

    fn remembered(&self) -> HashMap<String, u16> {
        std::fs::read(&self.remembered)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Keeps `local` as the port for (`host`, `remote_port`, `at`), so a URL stays the same
    /// between runs. Best effort.
    fn remember(&self, host: &str, remote_port: u16, at: Loopback, local: u16) {
        if let Some(dir) = self.remembered.parent()
            && let Err(e) = std::fs::create_dir_all(dir)
        {
            log::info!("cannot remember the forward's port: {e}");
            return;
        }
        // Read, change, write under one lock, which this process's other forwards and the
        // other processes keeping forwards (the app, `thurm remote forward`) take too: two
        // forwards opened at once both stay remembered.
        let _lock =
            match crate::handoff::FileLock::acquire(&self.remembered.with_extension("json.lock")) {
                Ok(l) => l,
                Err(e) => {
                    log::info!("cannot remember the forward's port: {e}");
                    return;
                }
            };
        let mut all = self.remembered();
        if all.insert(key_at(host, remote_port, at), local) == Some(local) {
            return;
        }
        if let Err(e) = write_json(&self.remembered, &all) {
            log::info!("cannot remember the forward's port: {e}");
        }
    }
}

/// Typed result of relaying one forwarded TCP connection.
enum CarryOutcome {
    /// Remote target accepted the connection and spliced traffic (or closed cleanly).
    Served { error: Option<String> },
    /// Remote daemon reported `StreamClose::Refused` (`io::ErrorKind::ConnectionRefused`).
    Refused(String),
    /// Failed before reaching the remote target, or aborted because the forward closed.
    Failed(String),
}

struct ReuseOutcome {
    forward: Forward,
    linked: bool,
    promoted: bool,
}

struct PromotePlan {
    id: u64,
    forward: Forward,
    need_v4: bool,
    need_v6: bool,
}

enum ReuseAction {
    Reused(ReuseOutcome),
    Promote(PromotePlan),
}

/// The forward of `host`'s `remote_port`, found and (when opened again for `link`) given that
/// link in one step under the lock that closes forwards: what it returns is open when returned,
/// never one a move, a close or the sweep took away meanwhile, whose local port may be another
/// program's by now. `None`: there is none.
type Reused = Result<ReuseAction, String>;

fn needs_sweep(g: &Inner) -> bool {
    g.open
        .values()
        .any(|e| e.missing_since.is_some() || e.temporary.is_some())
}

#[allow(clippy::too_many_arguments)]
fn reuse_locked(
    g: &mut Inner,
    host: &str,
    remote_port: u16,
    at: Loopback,
    preferred: Option<u16>,
    link: Option<&str>,
    temporary: bool,
    temp_ttl: Duration,
) -> Option<Reused> {
    let host_lists_port = g
        .hosts
        .get(host)
        .is_some_and(|h| h.lists_for(remote_port, at, temporary));
    let host_lists_any = g.hosts.get(host).is_some_and(|h| h.lists(remote_port));
    let e = g.open.values_mut().find(|e| {
        e.forward.host == host && e.forward.remote_port == remote_port && e.forward.at == at
    })?;
    Some(may_reuse(&e.forward, preferred).map(|()| {
        if !temporary
            && e.temporary.is_some()
            && (!e.forward.listens_v4() || !e.forward.listens_v6())
        {
            // Do not clear temporary state or mutate the link until the full ordinary listener set
            // has been bound and started outside the lock.
            return ReuseAction::Promote(PromotePlan {
                id: e.forward.id,
                forward: e.forward.clone(),
                need_v4: !e.forward.listens_v4(),
                need_v6: !e.forward.listens_v6(),
            });
        }
        let linked = link.is_some_and(|l| e.forward.link.as_deref() != Some(l));
        if let Some(l) = link {
            e.forward.link = Some(l.to_owned());
        }
        let promoted = if !temporary {
            // Explicitly opened by the user with both listeners already established: promote now.
            let was_temp = e.temporary.take().is_some();
            if was_temp && host_lists_any {
                e.listed = true;
                e.missing_since = None;
            }
            was_temp
        } else {
            if let Some(temp) = e.temporary.as_mut() {
                // Reused by another sign-in attempt: refresh its temporary lifetime window and
                // advance the attempt generation so stale workers cannot expire this retry.
                let now = Instant::now();
                temp.expires_at = now.checked_add(temp_ttl).unwrap_or(now);
                temp.served_at = None;
                temp.refused_since = None;
                temp.draining = false;
                temp.attempt_gen = temp.attempt_gen.wrapping_add(1);
                e.missing_since = None;
                e.listed = host_lists_port;
            }
            false
        };
        ReuseAction::Reused(ReuseOutcome {
            forward: e.forward.clone(),
            linked,
            promoted,
        })
    }))
}

/// Whether `f`, which has the port already, may serve a request for it: not when another local
/// port was asked for (`0`: any).
fn may_reuse(f: &Forward, preferred: Option<u16>) -> Result<(), String> {
    match preferred {
        Some(p) if p != 0 && p != f.local => Err(format!(
            "{}:{} is forwarded to localhost:{} already; close that forward to use {p}",
            f.host, f.remote_port, f.local
        )),
        _ => Ok(()),
    }
}

/// Opens `host` to forwards again once a connection with the settings it waits for is there.
fn settle(g: &mut Inner, host: &str) {
    let have = g.tunnels.get(host).and_then(|(_, s)| *s);
    if g.moving
        .get(host)
        .is_some_and(|&want| want != u64::MAX && have.is_some_and(|h| h >= want))
    {
        g.moving.remove(host);
        g.starting.remove(host);
    }
}

/// Whether each of `host`'s forwards is listed, and since when every complete list has lacked
/// it. Absent from a set of lists that is not complete, a port may still be there: no clock.
fn recompute(g: &mut Inner, host: &str, now: Instant) {
    let Inner { open, hosts, .. } = g;
    let empty = HostPorts::default();
    let h = hosts.get(host).unwrap_or(&empty);
    for e in open.values_mut().filter(|e| e.forward.host == host) {
        let matched = h.match_for(e.forward.remote_port, e.forward.at, e.temporary.is_some());
        match matched {
            PortMatch::Definite => {
                e.listed = true;
                e.missing_since = None;
                if let Some(temp) = e.temporary.as_mut() {
                    temp.refused_since = None;
                }
            }
            PortMatch::AmbiguousWildcard => {
                // An IPv6 wildcard (`::`) without `v6_only` metadata cannot prove an IPv4
                // listener exists. If a definite IPv4 listener was already seen and has now
                // disappeared from every complete list, start the inventory disappearance timer;
                // otherwise stay conservative before a callback is served while leaving any
                // independent `temp.refused_since` deadline intact.
                if e.listed && h.all_complete() {
                    e.missing_since.get_or_insert(now);
                } else {
                    e.missing_since = None;
                }
            }
            PortMatch::None => {
                if (e.listed
                    || e.temporary
                        .as_ref()
                        .is_some_and(|temp| temp.served_at.is_some()))
                    && h.all_complete()
                {
                    e.missing_since.get_or_insert(now);
                } else {
                    e.missing_since = None;
                }
            }
        }
    }
}

fn key(host: &str, port: u16) -> String {
    format!("{host}:{port}")
}

/// [`key`] for a forward to one loopback address.
fn key_at(host: &str, port: u16, at: Loopback) -> String {
    match at {
        Loopback::Any => key(host, port),
        Loopback::V4 => format!("{host}:{port}/v4"),
        Loopback::V6 => format!("{host}:{port}/v6"),
    }
}

/// The host's loopback address `link` names: `[::1]` (`V6`), `127.0.0.1` / `[::ffff:127.0.0.1]`
/// (`V4`), else `localhost` and `0.0.0.0` (or no link) either (`Any`).
pub fn loopback_of(link: Option<&str>) -> Loopback {
    let Some(host) = link.and_then(crate::policy::LocalUrl::parse).map(|u| u.host) else {
        return Loopback::Any;
    };
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
        && let Ok(v6) = inner.parse::<std::net::Ipv6Addr>()
    {
        if v6 == std::net::Ipv6Addr::LOCALHOST {
            return Loopback::V6;
        }
        if v6.to_ipv4_mapped() == Some(std::net::Ipv4Addr::LOCALHOST) {
            return Loopback::V4;
        }
    }
    if host == "127.0.0.1" {
        return Loopback::V4;
    }
    Loopback::Any
}

fn write_json(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Its own name, per process and per write: writers never share a temporary file.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "json.tmp{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// A forward's listening sockets: `127.0.0.1` and/or `[::1]` on the same port.
struct Listeners {
    port: u16,
    v4: Option<TcpListener>,
    v6: Option<TcpListener>,
    /// True when `v4` is bound alone because IPv6 loopback (`[::1]`) is unavailable on this
    /// client (`localhost` resolves to `127.0.0.1` only), as opposed to an exact-IPv4 temporary
    /// forward that intentionally skipped `[::1]` on a dual-stack host.
    ipv6_unavailable: bool,
}

impl Listeners {
    fn all(self) -> impl Iterator<Item = TcpListener> {
        self.v4.into_iter().chain(self.v6)
    }
}

/// Whether a bind failure on `[::1]` indicates IPv6 loopback is unavailable on this client
/// (rather than the port being taken or a permission/FD failure on a dual-stack host).
fn is_ipv6_loopback_unavailable(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::AddrNotAvailable | std::io::ErrorKind::Unsupported
    ) {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        return matches!(
            code,
            libc::EAFNOSUPPORT
                | libc::EPROTONOSUPPORT
                | libc::EPFNOSUPPORT
                | libc::EADDRNOTAVAIL
                | libc::ENETUNREACH
        );
    }
    false
}

/// How long a port in use is tried again before it counts as taken. A process being started
/// holds a copy of every socket of this one until it runs its program, which closes them: a
/// port this process let go of a moment ago (a forward just closed, a check that it is free) can
/// look taken for that long. A port another program holds stays taken.
const HELD_BRIEFLY: Duration = Duration::from_millis(200);

fn bind_with_retry<T>(port: u16, mut try_bind: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    if port == 0 {
        return try_bind();
    }
    let deadline = Instant::now() + HELD_BRIEFLY;
    loop {
        match try_bind() {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            done => return done,
        }
    }
}

fn bind_v4_only(port: u16) -> std::io::Result<TcpListener> {
    bind_with_retry(port, || TcpListener::bind(("127.0.0.1", port)))
}

fn bind_v6_only(port: u16) -> std::io::Result<TcpListener> {
    bind_with_retry(port, || TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, port)))
}

/// Binds local listeners appropriate for `(port, at, temporary)`. Temporary forwards targeting an
/// explicit loopback literal bind only that exact loopback family (failing if unavailable), so
/// an unrewritten OAuth callback URL to `[::1]` or `127.0.0.1` always matches its local listener.
fn bind_for(port: u16, at: Loopback, temporary: bool) -> std::io::Result<Listeners> {
    if temporary {
        match at {
            Loopback::V4 => {
                let v4 = bind_v4_only(port)?;
                let port = v4.local_addr()?.port();
                return Ok(Listeners {
                    port,
                    v4: Some(v4),
                    v6: None,
                    ipv6_unavailable: false,
                });
            }
            Loopback::V6 => {
                let v6 = bind_v6_only(port)?;
                let port = v6.local_addr()?.port();
                return Ok(Listeners {
                    port,
                    v4: None,
                    v6: Some(v6),
                    ipv6_unavailable: false,
                });
            }
            Loopback::Any => {}
        }
    }
    bind(port)
}

/// Listens on `port` (`0`: a free one) of both loopbacks. A link to `localhost` may go to
/// either, so a port another program holds on `[::1]` is not this forward's: the browser could
/// reach that program instead. Without IPv6 loopback, `127.0.0.1` alone. A given port found in
/// use is tried again for [`HELD_BRIEFLY`].
fn bind(port: u16) -> std::io::Result<Listeners> {
    bind_with_retry(port, || bind_once(port))
}

fn bind_once(port: u16) -> std::io::Result<Listeners> {
    bind_once_with(
        port,
        |p| TcpListener::bind(("127.0.0.1", p)),
        |p| TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, p)),
    )
}

fn bind_once_with(
    port: u16,
    mut bind_v4: impl FnMut(u16) -> std::io::Result<TcpListener>,
    mut bind_v6: impl FnMut(u16) -> std::io::Result<TcpListener>,
) -> std::io::Result<Listeners> {
    // A free port on 127.0.0.1 may be taken on ::1: another one, a few times.
    let tries = if port == 0 { 16 } else { 1 };
    let mut last = None;
    for _ in 0..tries {
        let v4 = bind_v4(port)?;
        let port = v4.local_addr()?.port();
        match bind_v6(port) {
            Ok(v6) => {
                return Ok(Listeners {
                    port,
                    v4: Some(v4),
                    v6: Some(v6),
                    ipv6_unavailable: false,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                last = Some(std::io::Error::new(
                    e.kind(),
                    format!("port {port} is taken on [::1]"),
                ));
            }
            // No IPv6 loopback: `localhost` resolves to 127.0.0.1 alone.
            Err(e) if is_ipv6_loopback_unavailable(&e) => {
                return Ok(Listeners {
                    port,
                    v4: Some(v4),
                    v6: None,
                    ipv6_unavailable: true,
                });
            }
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::ErrorKind::AddrInUse.into()))
}

/// How often the sweep runs: about as often as the grace allows, up to once a second, and never
/// back to back (a zero grace with a forward held open by a connection would spin).
fn sweep_tick(grace: Duration) -> Duration {
    grace.clamp(Duration::from_millis(10), Duration::from_secs(1))
}

/// Takes a connection slot of `active` if fewer than `max` are taken: one atomic step, so the
/// listeners of both loopbacks never admit more than `max` between them.
fn reserve(active: &AtomicUsize, max: usize) -> bool {
    active
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < max).then_some(n + 1)
        })
        .is_ok()
}

/// How long an accept loop waits for a connection before looking whether its forward closed.
const ACCEPT_TICK: Duration = Duration::from_millis(200);

/// Whether accept loop `this`, of `127.0.0.1` (`which` 0) or `[::1]`, still gets the connections to
/// `port`. It does not if the port refuses, or if a connection there was made and the loop looked
/// twice since without finding one: another program took it. Anything else, such as a full
/// backlog or a loop that gets no time to run, says nothing, and the listener counts as there.
fn still_listens(which: usize, port: u16, this: &Loop) -> bool {
    let addr: std::net::SocketAddr = match which {
        0 => (std::net::Ipv4Addr::LOCALHOST, port).into(),
        _ => (std::net::Ipv6Addr::LOCALHOST, port).into(),
    };
    let (answer, answered) = std::sync::mpsc::channel();
    let (_probe, from) = {
        let mut waiting = this.probes.lock();
        let probe = match TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
            Ok(probe) => probe,
            Err(e) => return e.kind() != std::io::ErrorKind::ConnectionRefused,
        };
        let Ok(from) = probe.local_addr() else {
            return true;
        };
        waiting.insert(from, answer);
        (probe, from)
    };
    let idle = this.idle.load(Ordering::Acquire);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if answered.recv_timeout(Duration::from_millis(20)).is_ok() {
            return true;
        }
        let ended = this.ended.load(Ordering::Acquire);
        if ended || this.idle.load(Ordering::Acquire) >= idle + 2 {
            // It may have been taken between the two looks here.
            let ours = answered.try_recv().is_ok();
            this.probes.lock().remove(&from);
            return ours;
        }
        if Instant::now() >= deadline {
            // Still listed: the loop drops this connection when it gets to it.
            return true;
        }
    }
}

/// Waits until `listener` has a connection to accept, or `timeout`.
fn wait_readable(listener: &TcpListener, timeout: Duration) {
    use std::os::fd::AsRawFd;
    let mut fd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut fd, 1, timeout.as_millis() as libc::c_int) };
}

/// Stops `e`'s accept loops: the flag, then a connection to each loopback to wake its `accept`
/// (one with nothing listening is refused at once).
fn stop_listening(e: &Entry) {
    e.stop.store(true, Ordering::Release);
    let addrs: [std::net::SocketAddr; 2] = [
        (std::net::Ipv4Addr::LOCALHOST, e.forward.local).into(),
        (std::net::Ipv6Addr::LOCALHOST, e.forward.local).into(),
    ];
    for addr in addrs {
        let _ = TcpStream::connect_timeout(&addr, Duration::from_secs(1));
    }
}

/// Carries `conn` both ways over a stream until both directions end. Once `closed` is set (the
/// forward closed, which shuts `conn` down), the stream is aborted rather than finished, so the
/// host's end goes too. Preserves `io::ErrorKind::ConnectionRefused` from `down` so a refused
/// dial after `StreamOpen` is never mistaken for a served callback.
fn splice(
    conn: TcpStream,
    down: &mut thurm_client::stream::StreamReader,
    mut up: thurm_client::stream::StreamWriter,
    closed: &AtomicBool,
) -> CarryOutcome {
    let mut from_tcp = match conn.try_clone() {
        Ok(c) => c,
        Err(e) => return CarryOutcome::Failed(e.to_string()),
    };
    let to_tcp = conn;
    std::thread::scope(|s| {
        let upward = s.spawn(move || -> std::io::Result<()> {
            let mut buf = vec![0u8; thurm_proto::stream::MAX_DATA];
            loop {
                // An error drops `up` unfinished, which aborts the stream.
                let n = from_tcp.read(&mut buf)?;
                if closed.load(Ordering::Acquire) {
                    return up.close(thurm_proto::stream::StreamClose::Aborted);
                }
                if n == 0 {
                    return up.finish();
                }
                up.write_all(&buf[..n])?;
            }
        });
        let mut down_buf = vec![0u8; thurm_proto::stream::MAX_DATA];
        let mut down_bytes: u64 = 0;
        let mut down_refused: Option<std::io::Error> = None;
        let mut down_stream_err: Option<std::io::Error> = None;
        let mut down_tcp_err: Option<std::io::Error> = None;
        loop {
            match down.read(&mut down_buf) {
                Ok(0) => {
                    let _ = to_tcp.shutdown(Shutdown::Write);
                    break;
                }
                Ok(n) => {
                    down_bytes += n as u64;
                    if let Err(e) = (&to_tcp).write_all(&down_buf[..n]) {
                        let _ = to_tcp.shutdown(Shutdown::Both);
                        down_tcp_err = Some(e);
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    let _ = to_tcp.shutdown(Shutdown::Both);
                    down_refused = Some(e);
                    break;
                }
                Err(e) => {
                    let _ = to_tcp.shutdown(Shutdown::Both);
                    down_stream_err = Some(e);
                    break;
                }
            }
        }
        let upward = upward
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("panicked")));
        if let Some(e) = down_refused {
            return CarryOutcome::Refused(e.to_string());
        }
        if closed.load(Ordering::Acquire) {
            return CarryOutcome::Failed("the forward closed".to_owned());
        }
        if let Some(e) = down_stream_err {
            if down_bytes > 0 {
                return CarryOutcome::Served {
                    error: Some(e.to_string()),
                };
            }
            return CarryOutcome::Failed(e.to_string());
        }
        if let Some(e) = down_tcp_err {
            return CarryOutcome::Served {
                error: Some(e.to_string()),
            };
        }
        match upward {
            Ok(()) => CarryOutcome::Served { error: None },
            Err(e) => CarryOutcome::Served {
                error: Some(e.to_string()),
            },
        }
    })
}

/// `url` (an `http`/`https` link to this host's loopback) pointing at `local` on this Mac:
/// host and port swapped, user info, path, query and fragment kept. `localhost` stays
/// `localhost`; other loopback addresses become `127.0.0.1`, where forwards listen.
pub fn rewrite(url: &str, local: u16) -> Option<String> {
    rewrite_for(url, local, Loopback::Any)
}

/// Like [`rewrite`], matching the forward's local listener family `at`: a `Loopback::V6` forward
/// renders a bracketed `[::1]` URL so V6-only listeners never point at `127.0.0.1`.
pub fn rewrite_for(url: &str, local: u16, at: Loopback) -> Option<String> {
    let u = crate::policy::LocalUrl::parse(url)?;
    let host = match at {
        Loopback::V6 => "[::1]",
        Loopback::V4 => "127.0.0.1",
        Loopback::Any => {
            if u.host.eq_ignore_ascii_case("localhost") {
                "localhost"
            } else {
                "127.0.0.1"
            }
        }
    };
    Some(format!(
        "{}://{}{host}:{local}{}",
        u.scheme, u.userinfo, u.rest
    ))
}

const PREPARE_REMOTE_AGENT_SOCKET: &str = concat!(
    "umask 077; ",
    "if [ -n \"$XDG_RUNTIME_DIR\" ] && [ -d \"$XDG_RUNTIME_DIR\" ] && [ -w \"$XDG_RUNTIME_DIR\" ]; then ",
    "D=\"$XDG_RUNTIME_DIR/thurm-agent\"; ",
    "else D=\"${XDG_CACHE_HOME:-$HOME/.cache}/thurm/agent\"; fi; ",
    "mkdir -p -m 0700 \"$D\" || exit 1; ",
    "[ ! -L \"$D\" ] && [ -d \"$D\" ] || exit 1; ",
    "chmod 0700 \"$D\" || exit 1; ",
    "printf \"%s/%s.sock\" \"$D\" \"$1\"; echo"
);

const WAIT_REMOTE_AGENT_SOCKET: &str = concat!(
    "i=0; while [ \"$i\" -lt 100 ]; do ",
    "[ -S \"$1\" ] && exit 0; ",
    "sleep 0.1 2>/dev/null || sleep 1; ",
    "i=$((i + 1)); ",
    "done; exit 1"
);

const CLEANUP_REMOTE_AGENT_SOCKET: &str =
    "rm -f -- \"$1\" && rmdir \"$(dirname \"$1\")\" 2>/dev/null || true";

fn random_agent_forward_id() -> Result<String, String> {
    let mut bytes = [0u8; 8];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("reading /dev/urandom for agent forward id: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Validates a remote Unix socket path returned by [`PREPARE_REMOTE_AGENT_SOCKET`], ensuring it
/// passes the strict OpenSSH `-R` allowlist (no `${VAR}`, `%`, `\`, `..`, or shell chars) and
/// ends with `/{id}.sock`.
pub fn validate_remote_agent_socket_path(path: &str, id: &str) -> Result<(), String> {
    crate::ssh::validate_remote_forward_socket(path)?;
    let expected_suffix = format!("/{id}.sock");
    if !path.ends_with(&expected_suffix) {
        return Err(format!(
            "remote SSH agent socket path {path:?} did not end with {expected_suffix:?}"
        ));
    }
    Ok(())
}

/// Formats `export SSH_AUTH_SOCK='...'` for the validated remote agent socket path.
pub fn format_ssh_auth_sock_export(remote_socket: &str) -> Result<String, String> {
    crate::ssh::validate_remote_forward_socket(remote_socket)?;
    Ok(format!("export SSH_AUTH_SOCK='{remote_socket}'"))
}

/// An active on-demand SSH agent forward (`ssh -R remote_sock:local_sock`), keeping global
/// `ForwardAgent=no` and removing the remote socket when stopped or dropped.
pub struct SshAgentForward {
    ssh: crate::Ssh,
    agent: thurm_config::SshAgent,
    local_socket: PathBuf,
    remote_socket: String,
    child: Option<std::process::Child>,
    stderr: Arc<Mutex<String>>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
    cleaned: bool,
}

impl SshAgentForward {
    /// Resolves and verifies the local SSH agent socket, creates a private `0o700` remote directory,
    /// starts `ssh -N -R` with `ExitOnForwardFailure=yes` and `StreamLocalBindMask=0177`, and
    /// waits until the remote socket exists.
    pub fn start(
        ssh: &crate::Ssh,
        agent: thurm_config::SshAgent,
        custom_socket: &str,
    ) -> Result<Self, String> {
        Self::start_cancellable(ssh, agent, custom_socket, None)
    }

    /// Like [`SshAgentForward::start`], aborting startup cleanly when `cancel` becomes `true`.
    pub fn start_cancellable(
        ssh: &crate::Ssh,
        agent: thurm_config::SshAgent,
        custom_socket: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self, String> {
        let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
        if is_cancelled() {
            return Err("cancelled".into());
        }
        let local_socket =
            thurm_config::resolve_ssh_agent(agent, custom_socket).map_err(|e| e.to_string())?;
        let local_str = local_socket
            .to_str()
            .ok_or_else(|| "local SSH agent socket path is not valid UTF-8".to_owned())?;
        if local_str.contains(':') {
            return Err(format!(
                "local SSH agent socket path {local_str:?} contains ':' which OpenSSH -R cannot delimit"
            ));
        }
        crate::ssh::prepare_dir().map_err(|e| format!("ssh config: {e}"))?;
        let effective = ssh.effective_config().map_err(|e| e.to_string())?;
        crate::ssh::check_forwards(&effective)?;
        if is_cancelled() {
            return Err("cancelled".into());
        }

        let id = random_agent_forward_id()?;
        let dummy_cancel = AtomicBool::new(false);
        let cancel_ref = cancel.unwrap_or(&dummy_cancel);
        let out = ssh
            .run_cancellable(
                PREPARE_REMOTE_AGENT_SOCKET,
                &[&id],
                None,
                Duration::from_secs(15),
                cancel_ref,
            )
            .map_err(|e| format!("creating remote SSH agent socket directory: {e}"))?;
        let remote_socket = out
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .ok_or_else(|| "remote host did not return an SSH agent socket path".to_owned())?
            .to_owned();
        validate_remote_agent_socket_path(&remote_socket, &id)?;
        if is_cancelled() {
            let _ = ssh.run(
                CLEANUP_REMOTE_AGENT_SOCKET,
                &[&remote_socket],
                None,
                Duration::from_secs(5),
            );
            return Err("cancelled".into());
        }

        let mut cmd = ssh.agent_forward_command(&remote_socket, &local_socket)?;
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = ssh.run(
                    CLEANUP_REMOTE_AGENT_SOCKET,
                    &[&remote_socket],
                    None,
                    Duration::from_secs(5),
                );
                return Err(format!("starting ssh agent forward: {e}"));
            }
        };

        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_thread = if let Some(mut pipe) = child.stderr.take() {
            let sink = stderr.clone();
            std::thread::Builder::new()
                .name("ssh-agent-stderr".into())
                .spawn(move || {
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
                })
                .ok()
        } else {
            None
        };

        let mut fwd = Self {
            ssh: ssh.clone(),
            agent,
            local_socket,
            remote_socket: remote_socket.clone(),
            child: Some(child),
            stderr,
            stderr_thread,
            cleaned: false,
        };

        let waiter_ssh = ssh.clone();
        let waiter_sock = remote_socket;
        let waiter_cancel = Arc::new(AtomicBool::new(false));
        let waiter_cancel_bg = waiter_cancel.clone();
        let waiter = match std::thread::Builder::new()
            .name("ssh-agent-wait".into())
            .spawn(move || {
                waiter_ssh.run_cancellable(
                    WAIT_REMOTE_AGENT_SOCKET,
                    &[&waiter_sock],
                    None,
                    Duration::from_secs(15),
                    &waiter_cancel_bg,
                )
            }) {
            Ok(w) => w,
            Err(e) => {
                fwd.cleanup();
                return Err(format!("spawning agent socket waiter: {e}"));
            }
        };

        loop {
            if is_cancelled() {
                waiter_cancel.store(true, Ordering::Release);
                let _ = waiter.join();
                fwd.cleanup();
                return Err("cancelled".into());
            }
            if let Err(e) = fwd.check_alive() {
                waiter_cancel.store(true, Ordering::Release);
                let _ = waiter.join();
                fwd.cleanup();
                return Err(e);
            }
            if waiter.is_finished() {
                match waiter.join() {
                    Ok(Ok(_)) => return Ok(fwd),
                    Ok(Err(e)) => {
                        fwd.cleanup();
                        return Err(format!("remote SSH agent socket did not appear: {e}"));
                    }
                    Err(_) => {
                        fwd.cleanup();
                        return Err("remote SSH agent socket waiter panicked".into());
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn agent(&self) -> thurm_config::SshAgent {
        self.agent
    }

    pub fn local_socket(&self) -> &Path {
        &self.local_socket
    }

    pub fn remote_socket(&self) -> &str {
        &self.remote_socket
    }

    pub fn export_command(&self) -> Result<String, String> {
        format_ssh_auth_sock_export(&self.remote_socket)
    }

    /// Returns `Err` if the underlying `ssh -R` process exited unexpectedly.
    pub fn check_alive(&mut self) -> Result<(), String> {
        let Some(child) = self.child.as_mut() else {
            return Err("ssh agent forward is not running".into());
        };
        match child.try_wait() {
            Ok(None) => Ok(()),
            Ok(Some(status)) => {
                self.child = None;
                if let Some(t) = self.stderr_thread.take() {
                    let _ = t.join();
                }
                let err = self.stderr.lock().clone();
                let detail = err.trim();
                if detail.is_empty() {
                    Err(format!("ssh agent forward exited ({status})"))
                } else {
                    Err(format!("ssh agent forward exited ({status}): {detail}"))
                }
            }
            Err(e) => Err(format!("checking ssh agent forward process: {e}")),
        }
    }

    fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(t) = self.stderr_thread.take() {
            let _ = t.join();
        }
        let _ = self.ssh.run(
            CLEANUP_REMOTE_AGENT_SOCKET,
            &[&self.remote_socket],
            None,
            Duration::from_secs(5),
        );
    }

    /// Stops the SSH agent forward and removes the remote socket.
    pub fn stop(mut self) {
        self.cleanup();
    }
}

impl Drop for SshAgentForward {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(port: u16) -> PortEntryV2 {
        PortEntryV2 {
            port,
            address: "127.0.0.1".into(),
            pid: 42,
            command: "vite".into(),
            v6_only: None,
        }
    }

    fn forwards(dir: &Path) -> Forwards {
        Forwards::new(dir.join("forwards.json"), |h| {
            PathBuf::from(format!("/nonexistent/{h}.sock"))
        })
    }

    /// A loopback port number nothing listens on now (on 127.0.0.1 or [::1]) and that stays the
    /// test's to take: outside the ranges the system hands out for port 0 (macOS from 49152,
    /// Linux 32768-60999), so no listener of another test, here or in a test process running
    /// beside this one, is given it; from a block of this process's own (by its pid), each
    /// number at most once. A port merely found free (bound to 0, then let go) may be handed to
    /// another test's listener before it is used.
    fn private_port() -> u16 {
        static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
        let base = 21_000 + (std::process::id() % 40) as u16 * 200;
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            assert!(n < 200, "no private port left");
            let port = base + n;
            // Probed by connecting, not by listening: a probe listener would be one more socket
            // on the port for a process being started to hold a copy of. Another program
            // listening there (some pick ports in this range) answers; skip it.
            let answers = |addr: std::net::SocketAddr| {
                TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
            };
            if !answers((std::net::Ipv4Addr::LOCALHOST, port).into())
                && !answers((std::net::Ipv6Addr::LOCALHOST, port).into())
            {
                return port;
            }
        }
    }

    /// A listener on `addr`, tried again for a while if the port is in use: a process another
    /// test is starting holds a copy of every socket of this one until it runs its program (the
    /// standard library forks for a command with its own `PATH`), so a port this process let go
    /// of a moment ago can look taken for that long.
    fn listen_soon(addr: impl Into<std::net::SocketAddr>) -> std::io::Result<TcpListener> {
        let addr = addr.into();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match TcpListener::bind(addr) {
                Err(e)
                    if e.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                done => return done,
            }
        }
    }

    /// `port` can be listened on again, on both loopbacks, within moments: nothing of ours holds
    /// it any more. Only for a [`private_port`]: a port the system handed out may be another
    /// test's.
    fn assert_free(port: u16) {
        let v4 = listen_soon((std::net::Ipv4Addr::LOCALHOST, port));
        assert!(v4.is_ok(), "127.0.0.1:{port} still taken: {v4:?}");
        if ipv6_loopback() {
            let v6 = listen_soon((std::net::Ipv6Addr::LOCALHOST, port));
            assert!(v6.is_ok(), "[::1]:{port} still taken: {v6:?}");
        }
    }

    fn tempdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("thurm-forward-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rewrites_keep_path_query_and_fragment() {
        assert_eq!(
            rewrite("http://localhost:5173/app/?q=1#top", 5174).as_deref(),
            Some("http://localhost:5174/app/?q=1#top")
        );
        assert_eq!(
            rewrite("https://127.0.0.1:8443", 9000).as_deref(),
            Some("https://127.0.0.1:9000")
        );
        assert_eq!(
            rewrite("http://[::1]:3000/x", 3000).as_deref(),
            Some("http://127.0.0.1:3000/x")
        );
        assert_eq!(
            rewrite("http://0.0.0.0:8000?a", 8001).as_deref(),
            Some("http://127.0.0.1:8001?a")
        );
        assert_eq!(
            rewrite("HTTP://LocalHost/", 18080).as_deref(),
            Some("http://localhost:18080/")
        );
        assert_eq!(
            rewrite("http://me:pw@localhost:4000/a", 4001).as_deref(),
            Some("http://me:pw@localhost:4001/a")
        );
        assert_eq!(rewrite("http://example.com:80/", 80), None);
    }

    #[test]
    fn a_forward_takes_the_remote_ports_number_then_remembers_its_own() {
        let dir = tempdir("numbers");
        let f = forwards(&dir);
        // A free port's number: the forward listens on it.
        let free = private_port();
        let (a, new) = f.open("devbox", free, None).unwrap();
        assert!(new);
        assert_eq!(a.local, free);
        // The same host and port: the same forward.
        let (again, new) = f.open("devbox", free, None).unwrap();
        assert!(!new);
        assert_eq!(again, a);
        // Another host's same port can't have the number: the one remembered for it.
        let remembered = private_port();
        write_json(
            &dir.join("forwards.json"),
            &HashMap::from([(key("other", free), remembered)]),
        )
        .unwrap();
        let (b, _) = f.open("other", free, None).unwrap();
        assert_eq!(b.local, remembered);
        f.close(b.id).unwrap();
        f.close(a.id).unwrap();
        assert_free(a.local);
        assert_free(b.local);
        // While `free` is taken by something else, `other` gets that port again.
        let squatter = listen_soon((std::net::Ipv4Addr::LOCALHOST, free)).unwrap();
        let (b2, _) = f.open("other", free, None).unwrap();
        assert_eq!(b2.local, remembered);
        drop(squatter);
        // With no port remembered for it, a free one, and that one is remembered.
        let (c, _) = f.open("third", free, None).unwrap();
        assert!(c.local >= 1024);
        assert_eq!(f.remembered().get(&key("third", free)), Some(&c.local));
        f.close(c.id).unwrap();
        // A port asked for that is taken is an error, not another port.
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = held.local_addr().unwrap().port();
        assert!(f.open("devbox", 1, Some(taken)).is_err());
        f.close(b2.id).unwrap();
        assert!(f.list().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_port_held_for_a_moment_is_still_the_forwards() {
        let dir = tempdir("held-briefly");
        let f = forwards(&dir);
        // Held for a moment (as a process being started holds this one's sockets until it runs
        // its program): the forward gets the port when it is let go.
        let port = private_port();
        let holder = listen_soon((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        let letting_go = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(holder);
        });
        let (fw, _) = f.open("devbox", 7000, Some(port)).unwrap();
        assert_eq!(fw.local, port);
        letting_go.join().unwrap();
        f.close(fw.id).unwrap();
        // Held for good: refused, after the short wait.
        let port = private_port();
        let _holder = listen_soon((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        let started = Instant::now();
        assert!(f.open("devbox", 7001, Some(port)).is_err());
        assert!(started.elapsed() >= HELD_BRIEFLY);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_low_port_only_for_a_low_remote_port() {
        let dir = tempdir("low");
        let f = forwards(&dir);
        // Remembered below 1024 for a high port (a hand-edited file): not used.
        write_json(
            &dir.join("forwards.json"),
            &HashMap::from([(key("devbox", 1), 80u16)]),
        )
        .unwrap();
        let hold = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = hold.local_addr().unwrap().port();
        write_json(
            &dir.join("forwards.json"),
            &HashMap::from([(key("devbox", busy), 81u16)]),
        )
        .unwrap();
        let (fw, _) = f.open("devbox", busy, None).unwrap();
        assert!(fw.local >= 1024, "{fw:?}");
        f.close(fw.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_stops_listening() {
        let dir = tempdir("close");
        let f = forwards(&dir);
        let (fw, _) = f.open("devbox", 40123, Some(private_port())).unwrap();
        assert!(TcpStream::connect(("127.0.0.1", fw.local)).is_ok());
        f.close(fw.id).unwrap();
        // Its listeners are closed by the time `close` returns.
        assert_free(fw.local);
        assert!(f.close(fw.id).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_forward_closes_after_its_port_is_gone_for_a_while() {
        let dir = tempdir("gone");
        let f = forwards(&dir);
        let changes = Arc::new(Mutex::new(Vec::new()));
        let seen = changes.clone();
        f.on_change(move |c| seen.lock().push(c));
        let t0 = Instant::now();
        f.ports_changed_at(t0, "devbox", 1, vec![entry(5173)], true);
        let (listed, _) = f.open("devbox", 5173, Some(0)).unwrap();
        let (never, _) = f.open("devbox", 6000, Some(0)).unwrap();
        assert_eq!(f.known("devbox").len(), 1);

        // Gone from an incomplete list: no clock yet.
        f.ports_changed_at(t0, "devbox", 1, vec![], false);
        assert!(f.sweep(t0 + GONE_GRACE * 2).is_empty());
        // Gone from a complete one: closes after the grace, not before.
        let t1 = t0 + Duration::from_secs(1);
        f.ports_changed_at(t1, "devbox", 1, vec![], true);
        assert!(
            f.sweep(t1 + GONE_GRACE - Duration::from_millis(1))
                .is_empty()
        );
        // Back in the meantime: the clock stops.
        f.ports_changed_at(
            t1 + Duration::from_secs(5),
            "devbox",
            2,
            vec![entry(5173)],
            true,
        );
        assert!(f.sweep(t1 + GONE_GRACE * 3).is_empty());
        let t2 = t1 + Duration::from_secs(10);
        f.ports_changed_at(t2, "devbox", 2, vec![], true);
        let closed = f.sweep(t2 + GONE_GRACE);
        assert_eq!(closed, vec![listed.clone()]);
        // A port no pane ever listed stays until closed by hand.
        assert_eq!(f.list(), vec![never.clone()]);
        let log = changes.lock().clone();
        assert!(log.contains(&Change::Closed {
            forward: listed,
            why: "gone".into()
        }));
        f.close(never.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_open_connection_holds_a_gone_forward() {
        let dir = tempdir("held");
        let f = forwards(&dir);
        let t0 = Instant::now();
        f.ports_changed_at(t0, "devbox", 1, vec![entry(7000)], true);
        let (fw, _) = f.open("devbox", 7000, Some(0)).unwrap();
        f.ports_changed_at(t0, "devbox", 1, vec![], true);
        f.inner.lock().open[&fw.id]
            .active
            .fetch_add(1, Ordering::AcqRel);
        assert!(f.sweep(t0 + GONE_GRACE).is_empty());
        f.inner.lock().open[&fw.id]
            .active
            .fetch_sub(1, Ordering::AcqRel);
        assert_eq!(f.sweep(t0 + GONE_GRACE), vec![fw]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_explicit_local_port_is_not_swapped_for_the_existing_one() {
        let dir = tempdir("preferred");
        let f = forwards(&dir);
        let (fw, _) = f.open("devbox", 7200, Some(0)).unwrap();
        // The same ask, or any port: the forward there is.
        assert_eq!(f.open("devbox", 7200, None).unwrap(), (fw.clone(), false));
        assert_eq!(
            f.open("devbox", 7200, Some(0)).unwrap(),
            (fw.clone(), false)
        );
        assert_eq!(
            f.open("devbox", 7200, Some(fw.local)).unwrap(),
            (fw.clone(), false)
        );
        // Another port asked for: an error naming the one in use, not that one quietly.
        let other = if fw.local == 65535 {
            65534
        } else {
            fw.local + 1
        };
        let e = f.open("devbox", 7200, Some(other)).unwrap_err();
        assert!(e.contains(&format!("localhost:{}", fw.local)), "{e}");
        f.close(fw.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_incomplete_list_stops_the_clock() {
        let dir = tempdir("incomplete");
        let f = forwards(&dir);
        let t0 = Instant::now();
        f.ports_changed_at(t0, "devbox", 1, vec![entry(5173)], true);
        let (fw, _) = f.open("devbox", 5173, Some(0)).unwrap();
        // Gone from a complete list: the clock starts.
        f.ports_changed_at(t0, "devbox", 1, vec![], true);
        // Then a list that could not be read whole: the port may still be there.
        f.ports_changed_at(t0 + Duration::from_secs(1), "devbox", 2, vec![], false);
        assert!(f.sweep(t0 + GONE_GRACE * 3).is_empty());
        // Complete again and still gone: the clock starts over from there.
        let t1 = t0 + GONE_GRACE * 3;
        f.ports_changed_at(t1, "devbox", 2, vec![], true);
        assert!(
            f.sweep(t1 + GONE_GRACE - Duration::from_millis(1))
                .is_empty()
        );
        assert_eq!(f.sweep(t1 + GONE_GRACE), vec![fw]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reconnected_host_starts_from_the_lists_it_sends_a_joiner() {
        let dir = tempdir("rejoin");
        let f = forwards(&dir);
        let t0 = Instant::now();
        f.ports_changed_at(t0, "devbox", 1, vec![entry(5173)], true);
        f.ports_changed_at(t0, "devbox", 2, vec![entry(8080)], true);
        let (fw, _) = f.open("devbox", 5173, Some(0)).unwrap();
        // The connection drops: nothing is known of the host's ports, and nothing closes.
        f.host_disconnected("devbox");
        assert!(f.known("devbox").is_empty());
        assert!(f.sweep(t0 + GONE_GRACE * 3).is_empty());
        // Back: pane 1 ended while it was away (no event will ever say so). The daemon sends
        // the joining app every pane's list, the empty ones too.
        let t1 = t0 + Duration::from_secs(60);
        f.ports_changed_at(t1, "devbox", 2, vec![entry(8080)], true);
        f.ports_changed_at(t1, "devbox", 3, vec![], true);
        assert_eq!(
            f.known("devbox")
                .iter()
                .map(|k| k.entry.port)
                .collect::<Vec<_>>(),
            [8080]
        );
        assert!(
            f.sweep(t1 + GONE_GRACE - Duration::from_millis(1))
                .is_empty()
        );
        assert_eq!(f.sweep(t1 + GONE_GRACE), vec![fw]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_forward_keeps_the_link_it_was_opened_for() {
        let dir = tempdir("link");
        let f = forwards(&dir);
        let (fw, _) = f.open("devbox", 8443, Some(0)).unwrap();
        assert_eq!(f.list()[0].link, None);
        // Opened again for a link: the forward there, with that link.
        let (again, new) = f
            .open_for("devbox", 8443, None, Some("https://localhost:8443/app?x=1"))
            .unwrap();
        assert!(!new);
        assert_eq!(again.id, fw.id);
        let listed = f.list().remove(0);
        assert_eq!(
            listed.link.as_deref(),
            Some("https://localhost:8443/app?x=1")
        );
        assert_eq!(
            rewrite(listed.link.as_deref().unwrap(), listed.local).unwrap(),
            format!("https://localhost:{}/app?x=1", listed.local)
        );
        f.close(fw.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_first_change_lists_the_link_a_forward_opens_at() {
        let dir = tempdir("opened-link");
        let f = forwards(&dir);
        // What a listener of changes reads from the list as each change arrives.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (theirs, list) = (seen.clone(), f.clone());
        f.on_change(move |c| {
            let links: Vec<Option<String>> = list.list().into_iter().map(|f| f.link).collect();
            theirs.lock().push((c, links));
        });
        let link = "https://localhost:8443/app";
        let (fw, new) = f.open_for("devbox", 8443, Some(0), Some(link)).unwrap();
        assert!(new);
        assert_eq!(fw.link.as_deref(), Some(link));
        {
            let log = seen.lock();
            assert_eq!(log.len(), 1);
            assert!(
                matches!(&log[0].0, Change::Opened { forward } if forward.link.as_deref() == Some(link))
            );
            assert_eq!(log[0].1, vec![Some(link.to_owned())]);
        }
        // Opened again for the same link: nothing new to say.
        let (again, new) = f.open_for("devbox", 8443, None, Some(link)).unwrap();
        assert!(!new);
        assert_eq!(again, fw);
        assert_eq!(seen.lock().len(), 1);
        // For another link: the forward takes it, and says so.
        let other = "https://localhost:8443/admin";
        let (again, _) = f.open_for("devbox", 8443, None, Some(other)).unwrap();
        assert_eq!(again.link.as_deref(), Some(other));
        {
            let log = seen.lock();
            assert_eq!(log.len(), 2);
            assert!(
                matches!(&log[1].0, Change::Linked { forward } if forward.link.as_deref() == Some(other))
            );
            assert_eq!(log[1].1, vec![Some(other.to_owned())]);
        }
        f.close(fw.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ipv6_loopback() -> bool {
        TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).is_ok()
    }

    #[test]
    fn a_forward_listens_on_both_loopbacks() {
        if !ipv6_loopback() {
            eprintln!("note: no IPv6 loopback here; skipped");
            return;
        }
        let dir = tempdir("both");
        let f = forwards(&dir);
        let (fw, _) = f.open("devbox", 7300, Some(private_port())).unwrap();
        assert!(TcpStream::connect(("127.0.0.1", fw.local)).is_ok());
        assert!(TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, fw.local)).is_ok());
        f.close(fw.id).unwrap();
        // Both stop with it, by the time `close` returns.
        assert_free(fw.local);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Takes the listeners of an open forward away and leaves it in the list, as iOS does to an
    /// app that was in the background.
    fn lose_listeners(f: &Forwards, id: u64) {
        let loops = f.inner.lock().open[&id].loops.clone();
        for l in &loops {
            l.retired.store(true, Ordering::Release);
        }
        let used = if ipv6_loopback() { 2 } else { 1 };
        while loops[..used].iter().any(|l| !l.ended.load(Ordering::Acquire)) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_forward_whose_listeners_are_gone_listens_again() {
        let dir = tempdir("dead");
        let f = forwards(&dir);
        let port = private_port();
        let link = "https://localhost:7310/a";
        let (fw, _) = f.open_for("devbox", 7310, Some(port), Some(link)).unwrap();
        for _ in 0..2 {
            lose_listeners(&f, fw.id);
            assert!(TcpStream::connect(("127.0.0.1", port)).is_err());

            let (again, new) = f.open("devbox", 7310, None).unwrap();
            assert_eq!((again.id, again.local, new), (fw.id, port, false));
            assert_eq!(again.link.as_deref(), Some(link));
            assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());
            if ipv6_loopback() {
                assert!(TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, port)).is_ok());
            }
        }
        f.close(fw.id).unwrap();
        assert_free(port);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sign_in_on_a_forward_that_lost_its_listeners_does_not_own_it() {
        let dir = tempdir("dead-sign-in");
        let f = forwards(&dir);
        let port = private_port();
        let (fw, _) = f.open("devbox", port, Some(port)).unwrap();
        lose_listeners(&f, fw.id);
        let (again, new) = f.open_temporary("devbox", port, Some(port)).unwrap();
        assert_eq!((again.id, new), (fw.id, false), "the caller closes what is new");
        assert!(f.inner.lock().open[&fw.id].temporary.is_none());

        // The port went to another program: the sign-in fails and the forward stays.
        lose_listeners(&f, fw.id);
        let _other = listen_soon((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        assert!(f.open_temporary("devbox", port, Some(port)).is_err());
        assert_eq!(f.list().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_loop_that_gets_no_time_to_run_is_not_a_lost_listener() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        // Its loop neither takes the connection nor says that it looked.
        let this = Loop::default();
        assert!(still_listens(0, port, &this));
        let (_, from) = listener.accept().unwrap();
        assert!(this.probes.lock().contains_key(&from), "the loop drops it when it gets to it");
    }

    #[test]
    fn closing_waits_for_a_listener_being_bound_again() {
        let dir = tempdir("close-relisten");
        let f = forwards(&dir);
        let port = private_port();
        let (fw, _) = f.open("devbox", 7316, Some(port)).unwrap();
        lose_listeners(&f, fw.id);
        let (at_hook, reached) = std::sync::mpsc::channel();
        let (go_on, wait) = std::sync::mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        *f.before_relisten.lock() = Some(Box::new(move || {
            at_hook.send(()).unwrap();
            wait.lock().recv().unwrap();
        }));
        let opening = {
            let f = f.clone();
            std::thread::spawn(move || {
                f.revive("devbox", 7316, Loopback::Any, f.epoch("devbox"), false, None)
            })
        };
        reached.recv().unwrap();
        let closing = {
            let f = f.clone();
            std::thread::spawn(move || f.close(fw.id).unwrap())
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(!closing.is_finished(), "the port is still held");
        go_on.send(()).unwrap();
        closing.join().unwrap();
        opening.join().unwrap().unwrap();
        assert_free(port);
        assert!(f.list().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_loop_whose_socket_is_no_listener_ends() {
        use std::os::fd::{FromRawFd, OwnedFd};
        let dir = tempdir("no-listener");
        let f = forwards(&dir);
        let (fw, _) = f.open("devbox", 7317, Some(0)).unwrap();
        // Bound, and never told to listen.
        let bound = unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            assert!(fd >= 0);
            TcpListener::from(OwnedFd::from_raw_fd(fd))
        };
        let live: Live = Arc::new((Mutex::new(1), Default::default()));
        let loops: Loops = Default::default();
        let shared = Shared {
            stop: Default::default(),
            active: Default::default(),
            conns: Default::default(),
            live: live.clone(),
            loops: loops.clone(),
        };
        f.accept_loop(bound, "devbox".into(), fw.clone(), shared);
        assert!(loops[0].ended.load(Ordering::Acquire));
        assert_eq!(*live.0.lock(), 0);
        f.close(fw.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_live_forward_is_reused_without_a_connection_to_the_host() {
        let dir = tempdir("probe");
        let dials = Arc::new(AtomicUsize::new(0));
        let counted = dials.clone();
        let f = Forwards::new(dir.join("forwards.json"), move |h| {
            counted.fetch_add(1, Ordering::SeqCst);
            PathBuf::from(format!("/nonexistent/{h}.sock"))
        });
        // Ports of the system's choice: other tests connect to the private ones to see if they
        // are free, and here every connection counts.
        let (fw, _) = f.open("devbox", 7311, Some(0)).unwrap();
        let sign_in = {
            let free = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            free.local_addr().unwrap().port()
        };
        let (temp, _) = f
            .open_temporary("devbox", sign_in, Some(sign_in))
            .unwrap();
        for _ in 0..3 {
            assert_eq!(f.open("devbox", 7311, None).unwrap().0.id, fw.id);
            let again = f.open_temporary("devbox", sign_in, Some(sign_in)).unwrap();
            assert_eq!(again.0.id, temp.id);
        }
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(dials.load(Ordering::SeqCst), 0);
        assert_eq!(f.probed.load(Ordering::SeqCst), 3, "only the ordinary one is checked");
        {
            let g = f.inner.lock();
            let state = g.open[&temp.id].temporary.as_ref().unwrap();
            assert!(state.served_at.is_none() && state.refused_since.is_none());
        }
        // A real client still gets through to the host.
        let _client = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while dials.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the connection was not carried");
            std::thread::sleep(Duration::from_millis(10));
        }
        f.close(fw.id).unwrap();
        f.close(temp.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_port_another_program_took_is_not_mistaken_for_the_forward() {
        let dir = tempdir("taken-over");
        let f = forwards(&dir);
        let port = private_port();
        let (fw, _) = f.open("devbox", 7313, Some(port)).unwrap();
        lose_listeners(&f, fw.id);
        let _other = listen_soon((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        let _other_v6 = ipv6_loopback()
            .then(|| listen_soon((std::net::Ipv6Addr::LOCALHOST, port)).unwrap());

        let (again, new) = f.open("devbox", 7313, None).unwrap();
        assert!(new);
        assert_ne!(again.local, port);
        f.close(again.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn requests_at_once_get_the_same_forward_listening_again() {
        let dir = tempdir("dead-race");
        let f = forwards(&dir);
        let port = private_port();
        let (fw, _) = f.open("devbox", 7314, Some(port)).unwrap();
        lose_listeners(&f, fw.id);
        let opened: Vec<_> = (0..8)
            .map(|_| {
                let f = f.clone();
                std::thread::spawn(move || f.open("devbox", 7314, Some(port)).unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        assert!(
            opened
                .iter()
                .all(|(o, new)| (o.id, o.local, *new) == (fw.id, port, false))
        );
        f.close(fw.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_request_that_is_refused_leaves_a_dead_forward_alone() {
        let dir = tempdir("dead-refused");
        let f = Forwards::with_provider(
            dir.join("forwards.json"),
            Arc::new(ClientRegistryProvider::new()),
        );
        let port = private_port();
        let (fw, _) = f.open("devbox", port, Some(port)).unwrap();
        lose_listeners(&f, fw.id);
        let e = f
            .open_temporary_at_since_for_epoch(
                "devbox",
                port,
                Some(port),
                Loopback::Any,
                None,
                f.epoch("devbox"),
                Some(99),
            )
            .unwrap_err();
        assert_eq!(e, "not connected");
        assert_eq!(f.list().iter().map(|f| f.id).collect::<Vec<_>>(), [fw.id]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_port_another_program_holds_on_ipv6_is_not_taken() {
        if !ipv6_loopback() {
            eprintln!("note: no IPv6 loopback here; skipped");
            return;
        }
        let dir = tempdir("v6-held");
        let f = forwards(&dir);
        // A program on this Mac listening on [::1] only (as a dev server on `localhost` may),
        // on a port whose 127.0.0.1 is free: a browser trying [::1] first would reach it. The
        // port is private to this test, so its 127.0.0.1 stays free: what keeps the forward off
        // it is the listener on [::1] alone.
        let port = private_port();
        let held = listen_soon((std::net::Ipv6Addr::LOCALHOST, port)).unwrap();
        let (fw, _) = f.open("devbox", port, None).unwrap();
        assert_ne!(fw.local, port, "the forward took a port held on [::1]");
        let e = f.open("other", port, Some(port)).unwrap_err();
        assert!(e.contains("[::1]"), "{e}");
        f.close(fw.id).unwrap();
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_turned_off_host_has_no_forwards() {
        let cfg = thurm_config::Config::parse(
            "[[remote]]\nname = \"on\"\nhost = \"a\"\n[[remote]]\nname = \"off\"\nhost = \"b\"\nenabled = false\n",
        )
        .unwrap();
        assert!(forwardable(cfg.remote("on").unwrap()).is_ok());
        let e = forwardable(cfg.remote("off").unwrap()).unwrap_err();
        assert!(e.contains("turned off"), "{e}");
    }

    #[test]
    fn a_swept_forward_is_checked_again_before_it_closes() {
        let dir = tempdir("sweep-race");
        let f = forwards(&dir);
        let t0 = Instant::now();
        f.ports_changed_at(t0, "devbox", 1, vec![entry(5173)], true);
        let (fw, _) = f.open("devbox", 5173, Some(0)).unwrap();
        f.ports_changed_at(t0, "devbox", 1, vec![], true);
        // Found due, then the port comes back before the close: it stays.
        let back = f.clone();
        *f.before_close.lock() = Some(Box::new(move || {
            back.ports_changed_at(t0, "devbox", 1, vec![entry(5173)], true)
        }));
        assert!(f.sweep(t0 + GONE_GRACE).is_empty());
        assert_eq!(f.list().len(), 1);
        // Found due, then a connection is taken before the close: it stays too.
        f.ports_changed_at(t0, "devbox", 1, vec![], true);
        let busy = f.clone();
        let id = fw.id;
        *f.before_close.lock() = Some(Box::new(move || {
            let g = busy.inner.lock();
            assert!(reserve(&g.open[&id].active, MAX_CONNECTIONS));
        }));
        assert!(f.sweep(t0 + GONE_GRACE).is_empty());
        assert_eq!(f.list().len(), 1);
        // Nothing in between: it closes.
        *f.before_close.lock() = None;
        f.inner.lock().open[&id]
            .active
            .fetch_sub(1, Ordering::AcqRel);
        assert_eq!(f.sweep(t0 + GONE_GRACE), vec![fw]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_connection_cap_holds_against_racing_listeners() {
        let active = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(std::sync::Barrier::new(32));
        let admitted: usize = (0..32)
            .map(|_| {
                let (active, start) = (active.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    (0..100).filter(|_| reserve(&active, 10)).count()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .sum();
        assert_eq!(admitted, 10);
        assert_eq!(active.load(Ordering::Acquire), 10);
    }

    #[test]
    fn a_moved_host_loses_its_forwards_and_its_connection() {
        let dir = tempdir("moved");
        let f = forwards(&dir);
        let (a, _) = f.open("devbox", 7400, Some(0)).unwrap();
        let (b, _) = f.open("pi", 7400, Some(0)).unwrap();
        f.ports_changed_at(Instant::now(), "devbox", 1, vec![entry(7400)], true);
        f.host_moved("devbox");
        assert_eq!(f.list(), vec![b.clone()]);
        assert!(f.close(a.id).is_err());
        assert!(f.known("devbox").is_empty());
        assert!(!f.connected("devbox"));
        f.close(b.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_open_checked_before_a_move_is_refused_after_it() {
        let dir = tempdir("open-race");
        let f = forwards(&dir);
        let tunnel = f.host_started("devbox");
        f.host_connected("devbox", tunnel, 0);
        // A forward is checked against devbox's old destination; then devbox is pointed
        // elsewhere before it opens.
        let since = f.epoch("devbox");
        f.host_moved("devbox");
        let e = f
            .open_since("devbox", 7500, Some(0), None, since)
            .unwrap_err();
        assert!(e.contains("pointed elsewhere"), "{e}");
        assert!(f.list().is_empty());
        // Checked after the move, before the tunnel reaches the new destination: refused too.
        let since = f.epoch("devbox");
        f.await_settings("devbox", 3);
        let e = f
            .open_since("devbox", 7500, Some(0), None, since)
            .unwrap_err();
        assert!(e.contains("reconnecting"), "{e}");
        // A connection still on older settings opens nothing.
        f.host_connected("devbox", tunnel, 2);
        assert!(f.open_since("devbox", 7500, Some(0), None, since).is_err());
        // One with the new settings does.
        f.host_connected("devbox", tunnel, 3);
        let (fw, _) = f.open_since("devbox", 7500, Some(0), None, since).unwrap();
        // Other hosts never waited.
        let (other, _) = f.open("pi", 7500, Some(0)).unwrap();
        f.close(fw.id).unwrap();
        f.close(other.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_connection_reported_before_its_settings_still_opens_the_host() {
        let dir = tempdir("settle-order");
        let f = forwards(&dir);
        let tunnel = f.host_started("devbox");
        f.host_moved("devbox");
        f.host_connected("devbox", tunnel, 1);
        assert!(
            f.open("devbox", 7600, Some(0)).is_err(),
            "settings not known yet"
        );
        f.await_settings("devbox", 1);
        let (fw, _) = f.open("devbox", 7600, Some(0)).unwrap();
        f.close(fw.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_replaced_tunnel_does_not_speak_for_the_new_one() {
        let dir = tempdir("tunnel-token");
        let f = forwards(&dir);
        let old = f.host_started("devbox");
        f.host_connected("devbox", old, 0);
        let (fw, _) = f.open("devbox", 7700, Some(0)).unwrap();
        f.close(fw.id).unwrap();
        // Every tunnel restarted: the old one, still stopping, says it is connected.
        let since = f.epoch("devbox");
        let new = f.host_started("devbox");
        assert!(f.open_since("devbox", 7700, Some(0), None, since).is_err());
        f.host_connected("devbox", old, 5);
        assert!(
            f.open("devbox", 7700, Some(0)).is_err(),
            "the old tunnel opened the host"
        );
        // The new one connects: forwards open again.
        f.host_connected("devbox", new, 0);
        let (fw, _) = f.open("devbox", 7700, Some(0)).unwrap();
        f.close(fw.id).unwrap();
        // A host removed while a forward to it was being checked: refused when it gets there.
        let since = f.epoch("devbox");
        f.retain_hosts(&[]);
        assert!(f.open_since("devbox", 7700, Some(0), None, since).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forwards_opened_at_once_are_all_remembered() {
        let dir = tempdir("remember");
        // Forwards of their own, as two processes (the app, the CLI) would have, and threads.
        let all: Vec<std::thread::JoinHandle<()>> = (0..16u16)
            .map(|i| {
                let f = forwards(&dir);
                std::thread::spawn(move || f.remember("devbox", 9000 + i, Loopback::Any, 20000 + i))
            })
            .collect();
        for t in all {
            t.join().unwrap();
        }
        let kept = forwards(&dir).remembered();
        for i in 0..16u16 {
            assert_eq!(
                kept.get(&key("devbox", 9000 + i)),
                Some(&(20000 + i)),
                "{kept:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_sweep_never_spins() {
        assert_eq!(sweep_tick(Duration::ZERO), Duration::from_millis(10));
        assert_eq!(
            sweep_tick(Duration::from_millis(300)),
            Duration::from_millis(300)
        );
        assert_eq!(sweep_tick(GONE_GRACE), Duration::from_secs(1));
    }

    #[test]
    fn a_closed_forward_is_gone_by_its_id() {
        let dir = tempdir("get");
        let f = forwards(&dir);
        let (fw, _) = f.open("devbox", 7900, Some(0)).unwrap();
        assert_eq!(f.get(fw.id), Some(fw.clone()));
        f.close(fw.id).unwrap();
        assert_eq!(f.get(fw.id), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_forward_closed_while_being_reused_is_not_handed_out() {
        let dir = tempdir("reuse-race");
        let f = forwards(&dir);
        let (first, _) = f.open("devbox", 7800, Some(0)).unwrap();
        // Opened again; just before the existing forward is taken, it closes (a move, a close,
        // the sweep).
        let closer = f.clone();
        let id = first.id;
        *f.before_reuse.lock() = Some(Box::new(move || {
            let _ = closer.close(id);
        }));
        let (got, new) = f
            .open_for("devbox", 7800, Some(0), Some("http://localhost:7800/"))
            .unwrap();
        *f.before_reuse.lock() = None;
        // Not the closed one: a forward that is open, and listening where it says.
        assert!(new, "the closed forward was handed out: {got:?}");
        assert_ne!(got.id, first.id);
        assert_eq!(f.list(), vec![got.clone()]);
        assert!(TcpStream::connect(("127.0.0.1", got.local)).is_ok());
        // Reused while open: the same one, with the link, in one step.
        let (again, new) = f
            .open_for("devbox", 7800, None, Some("http://localhost:7800/x"))
            .unwrap();
        assert!(!new);
        assert_eq!(again.id, got.id);
        assert_eq!(f.list()[0].link.as_deref(), Some("http://localhost:7800/x"));
        f.close(got.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_stops_its_listeners_without_the_wake_connection() {
        let dir = tempdir("no-wake");
        let f = forwards(&dir);
        f.no_wake.store(true, Ordering::Relaxed);
        let port = private_port();
        let (fw, _) = f.open("devbox", 7350, Some(port)).unwrap();
        let started = Instant::now();
        f.close(fw.id).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_free(port);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_host_is_still_connecting_a_moved_one_reconnecting() {
        let dir = tempdir("messages");
        let f = forwards(&dir);
        let tunnel = f.host_started("devbox");
        let e = f.open("devbox", 7360, Some(0)).unwrap_err();
        assert!(e.contains("still connecting"), "{e}");
        f.host_connected("devbox", tunnel, 0);
        f.host_moved("devbox");
        let e = f.open("devbox", 7360, Some(0)).unwrap_err();
        assert!(e.contains("new address"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_open_file_limit_is_raised_for_forwards() {
        raise_open_file_limit();
        let mut l = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) }, 0);
        assert!(
            l.rlim_cur >= l.rlim_max.min(OPEN_FILES),
            "{} of {}",
            l.rlim_cur,
            l.rlim_max
        );
    }

    #[test]
    fn a_host_back_with_no_pane_lets_its_forwards_close() {
        let dir = tempdir("no-panes");
        let f = forwards(&dir);
        let t0 = Instant::now();
        f.ports_changed_at(t0, "devbox", 1, vec![entry(5173)], true);
        let (fw, _) = f.open("devbox", 5173, Some(0)).unwrap();
        // Away; its last pane closed meanwhile. Back with no pane: no list will ever come.
        f.host_disconnected("devbox");
        let t1 = t0 + Duration::from_secs(60);
        f.host_panes_at(t1, "devbox", &[]);
        assert!(
            f.sweep(t1 + GONE_GRACE - Duration::from_millis(1))
                .is_empty()
        );
        assert_eq!(f.sweep(t1 + GONE_GRACE), vec![fw]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_host_back_keeps_the_lists_of_its_panes_and_drops_the_others() {
        let dir = tempdir("some-panes");
        let f = forwards(&dir);
        let t0 = Instant::now();
        let (fw, _) = f.open("devbox", 5173, Some(0)).unwrap();
        // Lists of panes 2 and 3 (the joiner's lists came first); the host has pane 2 only.
        f.ports_changed_at(t0, "devbox", 2, vec![entry(5173)], true);
        f.ports_changed_at(t0, "devbox", 3, vec![entry(9000)], true);
        f.host_panes_at(t0, "devbox", &[2]);
        assert_eq!(
            f.known("devbox")
                .iter()
                .map(|k| k.entry.port)
                .collect::<Vec<_>>(),
            [5173]
        );
        // Pane 2 still lists the forward's port: no clock.
        assert!(f.sweep(t0 + GONE_GRACE * 3).is_empty());
        f.close(fw.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_host_back_waits_for_its_live_panes_first_lists() {
        let dir = tempdir("unread-panes");
        let f = forwards(&dir);
        let t0 = Instant::now();
        f.ports_changed_at(t0, "devbox", 2, vec![entry(5173)], true);
        let (fw, _) = f.open("devbox", 5173, Some(0)).unwrap();
        f.host_disconnected("devbox");
        // Back with pane 2, whose first list is late: what it listens on is unknown, no clock.
        let t1 = t0 + Duration::from_secs(60);
        f.host_panes_at(t1, "devbox", &[2]);
        assert!(f.sweep(t1 + GONE_GRACE * 3).is_empty());
        // Its list comes without the port: now the clock starts.
        let t2 = t1 + GONE_GRACE * 3;
        f.ports_changed_at(t2, "devbox", 2, vec![], true);
        assert!(
            f.sweep(t2 + GONE_GRACE - Duration::from_millis(1))
                .is_empty()
        );
        assert_eq!(f.sweep(t2 + GONE_GRACE), vec![fw]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_first_list_before_the_pane_set_still_counts() {
        let dir = tempdir("list-first");
        let f = forwards(&dir);
        let t0 = Instant::now();
        f.ports_changed_at(t0, "devbox", 2, vec![entry(5173)], true);
        let (fw, _) = f.open("devbox", 5173, Some(0)).unwrap();
        f.host_disconnected("devbox");
        // Back: pane 2's first list (empty) comes before the app has listed the host's panes.
        let t1 = t0 + Duration::from_secs(60);
        f.ports_changed_at(t1, "devbox", 2, vec![], true);
        f.host_panes_at(t1, "devbox", &[2]);
        assert_eq!(f.sweep(t1 + GONE_GRACE), vec![fw]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_taken_remote_port_number_costs_no_wait() {
        let dir = tempdir("no-wait");
        let f = forwards(&dir);
        // The remote port's number is this Mac's own (a local dev server's): straight to another.
        let port = private_port();
        let _local_server = listen_soon((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        let started = Instant::now();
        let (fw, _) = f.open("devbox", port, None).unwrap();
        assert!(started.elapsed() < HELD_BRIEFLY, "{:?}", started.elapsed());
        assert_ne!(fw.local, port);
        f.close(fw.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moving_a_host_does_not_wait_for_its_forwards_listeners() {
        let dir = tempdir("move-fast");
        let f = forwards(&dir);
        // Its listeners stop only at their next tick, with no connection to wake them.
        f.no_wake.store(true, Ordering::Relaxed);
        let port = private_port();
        let (fw, _) = f.open("devbox", 7370, Some(port)).unwrap();
        let started = Instant::now();
        f.host_moved("devbox");
        assert!(
            started.elapsed() < ACCEPT_TICK / 2,
            "host_moved waited {:?}",
            started.elapsed()
        );
        // Gone at once, and its port free soon after.
        assert!(f.list().is_empty());
        assert!(f.close(fw.id).is_err());
        assert_free(port);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removed_hosts_lose_their_forwards() {
        let dir = tempdir("hosts");
        let f = forwards(&dir);
        let (a, _) = f.open("devbox", 7100, Some(0)).unwrap();
        let (b, _) = f.open("pi", 7100, Some(0)).unwrap();
        f.retain_hosts(&["pi"]);
        assert_eq!(f.list(), vec![b.clone()]);
        assert!(f.close(a.id).is_err());
        f.close(b.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn connected_mock_client(with_streams_cap: bool) -> Arc<Client> {
        use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};
        let (ours, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            while let Ok(Some(frame)) = codec::read_frame(&mut peer) {
                let env: Envelope = codec::decode(&frame).unwrap();
                let result = match env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: if with_streams_cap {
                            thurm_proto::CAPABILITIES
                                .iter()
                                .map(|c| (*c).to_owned())
                                .collect()
                        } else {
                            vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()]
                        },
                    }),
                    _ => Ok(Response::Ok),
                };
                let msg = ServerMessage::Response { id: env.id, result };
                if peer.write_all(&codec::encode(&msg).unwrap()).is_err() {
                    break;
                }
            }
        });
        Client::from_stream(ours, "test", false, &[], |_| {}, || {}).unwrap()
    }

    #[test]
    fn client_registry_provider_checks_epoch_and_clear_moving() {
        let dir = tempdir("registry");
        let registry = Arc::new(ClientRegistryProvider::new());
        let f = Forwards::with_provider(dir.join("forwards.json"), registry.clone());

        let c1 = connected_mock_client(true);
        let c2 = connected_mock_client(true);
        let opener: Arc<dyn StreamOpener> = Arc::new(UnixSocketOpener(dir.join("unused.sock")));

        registry.attach(
            "mac",
            Endpoint {
                client: c1.clone(),
                opener: opener.clone(),
                epoch: 10,
            },
        );
        assert!(f.connected("mac"));
        f.check("mac").unwrap();

        // Stale epoch does not detach epoch 10.
        assert!(!registry.detach_if_epoch("mac", 9));
        assert!(f.connected("mac"));

        // Reattach newer epoch 20, then ensure on_disconnect_epoch(10) is a no-op.
        registry.attach_if_newer(
            "mac",
            Endpoint {
                client: c2.clone(),
                opener: opener.clone(),
                epoch: 20,
            },
        );
        // Older epoch must not overwrite newer epoch.
        registry.attach_if_newer(
            "mac",
            Endpoint {
                client: c1,
                opener: opener.clone(),
                epoch: 15,
            },
        );
        assert_eq!(registry.get("mac").unwrap().epoch, 20);
        assert!(!registry.on_disconnect_epoch("mac", 10));
        assert!(f.connected("mac"));

        // Matching epoch detaches cleanly.
        assert!(registry.on_disconnect_epoch("mac", 20));
        assert!(!f.connected("mac"));
        assert!(f.check("mac").is_err());

        // Missing CAP_STREAMS fails check cleanly.
        let old_cli = connected_mock_client(false);
        registry.attach(
            "old",
            Endpoint {
                client: old_cli,
                opener: opener.clone(),
                epoch: 30,
            },
        );
        assert!(f.check("old").unwrap_err().contains("too old"));

        // host_moved removes endpoint and sets moving; clear_moving unlocks reopen after reattach.
        registry.attach(
            "mac",
            Endpoint {
                client: c2.clone(),
                opener: opener.clone(),
                epoch: 40,
            },
        );
        let (fw, _) = f.open("mac", 5173, Some(0)).unwrap();
        f.host_moved("mac");
        assert!(registry.get("mac").is_none());
        assert!(f.open("mac", 5173, Some(0)).is_err());
        registry.attach(
            "mac",
            Endpoint {
                client: c2,
                opener,
                epoch: 41,
            },
        );
        f.clear_moving("mac");
        let (fw2, _) = f.open("mac", 5173, Some(0)).unwrap();
        assert_ne!(fw.id, fw2.id);
        f.close(fw2.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_agent_socket_validation_and_export_formatting() {
        let id = "0123456789abcdef";
        let good = format!("/run/user/1000/thurm-agent/{id}.sock");
        assert!(validate_remote_agent_socket_path(&good, id).is_ok());
        assert_eq!(
            format_ssh_auth_sock_export(&good).unwrap(),
            format!("export SSH_AUTH_SOCK='{good}'")
        );

        for bad in [
            "relative/0123456789abcdef.sock",
            "/tmp/other.sock",
            "/tmp/0123456789abcdef.sock:80",
            "/tmp/has space/0123456789abcdef.sock",
            "/tmp/has'quote/0123456789abcdef.sock",
            "/tmp/has\"quote/0123456789abcdef.sock",
            "/tmp/has\nnewline/0123456789abcdef.sock",
            "/tmp/${AWS_SECRET_ACCESS_KEY}/0123456789abcdef.sock",
            "/tmp/100%/0123456789abcdef.sock",
            "/tmp/a\\b/0123456789abcdef.sock",
            "/tmp/../0123456789abcdef.sock",
        ] {
            assert!(
                validate_remote_agent_socket_path(bad, id).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn ssh_agent_forward_fails_closed_on_missing_or_unsafe_local_socket() {
        let dir = PathBuf::from(format!("/tmp/thurm-fwd-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();

        let ssh = crate::Ssh::new("never-reached.invalid").unwrap();
        let missing = dir.join("missing.sock");
        let err = SshAgentForward::start(
            &ssh,
            thurm_config::SshAgent::Custom,
            missing.to_str().unwrap(),
        )
        .err()
        .unwrap();
        assert!(err.contains("not found"), "{err}");

        let regular = dir.join("not-a-sock");
        std::fs::write(&regular, b"x").unwrap();
        let err = SshAgentForward::start(
            &ssh,
            thurm_config::SshAgent::Custom,
            regular.to_str().unwrap(),
        )
        .err()
        .unwrap();
        assert!(err.contains("not a Unix domain socket"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_agent_scripts_have_no_single_quotes_or_backslashes() {
        for script in [
            PREPARE_REMOTE_AGENT_SOCKET,
            WAIT_REMOTE_AGENT_SOCKET,
            CLEANUP_REMOTE_AGENT_SOCKET,
        ] {
            assert!(crate::ssh::quote(script).is_ok(), "bad script: {script}");
        }
    }

    #[test]
    fn forwardable_rejects_direct_hosts() {
        let r = thurm_config::RemoteConfig {
            name: "directbox".into(),
            host: "me@directbox".into(),
            mode: thurm_config::RemoteMode::Direct,
            forward_links: false,
            ..Default::default()
        };
        let err = forwardable(&r).unwrap_err();
        assert!(err.contains("direct"), "{err}");
    }

    #[test]
    fn temporary_forward_reuses_exact_port_preserves_user_forward_and_reports_conflicts() {
        let dir = tempdir("temp-reuse-conflict");
        let f = forwards(&dir)
            .with_grace(Duration::from_secs(30))
            .with_temp_grace(Duration::from_secs(2))
            .with_temp_idle_after_serve(Duration::from_secs(10))
            .with_temp_ttl(Duration::from_secs(60));

        // 1. Pre-existing user forward on exact port: reused cleanly without turning temporary.
        let p_user = private_port();
        let (user_fw, new) = f.open("devbox", p_user, Some(p_user)).unwrap();
        assert!(new);
        let (reused, new) = f.open_temporary("devbox", p_user, Some(p_user)).unwrap();
        assert!(!new);
        assert_eq!(reused.id, user_fw.id);
        assert_eq!(reused.local, p_user);
        // Sweeping far past temp_ttl must NEVER close the pre-existing user forward.
        let far_future = Instant::now() + Duration::from_secs(3600);
        assert!(f.sweep(far_future).is_empty());
        assert!(f.get(user_fw.id).is_some());

        // 2. Conflict: another host's forward holds `p_user` -> clear error naming port & owner.
        let err = f.open_temporary("other", p_user, Some(p_user)).unwrap_err();
        assert!(
            err.contains(&format!("localhost:{p_user}")) && err.contains("devbox"),
            "{err}"
        );

        // 3. Conflict: same `(host, remote_port)` already forwarded to a DIFFERENT local port.
        let p_other_remote = private_port();
        let p_other_local = private_port();
        let (diff_fw, _) = f
            .open("devbox", p_other_remote, Some(p_other_local))
            .unwrap();
        let err = f
            .open_temporary("devbox", p_other_remote, Some(p_other_remote))
            .unwrap_err();
        assert!(
            err.contains(&format!("localhost:{p_other_local}"))
                && err.contains(&p_other_remote.to_string()),
            "{err}"
        );

        // 4. Conflict: another local process holds the exact port -> fails closed (no random port).
        let p_busy = private_port();
        let _busy = listen_soon((std::net::Ipv4Addr::LOCALHOST, p_busy)).unwrap();
        let err = f.open_temporary("devbox", p_busy, Some(p_busy)).unwrap_err();
        assert!(err.contains(&format!("localhost:{p_busy}")), "{err}");
        // Omitting `preferred` on a temporary forward STILL enforces exact-port binding and fails closed!
        let err = f.open_temporary("devbox", p_busy, None).unwrap_err();
        assert!(err.contains(&format!("localhost:{p_busy}")), "{err}");

        // 4b. Explicit `local: 0` or a nonmatching `local` is rejected outright.
        let p_exact = private_port();
        let err = f.open_temporary("devbox", p_exact, Some(0)).unwrap_err();
        assert!(err.contains("exact local port"), "{err}");
        let p_wrong = private_port();
        let err = f
            .open_temporary("devbox", p_exact, Some(p_wrong))
            .unwrap_err();
        assert!(err.contains("exact local port"), "{err}");
        // Omitting `local` when free binds the exact remote port.
        let (exact_fw, new) = f.open_temporary("devbox", p_exact, None).unwrap();
        assert!(new);
        assert_eq!(exact_fw.local, p_exact);
        f.close(exact_fw.id).unwrap();

        // 5. Newly opened temporary forward binds exact port and does NOT overwrite forwards.json.
        let p_temp = private_port();
        let p_old_remembered = private_port();
        f.remember("devbox", p_temp, Loopback::Any, p_old_remembered);
        let (temp_fw, new) = f.open_temporary("devbox", p_temp, Some(p_temp)).unwrap();
        assert!(new);
        assert_eq!(temp_fw.local, p_temp);
        assert_eq!(
            f.remembered().get(&key("devbox", p_temp)),
            Some(&p_old_remembered),
            "temporary forwards must not pollute forwards.json"
        );

        // 6. Explicitly opening a temporary forward promotes it to a regular user forward AND
        // remembers its local port in forwards.json.
        let (promoted, new) = f.open("devbox", p_temp, Some(p_temp)).unwrap();
        assert!(!new);
        assert_eq!(promoted.id, temp_fw.id);
        assert_eq!(
            f.remembered().get(&key("devbox", p_temp)),
            Some(&p_temp),
            "promoting a temporary forward must persist its local port"
        );
        assert!(f.sweep(far_future).is_empty());
        assert!(f.get(temp_fw.id).is_some());

        f.close(user_fw.id).unwrap();
        f.close(diff_fw.id).unwrap();
        f.close(temp_fw.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn temporary_forward_closes_on_port_gone_post_serve_idle_and_ttl() {
        let dir = tempdir("temp-lifecycle");
        let events: Arc<Mutex<Vec<Change>>> = Default::default();
        let ev_capture = events.clone();
        let f = forwards(&dir)
            .with_grace(Duration::from_secs(30))
            .with_temp_grace(Duration::from_secs(2))
            .with_temp_idle_after_serve(Duration::from_secs(10))
            .with_temp_ttl(Duration::from_secs(60))
            .with_temp_expire_drain(Duration::from_secs(5));
        f.on_change(move |c| ev_capture.lock().push(c));

        // Case A: port appears in list, a browser preconnection completes (`served_at`), and the
        // post-serve idle interval elapses while the callback server is STILL listed -> stays open!
        // Only disappearance (or TTL) closes it.
        let p1 = private_port();
        let (fw1, _) = f.open_temporary("devbox", p1, Some(p1)).unwrap();
        let t0 = Instant::now();
        f.ports_changed_at(
            t0,
            "devbox",
            1,
            vec![PortEntryV2 {
                port: p1,
                command: "claude".into(),
                pid: 100,
                address: String::new(),
                v6_only: None,
            }],
            true,
        );
        f.note_temporary_served(fw1.id, 0, t0);
        // Past temp_idle_after_serve (10s), still listed -> must NOT close!
        assert!(f.sweep(t0 + Duration::from_secs(15)).is_empty());
        assert!(f.get(fw1.id).is_some());
        // Once the port disappears from complete lists, closes after temp_grace (2s), not 30s.
        f.ports_changed_at(t0 + Duration::from_secs(16), "devbox", 1, vec![], true);
        assert!(f.sweep(t0 + Duration::from_secs(17)).is_empty());
        let closed = f.sweep(t0 + Duration::from_secs(18));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, fw1.id);
        assert!(events.lock().iter().any(|c| matches!(
            c,
            Change::Closed { forward, why } if forward.id == fw1.id && why == "gone"
        )));

        // Case A2: still-listed callback server after preconnection also closes when TTL expires.
        let p1b = private_port();
        let (fw1b, _) = f.open_temporary("devbox", p1b, Some(p1b)).unwrap();
        let t1b = Instant::now();
        f.ports_changed_at(
            t1b,
            "devbox",
            1,
            vec![PortEntryV2 {
                port: p1b,
                command: "claude".into(),
                pid: 101,
                address: String::new(),
                v6_only: None,
            }],
            true,
        );
        f.note_temporary_served(fw1b.id, 0, t1b);
        assert!(f.sweep(t1b + Duration::from_secs(30)).is_empty());
        let closed = f.sweep(t1b + Duration::from_secs(61));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, fw1b.id);
        assert!(events.lock().iter().any(|c| matches!(
            c,
            Change::Closed { forward, why } if forward.id == fw1b.id && why == "expired"
        )));

        // Case B: callback server exits before port polling ever saw it; once served, it closes
        // promptly after temp_idle_after_serve (10s).
        let p2 = private_port();
        let (fw2, _) = f.open_temporary("devbox", p2, Some(p2)).unwrap();
        let t1 = Instant::now();
        f.note_temporary_served(fw2.id, 0, t1);
        assert!(f.sweep(t1 + Duration::from_secs(9)).is_empty());
        let closed = f.sweep(t1 + Duration::from_secs(10));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, fw2.id);

        // Case C: after serving, a follow-up connection refused marks it missing immediately -> temp_grace (2s).
        let p3 = private_port();
        let (fw3, _) = f.open_temporary("devbox", p3, Some(p3)).unwrap();
        let t2 = Instant::now();
        f.note_temporary_served(fw3.id, 0, t2);
        f.note_temporary_refused(fw3.id, 0, t2 + Duration::from_secs(1));
        assert!(f.sweep(t2 + Duration::from_secs(2)).is_empty());
        let closed = f.sweep(t2 + Duration::from_secs(3));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, fw3.id);

        // Case D: abandoned login (never listed, never served) closes at temp_ttl with why="expired".
        let p4 = private_port();
        let (fw4, _) = f.open_temporary("devbox", p4, Some(p4)).unwrap();
        let t3 = Instant::now();
        assert!(f.sweep(t3 + Duration::from_secs(59)).is_empty());
        let closed = f.sweep(t3 + Duration::from_secs(61));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, fw4.id);
        assert!(events.lock().iter().any(|c| matches!(
            c,
            Change::Closed { forward, why } if forward.id == fw4.id && why == "expired"
        )));

        // Case E: reusing a temporary forward for a retried sign-in advances its attempt
        // generation so a late completion/refusal from attempt 0 cannot expire attempt 1.
        let p5 = private_port();
        let (fw5, new) = f.open_temporary("devbox", p5, Some(p5)).unwrap();
        assert!(new);
        let (fw5_retry, new) = f.open_temporary("devbox", p5, Some(p5)).unwrap();
        assert!(!new);
        assert_eq!(fw5_retry.id, fw5.id);
        let t4 = Instant::now();
        // Stale attempt 0 reports served and refused -> ignored!
        f.note_temporary_served(fw5.id, 0, t4);
        f.note_temporary_refused(fw5.id, 0, t4);
        assert!(f.sweep(t4 + Duration::from_secs(15)).is_empty());
        assert!(f.get(fw5.id).is_some());
        // Current attempt 1 reports served -> closes after temp_idle_after_serve.
        f.note_temporary_served(fw5.id, 1, t4 + Duration::from_secs(15));
        let closed = f.sweep(t4 + Duration::from_secs(25));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, fw5.id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn temporary_forward_tracks_disappearance_by_loopback_family() {
        let dir = tempdir("temp-family-disappear");
        let f = forwards(&dir)
            .with_grace(Duration::from_secs(30))
            .with_temp_grace(Duration::from_secs(2))
            .with_temp_idle_after_serve(Duration::from_secs(10))
            .with_temp_ttl(Duration::from_secs(60));

        // Skip only if this machine has no IPv6 loopback at all.
        if TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).is_err() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let port = private_port();
        let t0 = Instant::now();
        // Both V4 and V6 services share the same remote port.
        let v4_entry = PortEntryV2 {
            port,
            command: "v4-srv".into(),
            pid: 201,
            address: "127.0.0.1".into(),
            v6_only: None,
        };
        let v6_entry = PortEntryV2 {
            port,
            command: "v6-srv".into(),
            pid: 202,
            address: "::1".into(),
            v6_only: None,
        };
        f.ports_changed_at(t0, "devbox", 1, vec![v4_entry.clone(), v6_entry], true);

        let (fw_v4, _) = f
            .open_temporary_at("devbox", port, Some(port), Loopback::V4)
            .unwrap();
        let (fw_v6, _) = f
            .open_temporary_at("devbox", port, Some(port), Loopback::V6)
            .unwrap();

        // Both served; while both listeners are present, neither closes on post-serve idle.
        f.note_temporary_served(fw_v4.id, 0, t0);
        f.note_temporary_served(fw_v6.id, 0, t0);
        assert!(f.sweep(t0 + Duration::from_secs(15)).is_empty());

        // Remove ONLY the V6 listener (leaving 127.0.0.1 and even 0.0.0.0).
        let t1 = t0 + Duration::from_secs(16);
        let v4_wild = PortEntryV2 {
            port,
            command: "v4-wild".into(),
            pid: 203,
            address: "0.0.0.0".into(),
            v6_only: None,
        };
        f.ports_changed_at(t1, "devbox", 1, vec![v4_entry.clone(), v4_wild], true);
        // Before TEMP_GONE_GRACE (2s), both stay open.
        assert!(f.sweep(t1 + Duration::from_secs(1)).is_empty());
        // After TEMP_GONE_GRACE (2s), ONLY the V6 temporary forward closes; V4 stays open.
        let closed = f.sweep(t1 + Duration::from_secs(2));
        assert_eq!(closed.len(), 1, "only V6 forward should close: {closed:?}");
        assert_eq!(closed[0].id, fw_v6.id);
        assert!(f.get(fw_v4.id).is_some(), "V4 forward must remain open");
        assert!(f.get(fw_v6.id).is_none());

        // Wildcard `::` and empty/unknown addresses conservatively keep a V6 temporary forward listed.
        let port2 = private_port();
        let t2 = Instant::now();
        f.ports_changed_at(
            t2,
            "devbox",
            2,
            vec![PortEntryV2 {
                port: port2,
                command: "dual".into(),
                pid: 204,
                address: "::".into(),
                v6_only: Some(false),
            }],
            true,
        );
        let (fw_dual, _) = f
            .open_temporary_at("devbox", port2, Some(port2), Loopback::V6)
            .unwrap();
        f.note_temporary_served(fw_dual.id, 0, t2);
        assert!(f.sweep(t2 + Duration::from_secs(15)).is_empty());
        // Empty address is also conservative.
        f.ports_changed_at(
            t2 + Duration::from_secs(16),
            "devbox",
            2,
            vec![PortEntryV2 {
                port: port2,
                command: "unknown".into(),
                pid: 205,
                address: String::new(),
                v6_only: None,
            }],
            true,
        );
        assert!(f.sweep(t2 + Duration::from_secs(20)).is_empty());

        f.close(fw_v4.id).unwrap();
        f.close(fw_dual.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn temporary_v4_forward_distinguishes_v6_only_wildcard_from_dual_stack_and_ambiguous() {
        let dir = tempdir("temp-v6only-wildcard");
        let f = forwards(&dir)
            .with_grace(Duration::from_secs(30))
            .with_temp_grace(Duration::from_secs(2))
            .with_temp_idle_after_serve(Duration::from_secs(10))
            .with_temp_ttl(Duration::from_secs(60));

        // Case 1: IPv4 callback exits while a known IPV6_V6ONLY `[::]` listener remains on the
        // same port -> complete port list starts missing_since immediately and closes after
        // temp_grace without requiring a follow-up connection.
        let p1 = private_port();
        let t0 = Instant::now();
        let v4_cb = PortEntryV2 {
            port: p1,
            command: "oauth-cb".into(),
            pid: 301,
            address: "127.0.0.1".into(),
            v6_only: None,
        };
        let v6_only_wild = PortEntryV2 {
            port: p1,
            command: "v6only-srv".into(),
            pid: 302,
            address: "::".into(),
            v6_only: Some(true),
        };
        f.ports_changed_at(
            t0,
            "devbox",
            1,
            vec![v4_cb, v6_only_wild.clone()],
            true,
        );
        let (fw1, _) = f
            .open_temporary_at("devbox", p1, Some(p1), Loopback::V4)
            .unwrap();
        f.note_temporary_served(fw1.id, 0, t0);
        // IPv4 callback exits; only the known IPV6_V6ONLY wildcard remains.
        let t1 = t0 + Duration::from_secs(1);
        f.ports_changed_at(t1, "devbox", 1, vec![v6_only_wild], true);
        assert!(f.sweep(t1 + Duration::from_secs(1)).is_empty());
        let closed = f.sweep(t1 + Duration::from_secs(2));
        assert_eq!(closed.len(), 1, "IPv4 forward must close when only IPV6_V6ONLY :: remains");
        assert_eq!(closed[0].id, fw1.id);

        // Case 2: Known dual-stack `[::]` (`v6_only == Some(false)`) DOES accept IPv4 -> stays
        // open across served_at until the dual-stack listener actually disappears.
        let p2 = private_port();
        let t2 = Instant::now();
        f.ports_changed_at(
            t2,
            "devbox",
            2,
            vec![PortEntryV2 {
                port: p2,
                command: "dual-stack".into(),
                pid: 303,
                address: "::".into(),
                v6_only: Some(false),
            }],
            true,
        );
        let (fw2, _) = f
            .open_temporary_at("devbox", p2, Some(p2), Loopback::V4)
            .unwrap();
        f.note_temporary_served(fw2.id, 0, t2);
        assert!(f.sweep(t2 + Duration::from_secs(15)).is_empty());
        assert!(f.get(fw2.id).is_some());
        f.ports_changed_at(t2 + Duration::from_secs(16), "devbox", 2, vec![], true);
        let closed = f.sweep(t2 + Duration::from_secs(18));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, fw2.id);

        // Case 3: Ambiguous `[::]` (`v6_only == None`, e.g. older daemon or foreign netns) when a
        // definite `127.0.0.1` callback listener WAS observed and then exits leaving only the
        // ambiguous wildcard -> starts missing_since and closes after temp_grace WITHOUT requiring
        // a follow-up connection.
        let p3 = private_port();
        let t3 = Instant::now();
        let v4_cb3 = PortEntryV2 {
            port: p3,
            command: "oauth-cb-old".into(),
            pid: 304,
            address: "127.0.0.1".into(),
            v6_only: None,
        };
        let ambiguous_wild3 = PortEntryV2 {
            port: p3,
            command: "older-daemon-wild".into(),
            pid: 305,
            address: "::".into(),
            v6_only: None,
        };
        f.ports_changed_at(
            t3,
            "devbox",
            3,
            vec![v4_cb3, ambiguous_wild3.clone()],
            true,
        );
        let (fw3, _) = f
            .open_temporary_at("devbox", p3, Some(p3), Loopback::V4)
            .unwrap();
        f.note_temporary_served(fw3.id, 0, t3);
        // IPv4 callback exits; only ambiguous `::` (`v6_only: None`) remains.
        let t3_gone = t3 + Duration::from_secs(1);
        f.ports_changed_at(t3_gone, "devbox", 3, vec![ambiguous_wild3], true);
        assert!(f.sweep(t3_gone + Duration::from_secs(1)).is_empty());
        let closed = f.sweep(t3_gone + Duration::from_secs(2));
        assert_eq!(
            closed.len(),
            1,
            "IPv4 forward must close once definite IPv4 listener exits leaving only ambiguous ::"
        );
        assert_eq!(closed[0].id, fw3.id);

        // Case 4: Ambiguous `[::]` (`v6_only == None`) alone (older daemon with a live dual-stack
        // wildcard listener): survives both before any connection AND past `temp_idle_after_serve`
        // after a zero-byte browser preconnection completes while the wildcard stays reported, so
        // the real OAuth callback still succeeds; closes promptly once the wildcard disappears.
        let p4 = private_port();
        let t4 = Instant::now();
        let ambiguous_wild4 = PortEntryV2 {
            port: p4,
            command: "older-daemon-wild".into(),
            pid: 306,
            address: "::".into(),
            v6_only: None,
        };
        f.ports_changed_at(t4, "devbox", 4, vec![ambiguous_wild4.clone()], true);
        let (fw4, _) = f
            .open_temporary_at("devbox", p4, Some(p4), Loopback::V4)
            .unwrap();
        // Before any callback is served, stays open well past temp_grace / temp_idle_after_serve.
        assert!(f.sweep(t4 + Duration::from_secs(30)).is_empty());
        // A clean zero-byte browser preconnection completes while `[::]` is still reported:
        // must NOT trigger post-serve idle expiry so the subsequent real callback still works.
        let t4_preconnect = t4 + Duration::from_secs(31);
        f.note_temporary_served(fw4.id, 0, t4_preconnect);
        assert!(
            f.sweep(t4_preconnect + Duration::from_secs(20)).is_empty(),
            "ambiguous dual-stack :: must survive past temp_idle_after_serve after a browser preconnection"
        );
        // Real callback arrives after the idle interval, then the listener exits and closes via TTL/disappearance.
        let t4_real_cb = t4_preconnect + Duration::from_secs(25);
        f.note_temporary_served(fw4.id, 0, t4_real_cb);
        let t4_gone = t4_real_cb + Duration::from_secs(1);
        f.ports_changed_at(t4_gone, "devbox", 4, vec![], true);
        let closed = f.sweep(t4_gone + Duration::from_secs(10));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, fw4.id);

        // Case 5: Post-serve refusal while ambiguous `[::]` remains closes in temp_grace (2s), and
        // subsequent ambiguous `[::]` reports must NOT clear the refusal deadline.
        let p5 = private_port();
        let t5 = Instant::now();
        let ambiguous_wild5 = PortEntryV2 {
            port: p5,
            command: "older-daemon-wild".into(),
            pid: 307,
            address: "::".into(),
            v6_only: None,
        };
        f.ports_changed_at(t5, "devbox", 5, vec![ambiguous_wild5.clone()], true);
        let (fw5, _) = f
            .open_temporary_at("devbox", p5, Some(p5), Loopback::V4)
            .unwrap();
        f.note_temporary_served(fw5.id, 0, t5);
        let t_refused = t5 + Duration::from_secs(1);
        f.note_temporary_refused(fw5.id, 0, t_refused);
        f.ports_changed_at(
            t_refused + Duration::from_secs(1),
            "devbox",
            5,
            vec![ambiguous_wild5],
            true,
        );
        let closed = f.sweep(t_refused + Duration::from_secs(2));
        assert_eq!(closed.len(), 1, "ambiguous :: must not clear post-serve refusal");
        assert_eq!(closed[0].id, fw5.id);

        // Case 6: Definite IPv4 listener returning before grace expires DOES clear a refusal.
        let p6 = private_port();
        let t6 = Instant::now();
        let (fw6, _) = f
            .open_temporary_at("devbox", p6, Some(p6), Loopback::V4)
            .unwrap();
        f.note_temporary_served(fw6.id, 0, t6);
        f.note_temporary_refused(fw6.id, 0, t6 + Duration::from_secs(1));
        f.ports_changed_at(
            t6 + Duration::from_secs(2),
            "devbox",
            6,
            vec![PortEntryV2 {
                port: p6,
                command: "v4-back".into(),
                pid: 308,
                address: "127.0.0.1".into(),
                v6_only: None,
            }],
            true,
        );
        assert!(f.sweep(t6 + Duration::from_secs(15)).is_empty());
        assert!(f.get(fw6.id).is_some());

        f.close(fw6.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refusal_close_cancelled_on_recovery_without_clearing_inventory_disappearance() {
        let dir = tempdir("temp-refusal-recovery");
        let f = forwards(&dir)
            .with_grace(Duration::from_secs(30))
            .with_temp_grace(Duration::from_secs(3))
            .with_temp_idle_after_serve(Duration::from_secs(15))
            .with_temp_ttl(Duration::from_secs(60));

        // Case 1: Served connection -> follow-up refusal -> another ambiguous `::` inventory
        // report -> successful connection before the 3s refusal grace expires -> the old refusal
        // deadline is cancelled and MUST NOT close the forward once the deadline passes.
        let p1 = private_port();
        let t0 = Instant::now();
        let ambiguous_wild = PortEntryV2 {
            port: p1,
            command: "older-daemon-wild".into(),
            pid: 401,
            address: "::".into(),
            v6_only: None,
        };
        f.ports_changed_at(t0, "devbox", 1, vec![ambiguous_wild.clone()], true);
        let (fw1, _) = f
            .open_temporary_at("devbox", p1, Some(p1), Loopback::V4)
            .unwrap();
        f.note_temporary_served(fw1.id, 0, t0);
        // Transient refusal starts the 3s refusal timer at t0 + 1s (deadline t0 + 4s).
        f.note_temporary_refused(fw1.id, 0, t0 + Duration::from_secs(1));
        // Another ambiguous inventory report arrives at t0 + 2s.
        f.ports_changed_at(t0 + Duration::from_secs(2), "devbox", 1, vec![ambiguous_wild], true);
        // Listener recovers and serves a connection at t0 + 3s (before t0 + 4s deadline).
        f.note_temporary_served(fw1.id, 0, t0 + Duration::from_secs(3));
        // Past the old refusal deadline (t0 + 4s, t0 + 8s): forward MUST remain open!
        assert!(
            f.sweep(t0 + Duration::from_secs(4)).is_empty(),
            "old refusal must not close forward after a subsequent connection succeeded"
        );
        assert!(f.sweep(t0 + Duration::from_secs(8)).is_empty());
        assert!(f.get(fw1.id).is_some());

        // Case 2: Independent inventory disappearance (`missing_since`) is NOT cleared by
        // `note_temporary_served` (e.g. an in-flight connection finishing right after the remote
        // listener already disappeared from complete port lists).
        let p2 = private_port();
        let t2 = Instant::now();
        f.ports_changed_at(
            t2,
            "devbox",
            2,
            vec![PortEntryV2 {
                port: p2,
                command: "oauth-cb".into(),
                pid: 402,
                address: "127.0.0.1".into(),
                v6_only: None,
            }],
            true,
        );
        let (fw2, _) = f
            .open_temporary_at("devbox", p2, Some(p2), Loopback::V4)
            .unwrap();
        // Complete list reports port gone at t2 + 1s (inventory deadline = t2 + 4s).
        f.ports_changed_at(t2 + Duration::from_secs(1), "devbox", 2, vec![], true);
        // In-flight connection completes at t2 + 2s -> clears refusal only, NOT missing_since.
        f.note_temporary_served(fw2.id, 0, t2 + Duration::from_secs(2));
        assert!(f.sweep(t2 + Duration::from_secs(3)).is_empty());
        let closed = f.sweep(t2 + Duration::from_secs(4));
        assert_eq!(
            closed.len(),
            1,
            "note_temporary_served must not clear independently reported port disappearance"
        );
        assert_eq!(closed[0].id, fw2.id);

        f.close(fw1.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn promoting_temporary_forward_requires_complete_listener_set() {
        if TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).is_err() {
            return;
        }
        let dir = tempdir("temp-promote-listeners");
        let f = forwards(&dir)
            .with_temp_grace(Duration::from_secs(2))
            .with_temp_idle_after_serve(Duration::from_secs(10))
            .with_temp_ttl(Duration::from_secs(60));

        // Case 1: Temporary V6 forward on `p1`, while another service holds `127.0.0.1:p1`.
        // Opening an ordinary forward MUST fail, keep the forward temporary, leave its link
        // untouched, and NOT remember `p1` in forwards.json.
        let p1 = private_port();
        let busy_v4 = listen_soon((std::net::Ipv4Addr::LOCALHOST, p1)).unwrap();
        let (temp_v6, new) = f
            .open_temporary_at("devbox", p1, Some(p1), Loopback::V6)
            .unwrap();
        assert!(new);
        assert_eq!(temp_v6.local_at, Loopback::V6);
        let orig_link = format!("http://[::1]:{p1}/app");
        let err = f
            .open_for("devbox", p1, None, Some(&orig_link))
            .unwrap_err();
        assert!(err.contains(&format!("127.0.0.1:{p1}")), "{err}");
        assert_eq!(
            f.get(temp_v6.id).and_then(|fw| fw.link),
            None,
            "failed promotion must not mutate the temporary forward's link"
        );
        assert_eq!(
            f.remembered().get(&key_at("devbox", p1, Loopback::V6)),
            None,
            "failed promotion must not remember the port"
        );
        // Release `127.0.0.1:p1` -> promotion now succeeds, binds V4, remembers port, clears temporary.
        drop(busy_v4);
        let (promoted_v6, new) = f.open_for("devbox", p1, None, Some(&orig_link)).unwrap();
        assert!(!new);
        assert_eq!(promoted_v6.id, temp_v6.id);
        assert_eq!(promoted_v6.local_at, Loopback::Any);
        assert_eq!(f.get(promoted_v6.id).map(|fw| fw.local_at), Some(Loopback::Any));
        assert_eq!(promoted_v6.link.as_deref(), Some(orig_link.as_str()));
        assert_eq!(
            f.remembered().get(&key_at("devbox", p1, Loopback::V6)),
            Some(&p1)
        );
        // Both `127.0.0.1:p1` and `[::1]:p1` are now bound by the promoted ordinary forward.
        assert!(TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, p1)).is_err());
        assert!(TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, p1)).is_err());
        // No longer temporary: sweeping far past temp_ttl keeps it open.
        assert!(f.sweep(Instant::now() + Duration::from_secs(3600)).is_empty());

        // Case 2: Temporary V4 forward on `p2`, while another service holds `[::1]:p2`.
        // Promoting must fail closed until `[::1]:p2` is free, then bind V6 and promote.
        let p2 = private_port();
        let busy_v6 = listen_soon((std::net::Ipv6Addr::LOCALHOST, p2)).unwrap();
        let (temp_v4, new) = f
            .open_temporary_at("devbox", p2, Some(p2), Loopback::V4)
            .unwrap();
        assert!(new);
        assert_eq!(temp_v4.local_at, Loopback::V4);
        let v4_link = format!("http://127.0.0.1:{p2}/panel");
        let err = f.open_for("devbox", p2, None, Some(&v4_link)).unwrap_err();
        assert!(err.contains(&format!("[::1]:{p2}")), "{err}");
        assert_eq!(f.remembered().get(&key_at("devbox", p2, Loopback::V4)), None);
        // Still temporary after failed promotion -> still expires at temp_ttl if left unpromoted.
        // Drop busy_v6 and promote cleanly instead.
        drop(busy_v6);
        let (promoted_v4, new) = f.open_for("devbox", p2, None, Some(&v4_link)).unwrap();
        assert!(!new);
        assert_eq!(promoted_v4.id, temp_v4.id);
        assert_eq!(promoted_v4.local_at, Loopback::Any);
        assert_eq!(f.get(promoted_v4.id).map(|fw| fw.local_at), Some(Loopback::Any));
        assert_eq!(promoted_v4.link.as_deref(), Some(v4_link.as_str()));
        assert_eq!(
            f.remembered().get(&key_at("devbox", p2, Loopback::V4)),
            Some(&p2)
        );
        assert!(TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, p2)).is_err());
        assert!(f.sweep(Instant::now() + Duration::from_secs(3600)).is_empty());

        // Case 3: Verify a failed promotion actually leaves the entry temporary (sweeps at TTL).
        let p3 = private_port();
        let _busy_v4_3 = listen_soon((std::net::Ipv4Addr::LOCALHOST, p3)).unwrap();
        let (temp_v6_3, _) = f
            .open_temporary_at("devbox", p3, Some(p3), Loopback::V6)
            .unwrap();
        assert!(
            f.open_for("devbox", p3, None, Some(&format!("http://[::1]:{p3}/x")))
                .is_err()
        );
        let expired = f.sweep(Instant::now() + Duration::from_secs(61));
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, temp_v6_3.id);

        f.close(promoted_v6.id).unwrap();
        f.close(promoted_v4.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewrite_for_respects_loopback_family() {
        assert_eq!(
            rewrite_for("https://user:pw@[::1]:8443/cb?code=1#frag", 18443, Loopback::V6)
                .as_deref(),
            Some("https://user:pw@[::1]:18443/cb?code=1#frag")
        );
        assert_eq!(
            rewrite_for("http://127.0.0.1:8080/a?x=1", 18080, Loopback::V4).as_deref(),
            Some("http://127.0.0.1:18080/a?x=1")
        );
        assert_eq!(
            rewrite_for("http://[::ffff:127.0.0.1]:8080/a", 18080, Loopback::V4).as_deref(),
            Some("http://127.0.0.1:18080/a")
        );
        assert_eq!(
            rewrite_for("http://localhost:8080/a", 18080, Loopback::Any).as_deref(),
            Some("http://localhost:18080/a")
        );
        assert_eq!(
            loopback_of(Some("http://[::ffff:127.0.0.1]:8080/cb")),
            Loopback::V4
        );
        assert_eq!(
            loopback_of(Some("http://[::ffff:7f00:1]:8080/cb")),
            Loopback::V4
        );
    }

    #[test]
    fn ipv4_only_ordinary_fallback_preserves_localhost_and_rewrites_ipv6_literals() {
        // 1. `bind_once_with` distinguishes IPv6-loopback-unavailable from other bind failures.
        let v4_fallback = bind_once_with(
            0,
            |p| TcpListener::bind(("127.0.0.1", p)),
            |_| Err(std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "no ::1")),
        )
        .expect("AddrNotAvailable must fall back to IPv4-only");
        assert!(v4_fallback.v4.is_some());
        assert!(v4_fallback.v6.is_none());
        assert!(v4_fallback.ipv6_unavailable);

        #[cfg(unix)]
        {
            let eafnosupport = bind_once_with(
                0,
                |p| TcpListener::bind(("127.0.0.1", p)),
                |_| Err(std::io::Error::from_raw_os_error(libc::EAFNOSUPPORT)),
            )
            .expect("EAFNOSUPPORT must fall back to IPv4-only");
            assert!(eafnosupport.v4.is_some());
            assert!(eafnosupport.v6.is_none());
            assert!(eafnosupport.ipv6_unavailable);
        }

        // Non-IPv6-unavailable errors (e.g. PermissionDenied, EMFILE) must fail rather than
        // silently pretending IPv6 loopback is unavailable.
        let perm_err = bind_once_with(
            0,
            |p| TcpListener::bind(("127.0.0.1", p)),
            |_| Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied")),
        );
        assert_eq!(
            perm_err.err().map(|e| e.kind()),
            Some(std::io::ErrorKind::PermissionDenied)
        );

        // 2. Ordinary IPv4-only fallback (`local_v6_unavailable = true`) preserves an explicit
        // `https://localhost` hostname (for TLS certs) while still rewriting IPv6 literals to
        // `127.0.0.1`.
        let fallback_fw = Forward {
            id: 10,
            host: "devbox".into(),
            remote_port: 8443,
            at: Loopback::Any,
            local: 18443,
            local_at: Loopback::V4,
            local_v6_unavailable: true,
            link: Some("https://localhost:8443/app?x=1".into()),
        };
        assert_eq!(
            fallback_fw.local_url(None),
            "https://localhost:18443/app?x=1"
        );
        assert_eq!(
            fallback_fw.local_url(Some("https://localhost:8443/login")),
            "https://localhost:18443/login"
        );
        assert_eq!(
            fallback_fw.local_url(Some("https://[::1]:8443/app?x=1")),
            "https://127.0.0.1:18443/app?x=1"
        );
        assert_eq!(
            fallback_fw.local_url(Some("http://127.0.0.1:8443/api")),
            "http://127.0.0.1:18443/api"
        );

        // 3. A V4-only temporary forward on a dual-stack host (`local_v6_unavailable = false`)
        // must NOT emit `localhost`, since `[::1]` is unbound there.
        let temp_v4_fw = Forward {
            id: 11,
            host: "devbox".into(),
            remote_port: 8443,
            at: Loopback::V4,
            local: 18443,
            local_at: Loopback::V4,
            local_v6_unavailable: false,
            link: Some("https://localhost:8443/cb".into()),
        };
        assert_eq!(temp_v4_fw.local_url(None), "https://127.0.0.1:18443/cb");
    }

    #[test]
    fn open_temporary_for_epoch_aborts_cleanly_when_registry_changes_at_final_commit() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

        let make_live_endpoint = |epoch: u64| -> (Endpoint, std::thread::JoinHandle<()>) {
            let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
            let server = std::thread::spawn(move || {
                if let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream)
                    && matches!(env.request, Request::Hello { .. })
                {
                    let _ = codec::write_message(
                        &mut s_stream,
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(Response::Hello {
                                version: thurm_proto::PROTOCOL_VERSION,
                                daemon_pid: 1,
                                restored: false,
                                build: "test".into(),
                                capabilities: thurm_proto::CAPABILITIES
                                    .iter()
                                    .map(|c| (*c).to_owned())
                                    .collect(),
                            }),
                        },
                    );
                }
                while codec::read_message::<_, Envelope>(&mut s_stream)
                    .ok()
                    .flatten()
                    .is_some()
                {}
            });
            let client = Client::from_stream(c_stream, "epoch-test", false, &[], |_| {}, || {})
                .expect("test client handshake");
            let opener = Arc::new(thurm_client::stream::UnixSocketOpener(PathBuf::from(
                "/tmp/unused-epoch-test.sock",
            )));
            (
                Endpoint {
                    client,
                    opener,
                    epoch,
                },
                server,
            )
        };

        let dir = PathBuf::from(format!("/tmp/thurm-fwd-epoch-commit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let registry = Arc::new(ClientRegistryProvider::new());
        let forwards = Forwards::with_provider(dir.join("forwards.json"), registry.clone());
        let opened_changes = Arc::new(AtomicUsize::new(0));
        let opened_changes_cb = opened_changes.clone();
        forwards.on_change(move |c| {
            if matches!(c, Change::Opened { .. }) {
                opened_changes_cb.fetch_add(1, Ordering::SeqCst);
            }
        });

        let (ep1, s1) = make_live_endpoint(10);
        let (ep2, s2) = make_live_endpoint(20);
        registry.attach("race-host", ep1);
        let since = forwards.epoch("race-host");

        // Detach right after bind_for succeeds and right before the final commit lock.
        let reg_detach = registry.clone();
        *forwards.before_commit.lock() = Some(Box::new(move || {
            let _ = reg_detach.on_disconnect_epoch("race-host", 10);
        }));

        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let err = forwards
            .open_temporary_at_since_for_epoch(
                "race-host",
                port,
                Some(port),
                Loopback::V4,
                None,
                since,
                Some(10),
            )
            .unwrap_err();
        assert_eq!(err, "not connected");
        assert!(forwards.list().is_empty());
        assert_eq!(opened_changes.load(Ordering::SeqCst), 0);
        // Bound listener must have been released cleanly so the port is immediately reusable.
        let rebound = TcpListener::bind(("127.0.0.1", port));
        assert!(rebound.is_ok(), "aborted temporary open leaked bound port");
        drop(rebound);

        // Also verify replacement (epoch 10 -> 20) at the final commit boundary aborts cleanly.
        let (ep1b, s1b) = make_live_endpoint(10);
        registry.attach("race-host", ep1b);
        let reg_replace = registry.clone();
        let ep2_slot = Arc::new(Mutex::new(Some(ep2)));
        *forwards.before_commit.lock() = Some(Box::new(move || {
            if let Some(next) = ep2_slot.lock().take() {
                reg_replace.attach("race-host", next);
            }
        }));
        let err2 = forwards
            .open_temporary_at_since_for_epoch(
                "race-host",
                port,
                Some(port),
                Loopback::V4,
                None,
                since,
                Some(10),
            )
            .unwrap_err();
        assert_eq!(err2, "not connected");
        assert!(forwards.list().is_empty());
        assert_eq!(opened_changes.load(Ordering::SeqCst), 0);

        registry.remove("race-host");
        let _ = s1.join();
        let _ = s1b.join();
        let _ = s2.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
