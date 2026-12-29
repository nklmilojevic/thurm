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
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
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
use crate::{HostInfo, probe_and_start, probe_and_start_cancellable};
use thurm_tailnet_client::ConnectError;

pub const MAX_BACKOFF: Duration = Duration::from_secs(120);
/// A connection that lasted this long resets the backoff.
pub const HEALTHY_AFTER: Duration = Duration::from_secs(60);
/// How long a probe of the daemon behind a connected tailnet relay may take (dialing a fresh WS).
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a wake/restart probe of an already-established SSH tunnel may take before the dead
/// tunnel is dropped and replaced.
const SSH_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Grace period during a wake `Reset` probe before spawning a speculative replacement SSH tunnel
/// in parallel with the existing tunnel probe. Healthy LAN / normal WAN links (<= ~100ms RTT)
/// answer before this elapses and spawn no extra SSH process; dead half-open tunnels start
/// reconnecting ~2.75s earlier while slower healthy links (200-800ms+ RTT) still win the probe
/// uninterrupted.
const SPECULATIVE_REPLACE_GRACE: Duration = Duration::from_millis(200);
/// Short TTL for reusing a verified `ssh -G` (`check_forwards`-checked) snapshot across rapid
/// retries during a single reconnect burst, avoiding repeated `ssh -G` spawns on large user
/// `~/.ssh/config` files while always re-running `ssh -G` after sleep or config edits.
const EFFECTIVE_CONFIG_CACHE_TTL: Duration = Duration::from_secs(10);

type ConfigStamp = [Option<(SystemTime, u64)>; 3];

fn stat_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn ssh_config_stamp(ssh_config: &Path) -> ConfigStamp {
    let user_cfg = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
        .join(".ssh/config");
    [
        stat_stamp(ssh_config),
        stat_stamp(&user_cfg),
        stat_stamp(Path::new("/etc/ssh/ssh_config")),
    ]
}

struct CachedEffectiveConfig {
    settings: u64,
    target: String,
    program: PathBuf,
    config: PathBuf,
    extra: Vec<String>,
    ssh_agent: crate::SshAgentConfig,
    stamp: ConfigStamp,
    effective: String,
    checked_at: Instant,
}

/// How long a fast-path SSH reconnect probes a bound local socket before concluding the remote
/// daemon is down and falling back to `probe_and_start`.
const FAST_PATH_SOCKET_PROBE_BUDGET: Duration = Duration::from_millis(1500);
/// How long a fast-path SSH reconnect waits before starting a lightweight, non-auth TCP+banner
/// reachability watcher to detect a stale post-wake route blackhole transitioning to reachable.
const STALLED_DIAL_PROBE_AFTER: Duration = Duration::from_millis(400);
/// Per-attempt timeout for the non-auth TCP+banner reachability probe (covers up to ~230ms WAN RTT
/// without false positives while detecting silent blackholes quickly).
const BANNER_PROBE_TIMEOUT: Duration = Duration::from_millis(350);
/// Delay between consecutive reachability probes after observing an unreachable/blackholed network.
const BANNER_PROBE_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AddrFamily {
    Any,
    V4Only,
    V6Only,
}

#[derive(Clone, Debug)]
struct DirectSshEndpoint {
    hostname: String,
    port: u16,
    family: AddrFamily,
}

/// Extracts `(hostname, port, addressfamily)` from `ssh -G` output when no `ProxyCommand` or
/// `ProxyJump` is active, so a stalled dial can perform a read-only TCP+banner reachability check.
fn parse_direct_ssh_endpoint(effective: &str) -> Option<DirectSshEndpoint> {
    let mut hostname: Option<String> = None;
    let mut port: u16 = 22;
    let mut family = AddrFamily::Any;
    for line in effective.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(val) = parts.next() else { continue };
        match key.to_ascii_lowercase().as_str() {
            "hostname" => hostname = Some(val.to_owned()),
            "port" => {
                if let Ok(p) = val.parse::<u16>()
                    && p > 0
                {
                    port = p;
                }
            }
            "proxycommand" | "proxyjump" => {
                if !val.eq_ignore_ascii_case("none") {
                    return None;
                }
            }
            "addressfamily" => {
                family = match val.to_ascii_lowercase().as_str() {
                    "inet" => AddrFamily::V4Only,
                    "inet6" => AddrFamily::V6Only,
                    _ => AddrFamily::Any,
                };
            }
            _ => {}
        }
    }
    let hostname = hostname.filter(|h| !h.is_empty())?;
    Some(DirectSshEndpoint {
        hostname,
        port,
        family,
    })
}

/// Interleaves IPv6 and IPv4 addresses (RFC 8305 style) and caps at 4 so a dual-stack host
/// whose IPv6 route is blackholed after wake still probes IPv4 within the same budget.
fn interleave_addrs(addrs: impl IntoIterator<Item = std::net::SocketAddr>) -> Vec<std::net::SocketAddr> {
    let mut v6 = Vec::new();
    let mut v4 = Vec::new();
    for a in addrs {
        if a.is_ipv6() {
            if v6.len() < 4 {
                v6.push(a);
            }
        } else if v4.len() < 4 {
            v4.push(a);
        }
    }
    let mut out = Vec::with_capacity(4);
    let mut i6 = v6.into_iter();
    let mut i4 = v4.into_iter();
    while out.len() < 4 {
        let a = i6.next();
        let b = i4.next();
        if a.is_none() && b.is_none() {
            break;
        }
        if let Some(x) = a {
            out.push(x);
        }
        if out.len() < 4
            && let Some(y) = b
        {
            out.push(y);
        }
    }
    out
}

const MAX_SSH_DNS_THREADS: usize = 8;
static ACTIVE_SSH_DNS_THREADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Resolves `(hostname, port)` filtered by `family` without ever allowing a stalled OS
/// `getaddrinfo()` call to block cancellation or `ReachabilityWatcher::drop()`.
fn resolve_addrs_cancellable(
    endpoint: &DirectSshEndpoint,
    timeout: Duration,
    stop: &AtomicBool,
) -> Vec<std::net::SocketAddr> {
    use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
    if stop.load(Ordering::Acquire) {
        return Vec::new();
    }
    let filter = |a: &SocketAddr| match endpoint.family {
        AddrFamily::Any => true,
        AddrFamily::V4Only => a.is_ipv4(),
        AddrFamily::V6Only => a.is_ipv6(),
    };
    // Fast path for IP literals: zero DNS, zero worker threads.
    if let Ok(ip) = endpoint.hostname.parse::<IpAddr>() {
        let addr = SocketAddr::new(ip, endpoint.port);
        return if filter(&addr) { vec![addr] } else { Vec::new() };
    }
    // Bounded worker slot so hung OS DNS never leaks unbounded threads or blocks drop/reset.
    let mut cur = ACTIVE_SSH_DNS_THREADS.load(Ordering::Relaxed);
    loop {
        if cur >= MAX_SSH_DNS_THREADS {
            return Vec::new();
        }
        match ACTIVE_SSH_DNS_THREADS.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
    struct DnsSlotGuard;
    impl Drop for DnsSlotGuard {
        fn drop(&mut self) {
            ACTIVE_SSH_DNS_THREADS.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let slot = DnsSlotGuard;
    let state: Arc<(Mutex<Option<Vec<SocketAddr>>>, Condvar)> =
        Arc::new((Mutex::new(None), Condvar::new()));
    let state_bg = state.clone();
    let host = endpoint.hostname.clone();
    let port = endpoint.port;
    let family = endpoint.family;
    let spawned = std::thread::Builder::new()
        .name("thurm-ssh-dns".into())
        .spawn(move || {
            let _slot = slot;
            let resolved = (host.as_str(), port)
                .to_socket_addrs()
                .map(|iter| {
                    interleave_addrs(iter.filter(|a| match family {
                        AddrFamily::Any => true,
                        AddrFamily::V4Only => a.is_ipv4(),
                        AddrFamily::V6Only => a.is_ipv6(),
                    }))
                })
                .unwrap_or_default();
            let (mu, cv) = &*state_bg;
            *mu.lock() = Some(resolved);
            cv.notify_all();
        });
    if spawned.is_err() {
        return Vec::new();
    }
    let deadline = Instant::now() + timeout;
    let (mu, cv) = &*state;
    let mut guard = mu.lock();
    loop {
        if let Some(addrs) = guard.take() {
            return addrs;
        }
        if stop.load(Ordering::Acquire) {
            return Vec::new();
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Vec::new();
        };
        if rem.is_zero() {
            return Vec::new();
        }
        cv.wait_for(&mut guard, rem.min(Duration::from_millis(15)));
    }
}

struct BannerAttempt {
    fd: OwnedFd,
    connecting: bool,
    buf: [u8; 4],
    filled: usize,
    deadline: Instant,
}

enum PollBannerOutcome {
    BannerMatched,
    Pending,
}

/// Advances all in-flight non-blocking TCP+`"SSH-"` banner attempts with a bounded `poll_ms` wait.
fn poll_banner_attempts(attempts: &mut Vec<BannerAttempt>, poll_ms: libc::c_int) -> PollBannerOutcome {
    let mut fds: Vec<libc::pollfd> = attempts
        .iter()
        .map(|a| libc::pollfd {
            fd: a.fd.as_raw_fd(),
            events: if a.connecting {
                libc::POLLOUT
            } else {
                libc::POLLIN
            },
            revents: 0,
        })
        .collect();
    let rc = match poll_fds(&mut fds, poll_ms) {
        Ok(rc) => rc,
        Err(_) => {
            attempts.clear();
            return PollBannerOutcome::Pending;
        }
    };
    if rc == 0 {
        return PollBannerOutcome::Pending;
    }

    let now = Instant::now();
    let prev = std::mem::take(attempts);
    for (mut a, pfd) in prev.into_iter().zip(fds) {
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            continue;
        }
        if a.connecting && (pfd.revents & (libc::POLLOUT | libc::POLLHUP)) != 0 {
            let mut so_err: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let grc = unsafe {
                libc::getsockopt(
                    a.fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&mut so_err as *mut libc::c_int).cast(),
                    &mut len,
                )
            };
            if grc < 0 || so_err != 0 {
                continue;
            }
            a.connecting = false;
        }
        if !a.connecting && (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            let n = unsafe {
                libc::read(
                    a.fd.as_raw_fd(),
                    a.buf[a.filled..].as_mut_ptr().cast(),
                    a.buf.len() - a.filled,
                )
            };
            if n > 0 {
                a.filled += n as usize;
                if a.filled == 4 {
                    if &a.buf == b"SSH-" {
                        return PollBannerOutcome::BannerMatched;
                    }
                    continue;
                }
            } else if n == 0 {
                continue;
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::WouldBlock
                    && err.kind() != std::io::ErrorKind::Interrupted
                {
                    continue;
                }
            }
        }
        if now < a.deadline {
            attempts.push(a);
        }
    }
    PollBannerOutcome::Pending
}

/// Non-auth, non-blocking read-only TCP + `"SSH-"` banner probe. Never initiates KEX or userauth
/// (so it never triggers 1Password/YubiKey prompts or auth logs) and cancels in <= 15ms even
/// during a blackholed SYN.
fn probe_ssh_banner(
    endpoint: &DirectSshEndpoint,
    timeout: Duration,
    stop: &AtomicBool,
) -> bool {
    if stop.load(Ordering::Acquire) {
        return false;
    }
    let deadline = Instant::now() + timeout;
    let addrs = resolve_addrs_cancellable(endpoint, timeout, stop);
    if addrs.is_empty() {
        return false;
    }
    let total = addrs.len();
    for (idx, addr) in addrs.into_iter().enumerate() {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if rem.is_zero() {
            return false;
        }
        let remaining_addrs = (total - idx) as u32;
        let per_addr = (rem / remaining_addrs).max(Duration::from_millis(120)).min(rem);
        let addr_deadline = Instant::now() + per_addr;
        let Some((fd, connecting)) = start_nonblocking_tcp(addr) else {
            continue;
        };
        let mut attempts = vec![BannerAttempt {
            fd,
            connecting,
            buf: [0u8; 4],
            filled: 0,
            deadline: addr_deadline,
        }];
        while !attempts.is_empty() && !stop.load(Ordering::Acquire) {
            let Some(rem) = addr_deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if rem.is_zero() {
                break;
            }
            let wait_ms = rem.min(Duration::from_millis(15)).as_millis().max(1) as libc::c_int;
            if matches!(poll_banner_attempts(&mut attempts, wait_ms), PollBannerOutcome::BannerMatched) {
                return true;
            }
            attempts.retain(|a| Instant::now() < a.deadline);
        }
    }
    false
}

/// Opens a non-blocking, CLOEXEC TCP socket initiated toward `addr`. Returns `(fd, connecting)`
/// where `connecting` is `true` when `connect()` returned `EINPROGRESS`.
fn start_nonblocking_tcp(addr: std::net::SocketAddr) -> Option<(OwnedFd, bool)> {
    let domain = match addr {
        std::net::SocketAddr::V4(_) => libc::AF_INET,
        std::net::SocketAddr::V6(_) => libc::AF_INET6,
    };
    let raw = unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    set_fd_cloexec(fd.as_raw_fd()).ok()?;
    set_fd_nonblocking(fd.as_raw_fd()).ok()?;
    let one: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    let rc = match addr {
        std::net::SocketAddr::V4(v4) => {
            let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            #[cfg(target_vendor = "apple")]
            {
                sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = v4.port().to_be();
            sa.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes(v4.ip().octets()),
            };
            unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&sa as *const libc::sockaddr_in).cast(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        std::net::SocketAddr::V6(v6) => {
            let mut sa: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            #[cfg(target_vendor = "apple")]
            {
                sa.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
            }
            sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sa.sin6_port = v6.port().to_be();
            sa.sin6_flowinfo = v6.flowinfo();
            sa.sin6_addr = libc::in6_addr {
                s6_addr: v6.ip().octets(),
            };
            sa.sin6_scope_id = v6.scope_id();
            unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&sa as *const libc::sockaddr_in6).cast(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if rc == 0 {
        return Some((fd, false));
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EINPROGRESS) {
        return Some((fd, true));
    }
    None
}

/// Polls up to 2 staggered non-blocking TCP+`"SSH-"` banner probes (zero extra threads, RFC 8305
/// address round-robin) until one receives `"SSH-"` or `stop` becomes true. Cuts worst-case
/// blackhole recovery overshoot in half compared to sequential single-socket probing.
fn wait_for_banner_staggered(
    endpoint: &DirectSshEndpoint,
    probe_timeout: Duration,
    stop: &AtomicBool,
) -> bool {
    const MAX_CONCURRENT: usize = 3;
    let stagger = (probe_timeout / 3).clamp(Duration::from_millis(60), Duration::from_millis(150));
    let mut attempts: Vec<BannerAttempt> = Vec::with_capacity(MAX_CONCURRENT);
    let mut addrs: Vec<std::net::SocketAddr> = Vec::new();
    let mut last_resolve: Option<Instant> = None;
    let mut last_launch: Option<Instant> = None;
    let mut addr_idx = 0usize;

    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        attempts.retain(|a| now < a.deadline);

        let should_launch = if attempts.is_empty() {
            last_launch.is_none_or(|t| now.saturating_duration_since(t) >= BANNER_PROBE_INTERVAL)
        } else if attempts.len() < MAX_CONCURRENT {
            last_launch.is_none_or(|t| now.saturating_duration_since(t) >= stagger)
        } else {
            false
        };

        if should_launch {
            let need_resolve = addrs.is_empty()
                || last_resolve.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(400));
            if need_resolve {
                addrs = resolve_addrs_cancellable(endpoint, probe_timeout, stop);
                last_resolve = Some(Instant::now());
            }
            if stop.load(Ordering::Acquire) {
                return false;
            }
            last_launch = Some(Instant::now());
            if !addrs.is_empty() {
                let addr = addrs[addr_idx % addrs.len()];
                addr_idx = addr_idx.wrapping_add(1);
                if let Some((fd, connecting)) = start_nonblocking_tcp(addr) {
                    attempts.push(BannerAttempt {
                        fd,
                        connecting,
                        buf: [0u8; 4],
                        filled: 0,
                        deadline: Instant::now() + probe_timeout,
                    });
                }
            }
        }

        if attempts.is_empty() {
            let wait_for = last_launch
                .map(|t| BANNER_PROBE_INTERVAL.saturating_sub(t.elapsed()))
                .unwrap_or(BANNER_PROBE_INTERVAL)
                .min(Duration::from_millis(15));
            if !wait_for.is_zero() {
                std::thread::sleep(wait_for);
            }
            continue;
        }

        if matches!(
            poll_banner_attempts(&mut attempts, 15),
            PollBannerOutcome::BannerMatched
        ) {
            return true;
        }
    }
    false
}

/// Watches for an `unreachable -> reachable` transition while an `ssh -N -L` dial is stalled
/// (e.g. bound to a stale pre-DHCP route after macOS wake) or during post-wake backoff. If the
/// very first probe already sees `"SSH-"`, sets `already_up` and exits without signalling
/// recovery so interactive agent/Touch ID prompts and open-port servers are never disturbed.
struct ReachabilityWatcher {
    recovered: Arc<AtomicBool>,
    already_up: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    wait_cv: Arc<(Mutex<()>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ReachabilityWatcher {
    fn start(endpoint: DirectSshEndpoint, probe_timeout: Duration) -> Option<Self> {
        Self::start_inner(endpoint, probe_timeout, None)
    }

    fn start_with_notify(
        endpoint: DirectSshEndpoint,
        probe_timeout: Duration,
        notify: std::sync::Weak<Inner>,
    ) -> Option<Self> {
        Self::start_inner(endpoint, probe_timeout, Some(notify))
    }

    fn start_inner(
        endpoint: DirectSshEndpoint,
        probe_timeout: Duration,
        notify: Option<std::sync::Weak<Inner>>,
    ) -> Option<Self> {
        let recovered = Arc::new(AtomicBool::new(false));
        let already_up = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let wait_cv = Arc::new((Mutex::new(()), Condvar::new()));
        let rec_bg = recovered.clone();
        let up_bg = already_up.clone();
        let done_bg = done.clone();
        let stop_bg = stop.clone();
        let cv_bg = wait_cv.clone();
        let thread = std::thread::Builder::new()
            .name("thurm-ssh-reach".into())
            .spawn(move || {
                let signal = |is_recovered: bool| {
                    if let Some(inner) = notify.as_ref().and_then(|w| w.upgrade()) {
                        let _w = inner.wake.lock();
                        if is_recovered {
                            rec_bg.store(true, Ordering::Release);
                        } else {
                            up_bg.store(true, Ordering::Release);
                        }
                        done_bg.store(true, Ordering::Release);
                        inner.cond.notify_all();
                    } else {
                        if is_recovered {
                            rec_bg.store(true, Ordering::Release);
                        } else {
                            up_bg.store(true, Ordering::Release);
                        }
                        done_bg.store(true, Ordering::Release);
                    }
                    let (mu, cv) = &*cv_bg;
                    let _g = mu.lock();
                    cv.notify_all();
                };
                // First probe: if `"SSH-"` already answers immediately, signal `already_up` and
                // exit so live Touch ID/YubiKey prompts and open-port servers are never disturbed.
                if probe_ssh_banner(&endpoint, probe_timeout, &stop_bg) {
                    signal(false);
                    return;
                }
                if stop_bg.load(Ordering::Acquire) {
                    return;
                }
                // Unreachable/blackholed confirmed: use staggered non-blocking TCP+banner polling
                // (at most 2 concurrent sockets, zero extra threads) to detect recovery quickly.
                if wait_for_banner_staggered(&endpoint, probe_timeout, &stop_bg) {
                    signal(true);
                }
            })
            .ok()?;
        Some(Self {
            recovered,
            already_up,
            done,
            stop,
            wait_cv,
            thread: Some(thread),
        })
    }

    fn wait_slice(&self, timeout: Duration) {
        if self.done.load(Ordering::Acquire) {
            return;
        }
        let (mu, cv) = &*self.wait_cv;
        let mut g = mu.lock();
        if !self.done.load(Ordering::Acquire) {
            cv.wait_for(&mut g, timeout);
        }
    }
}

impl Drop for ReachabilityWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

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
    #[serde(rename = "wireguard")]
    WireGuard,
    Direct,
    Iroh,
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
        let socket = if remote.mode == thurm_config::RemoteMode::Direct {
            String::new()
        } else {
            thurm_config::remote_socket_path(&remote.name)
                .display()
                .to_string()
        };
        Status {
            name: remote.name.clone(),
            host: remote.host.clone(),
            phase: if remote.enabled {
                Phase::Connecting
            } else {
                Phase::Disabled
            },
            message: None,
            socket,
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

    /// Constructs a `Status` snapshot for a `mode = "direct"` host (`Transport::Direct`, no
    /// local daemon socket).
    pub fn new_direct(remote: &RemoteConfig, phase: Phase, message: Option<String>) -> Status {
        Status {
            name: remote.name.clone(),
            host: remote.host.clone(),
            phase,
            message,
            socket: String::new(),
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
            transport: Transport::Direct,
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
    if remote.mode == thurm_config::RemoteMode::Direct {
        Transport::Direct
    } else if remote.tailnet.is_some() {
        Transport::Tailnet
    } else if remote.iroh.is_some() {
        Transport::Iroh
    } else if remote.wireguard.is_some() {
        Transport::WireGuard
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

/// Faster initial retry schedule used only during transient post-connect / post-wake recovery
/// (while Wi-Fi, DHCP, DNS, or VPN is coming back up after sleep). Keeps retry intervals under
/// 1s during the first ~5s of post-wake network bringup, then transitions into standard
/// exponential backoff up to [`MAX_BACKOFF`].
fn recovery_backoff(attempt: u32) -> Duration {
    match attempt {
        0 => Duration::from_millis(150),
        1 => Duration::from_millis(200),
        2 => Duration::from_millis(250),
        3 => Duration::from_millis(350),
        4 => Duration::from_millis(450),
        5 => Duration::from_millis(550),
        6 => Duration::from_millis(700),
        7 => Duration::from_millis(800),
        8 => Duration::from_secs(1),
        n => backoff(n - 8),
    }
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
    pub capabilities: Vec<String>,
    /// Its [`Request::DaemonId`], when asked for and it has one (a daemon from before
    /// [`thurm_proto::CAP_DAEMON_ID`] doesn't).
    pub daemon_id: Option<String>,
}

/// Like [`ping`], also asking for the daemon's identifier.
pub fn identify(socket: &Path, timeout: Duration) -> Result<Hello, PingError> {
    identify_opt(socket, timeout, true)
}

fn identify_opt(socket: &Path, timeout: Duration, need_daemon_id: bool) -> Result<Hello, PingError> {
    let stream = UnixStream::connect(socket).map_err(|e| PingError::Unreachable(e.to_string()))?;
    hello_stream(stream, timeout, need_daemon_id)
}

/// Says Hello on `stream`; with `identify`, then asks a daemon that can say for its identifier.
pub fn hello_stream(
    stream: UnixStream,
    timeout: Duration,
    identify: bool,
) -> Result<Hello, PingError> {
    hello_stream_reusable(stream, timeout, identify).map(|(_, hello)| hello)
}

fn hello_stream_cancellable_reusable(
    stream: UnixStream,
    timeout: Duration,
    identify: bool,
    cancel: &AtomicBool,
) -> Result<(Option<UnixStream>, Hello), PingError> {
    hello_stream_reusable_inner(stream, timeout, identify, Some(cancel), identify)
}

#[cfg(test)]
fn hello_stream_cancellable(
    stream: UnixStream,
    timeout: Duration,
    identify: bool,
    cancel: &AtomicBool,
) -> Result<Hello, PingError> {
    hello_stream_cancellable_reusable(stream, timeout, identify, cancel).map(|(_, hello)| hello)
}

const MAX_HELLO_SKIP_FRAMES: usize = 64;

pub(crate) struct DeadlineStream<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
    cancel: Option<&'a AtomicBool>,
}

impl<'a> DeadlineStream<'a> {
    pub(crate) fn new(
        stream: &'a mut UnixStream,
        deadline: Instant,
        cancel: Option<&'a AtomicBool>,
    ) -> Self {
        Self {
            stream,
            deadline,
            cancel,
        }
    }

    fn remaining(&self) -> std::io::Result<Duration> {
        if self.cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "cancelled",
            ));
        }
        let now = Instant::now();
        if now >= self.deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "handshake timed out",
            ));
        }
        Ok(self.deadline.saturating_duration_since(now))
    }
}

impl std::io::Read for DeadlineStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.is_some() {
            loop {
                let rem = self.remaining()?;
                let wait_ms = rem
                    .min(Duration::from_millis(50))
                    .as_millis()
                    .clamp(1, i32::MAX as u128) as libc::c_int;
                let mut fds = [libc::pollfd {
                    fd: self.stream.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                }];
                let rc = poll_fds(&mut fds, wait_ms)?;
                if rc == 0 {
                    continue;
                }
                let rem = self.remaining()?;
                let _ = self.stream.set_read_timeout(Some(rem));
                return self.stream.read(buf);
            }
        }
        let rem = self.remaining()?;
        let _ = self.stream.set_read_timeout(Some(rem));
        self.stream.read(buf)
    }
}

impl std::io::Write for DeadlineStream<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let rem = self.remaining()?;
        let _ = self.stream.set_write_timeout(Some(rem));
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let rem = self.remaining()?;
        let _ = self.stream.set_write_timeout(Some(rem));
        self.stream.flush()
    }
}

/// Like [`hello_stream`], reading directly from `stream` without a `BufReader` and clearing
/// read/write timeouts before returning `(Some(stream), Hello)` so the stream can be spliced
/// cleanly. If the optional `Request::DaemonId` exchange fails or times out, returns `(None, Hello)`
/// so callers never splice a mid-frame or desynchronized stream.
pub(crate) fn hello_stream_reusable(
    stream: UnixStream,
    timeout: Duration,
    identify: bool,
) -> Result<(Option<UnixStream>, Hello), PingError> {
    hello_stream_reusable_inner(stream, timeout, identify, None, false)
}

fn hello_stream_reusable_inner(
    mut stream: UnixStream,
    timeout: Duration,
    identify: bool,
    cancel: Option<&AtomicBool>,
    pipeline_daemon_id: bool,
) -> Result<(Option<UnixStream>, Hello), PingError> {
    use std::io::Write as _;
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
    let mut io = DeadlineStream {
        stream: &mut stream,
        deadline,
        cancel,
    };
    let pipelined = identify && pipeline_daemon_id;
    let mut out_buf = Vec::with_capacity(256);
    codec::write_message(
        &mut out_buf,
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
    if pipelined {
        codec::write_message(
            &mut out_buf,
            &Envelope {
                id: 2,
                request: Request::DaemonId,
            },
        )
        .map_err(|e| PingError::Unreachable(e.to_string()))?;
    }
    io.write_all(&out_buf)
        .map_err(|e| PingError::Unreachable(e.to_string()))?;
    let mut skipped = 0usize;
    let (version, build, capabilities) = loop {
        match codec::read_message::<_, ServerMessage>(&mut io) {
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
            Ok(Some(_)) => {
                skipped += 1;
                if skipped >= MAX_HELLO_SKIP_FRAMES {
                    return Err(PingError::Unreachable(
                        "too many non-matching frames during handshake".into(),
                    ));
                }
            }
            Ok(None) => return Err(PingError::Unreachable("connection closed".into())),
            Err(e) => return Err(PingError::Unreachable(e.to_string())),
        }
    };
    let mut hello = Hello {
        version,
        build,
        capabilities: capabilities.clone(),
        daemon_id: None,
    };
    let mut reusable = !pipelined;
    if identify && capabilities.iter().any(|c| c == thurm_proto::CAP_DAEMON_ID) {
        // Answered or not, the daemon is there: an identifier it can't give is an unknown one.
        reusable = false;
        let asked = if pipelined {
            Ok(())
        } else {
            codec::write_message(
                &mut io,
                &Envelope {
                    id: 2,
                    request: Request::DaemonId,
                },
            )
        };
        if asked.is_ok() {
            let mut did_skipped = 0usize;
            loop {
                match codec::read_message::<_, ServerMessage>(&mut io) {
                    Ok(Some(ServerMessage::Response { id: 2, result })) => {
                        if let Ok(Response::Text(id)) = result {
                            hello.daemon_id = Some(id).filter(|i| !i.trim().is_empty());
                        }
                        reusable = true;
                        break;
                    }
                    Ok(Some(_)) => {
                        did_skipped += 1;
                        if did_skipped >= MAX_HELLO_SKIP_FRAMES {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
    }
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(None);
    Ok((reusable.then_some(stream), hello))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingError {
    Unreachable(String),
    /// The daemon speaks this other protocol.
    Protocol(u32),
}

pub(crate) fn mismatched_protocol(error: &str) -> Option<u32> {
    let rest = error.split("protocol mismatch: daemon ").nth(1)?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

type Listener = Box<dyn Fn(&Status) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KickMode {
    /// Wake backoff sleep and reset the attempt counter.
    Retry,
    /// Wake backoff sleep and, if connected, probe the tunnel and replace it when dead.
    /// Does not cancel an already-in-flight connect attempt.
    Probe,
    /// Like [`KickMode::Probe`], and also cancels any in-flight connect attempt so a fresh
    /// attempt starts immediately on the new network/wake state.
    Reset,
}

impl KickMode {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Reset, _) | (_, Self::Reset) => Self::Reset,
            (Self::Probe, _) | (_, Self::Probe) => Self::Probe,
            (Self::Retry, Self::Retry) => Self::Retry,
        }
    }

    fn should_probe(self) -> bool {
        matches!(self, Self::Probe | Self::Reset)
    }
}

#[derive(Default)]
struct WakeState {
    pending: Option<KickMode>,
    in_flight_cancel: Option<Arc<AtomicBool>>,
    in_flight_stream: Option<UnixStream>,
}

struct StreamCancelGuard<'a> {
    inner: &'a Inner,
}

impl Drop for StreamCancelGuard<'_> {
    fn drop(&mut self) {
        self.inner.wake.lock().in_flight_stream = None;
    }
}

struct ConnectCancelGuard<'a> {
    inner: &'a Inner,
    cancel: Arc<AtomicBool>,
}

impl Drop for ConnectCancelGuard<'_> {
    fn drop(&mut self) {
        let mut w = self.inner.wake.lock();
        if w.in_flight_cancel
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &self.cancel))
        {
            w.in_flight_cancel = None;
        }
    }
}

struct Inner {
    remote: Mutex<RemoteConfig>,
    /// `None` for a host reached over the tailnet only.
    ssh: Mutex<Option<Ssh>>,
    /// Optional `[wireguard.<name>]` profile config paired with `remote.wireguard`.
    wireguard: Mutex<Option<thurm_config::WireGuardConfig>>,
    status: Mutex<Status>,
    /// Pending kick and cancellation handle for an in-flight connect attempt.
    wake: Mutex<WakeState>,
    /// Cached `(settings, remote_socket)` from the last successful SSH connection so reconnects
    /// skip `probe_and_start` when the remote daemon is still running.
    cached_remote_socket: Mutex<Option<(u64, String)>>,
    /// Cached `(settings, direct_endpoint)` from the latest `ssh -G` for non-ProxyJump/ProxyCommand
    /// SSH targets so post-wake transient recovery can wake promptly when TCP+banner returns.
    cached_direct_endpoint: Mutex<Option<(u64, DirectSshEndpoint)>>,
    /// Short-lived cache of the verified `ssh -G` output across rapid retries in one reconnect burst.
    cached_effective_config: Mutex<Option<CachedEffectiveConfig>>,
    /// Measured Hello+DaemonId RTT (ms) on the last successful SSH connect for adaptive wake grace
    /// and banner-probe timeouts (0 = unmeasured).
    last_hello_ms: AtomicU64,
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
    remote_dir: Option<PathBuf>,
    iroh_override: Option<(thurm_iroh::IrohClient, thurm_iroh::IrohTarget)>,
}

/// Where one connection attempt goes, read at once ([`Inner::destination`]).
#[derive(Clone, Debug)]
struct Destination {
    settings: u64,
    ssh: Option<Ssh>,
    socket: Option<String>,
    tailnet: Option<String>,
    iroh: Option<thurm_config::IrohRemoteTarget>,
    wireguard_name: Option<String>,
    wireguard_config: Option<thurm_config::WireGuardConfig>,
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
        Self::start_with_wireguard(remote, ssh, None, write_state, listener)
    }

    /// Like [`Supervisor::start`], supplying the resolved `[wireguard.<name>]` profile when
    /// `remote.wireguard` is configured.
    pub fn start_with_wireguard(
        remote: RemoteConfig,
        ssh: Option<Ssh>,
        wireguard: Option<thurm_config::WireGuardConfig>,
        write_state: bool,
        listener: impl Fn(&Status) + Send + Sync + 'static,
    ) -> Supervisor {
        Self::start_inner(remote, ssh, wireguard, write_state, None, None, listener)
    }

    /// Starts supervising an Iroh remote with an explicit [`thurm_iroh::IrohClient`] and
    /// [`thurm_iroh::IrohTarget`] (used for deterministic offline loopback tests).
    #[doc(hidden)]
    pub fn start_with_iroh(
        remote: RemoteConfig,
        remote_dir: Option<PathBuf>,
        write_state: bool,
        client: thurm_iroh::IrohClient,
        target: thurm_iroh::IrohTarget,
        listener: impl Fn(&Status) + Send + Sync + 'static,
    ) -> Supervisor {
        Self::start_inner(
            remote,
            None,
            None,
            write_state,
            remote_dir,
            Some((client, target)),
            listener,
        )
    }

    #[cfg(test)]
    fn start_in_dir(
        remote: RemoteConfig,
        ssh: Option<Ssh>,
        remote_dir: PathBuf,
        listener: impl Fn(&Status) + Send + Sync + 'static,
    ) -> Supervisor {
        Self::start_inner(remote, ssh, None, false, Some(remote_dir), None, listener)
    }

    fn start_inner(
        remote: RemoteConfig,
        ssh: Option<Ssh>,
        wireguard: Option<thurm_config::WireGuardConfig>,
        write_state: bool,
        remote_dir: Option<PathBuf>,
        iroh_override: Option<(thurm_iroh::IrohClient, thurm_iroh::IrohTarget)>,
        listener: impl Fn(&Status) + Send + Sync + 'static,
    ) -> Supervisor {
        let mut initial = Status::new(&remote);
        if let Some(ref dir) = remote_dir
            && remote.mode != thurm_config::RemoteMode::Direct
        {
            initial.socket = dir.join(format!("{}.sock", remote.name)).display().to_string();
        }
        let inner = Arc::new(Inner {
            status: Mutex::new(initial),
            remote: Mutex::new(remote),
            ssh: Mutex::new(ssh),
            wireguard: Mutex::new(wireguard),
            wake: Mutex::new(WakeState::default()),
            cached_remote_socket: Mutex::new(None),
            cached_direct_endpoint: Mutex::new(None),
            cached_effective_config: Mutex::new(None),
            last_hello_ms: AtomicU64::new(0),
            reconfigured: AtomicBool::new(false),
            settings: AtomicU64::new(0),
            connecting: Mutex::new(None),
            cond: Condvar::new(),
            stop: AtomicBool::new(false),
            listener: Box::new(listener),
            write_state,
            remote_dir,
            iroh_override,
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
    /// checked and replaced when it no longer answers. Does not cancel an already-in-flight
    /// connect attempt.
    pub fn kick(&self, restart: bool) {
        self.signal(if restart {
            KickMode::Probe
        } else {
            KickMode::Retry
        });
    }

    /// Retry now and probe any connected tunnel (after sleep wake, network recovery, or explicit
    /// retry). For SSH supervisors, also cancels any in-flight connect attempt (including
    /// WireGuard pool waits and Hello handshakes). For tailnet relays, wakes backoff sleeps and
    /// probes connected relays without cancelling an in-flight tailnet dial.
    pub fn reset(&self) {
        self.signal(KickMode::Reset);
    }

    fn signal(&self, mode: KickMode) {
        let wake_wg = {
            let mut w = self.inner.wake.lock();
            w.pending = Some(match w.pending {
                Some(prev) => prev.merge(mode),
                None => mode,
            });
            let mut wake_wg = false;
            if mode == KickMode::Reset {
                if let Some(ref cancel) = w.in_flight_cancel {
                    cancel.store(true, Ordering::Release);
                    wake_wg = true;
                }
                if let Some(ref stream) = w.in_flight_stream {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
            }
            self.inner.cond.notify_all();
            wake_wg
        };
        if wake_wg {
            crate::wireguard::WgPool::shared().notify_waiters();
        }
        if mode.should_probe() {
            let is_iroh = {
                let r = self.inner.remote.lock();
                r.tailnet.is_none() && r.iroh.is_some()
            };
            if is_iroh {
                crate::iroh::notify_iroh_network_change();
                if let Some((ref client, _)) = self.inner.iroh_override {
                    client.network_change();
                }
            }
        }
    }

    /// The destination settings now in force; a status of a connection made with them, or later
    /// ones, says so in [`Status::settings`].
    pub fn settings(&self) -> u64 {
        self.inner.settings.load(Ordering::SeqCst)
    }

    /// Picks up an edited `[[remote]]` entry (the tunnel is replaced when the host or the
    /// socket changed).
    pub fn update(&self, remote: RemoteConfig) -> Result<(), String> {
        self.update_with_wireguard(remote, None)
    }

    /// Like [`Supervisor::update`], supplying the updated `[wireguard.<name>]` profile config.
    pub fn update_with_wireguard(
        &self,
        remote: RemoteConfig,
        wireguard: Option<thurm_config::WireGuardConfig>,
    ) -> Result<(), String> {
        self.update_with_config(remote, wireguard, None)
    }

    /// Like [`Supervisor::update_with_wireguard`], also updating the configured SSH agent when
    /// `ssh_agent` is provided.
    pub fn update_with_config(
        &self,
        remote: RemoteConfig,
        wireguard: Option<thurm_config::WireGuardConfig>,
        ssh_agent: Option<crate::SshAgentConfig>,
    ) -> Result<(), String> {
        let ssh = remote.ssh_target().map(Ssh::new).transpose()?;
        let (changed, moved, agent_changed) = {
            // The ssh target, the remote entry, wireguard profile, and settings number change
            // together, under the lock `connect` takes its destination under: a connection never
            // pairs the new number with the old target.
            let mut cur = self.inner.remote.lock();
            let mut cur_wg = self.inner.wireguard.lock();
            let moved = cur.host != remote.host
                || cur.socket != remote.socket
                || cur.tailnet != remote.tailnet
                || cur.iroh != remote.iroh
                || cur.wireguard != remote.wireguard
                || *cur_wg != wireguard;
            let changed = moved || cur.enabled != remote.enabled;
            let mut agent_changed = false;
            let mut current = self.inner.ssh.lock();
            if moved {
                let extra = current.as_ref().map(|c| c.extra.clone());
                let prev_agent = current
                    .as_ref()
                    .map(|c| c.ssh_agent.clone())
                    .unwrap_or_default();
                let next_agent = ssh_agent.unwrap_or(prev_agent);
                *current = ssh.map(|ssh| Ssh {
                    extra: extra.unwrap_or(ssh.extra.clone()),
                    ssh_agent: next_agent,
                    ..ssh
                });
                *cur_wg = wireguard;
                self.inner.settings.fetch_add(1, Ordering::SeqCst);
            } else if let Some(next_agent) = ssh_agent
                && let Some(cur_ssh) = current.as_mut()
                && cur_ssh.ssh_agent != next_agent
            {
                cur_ssh.ssh_agent = next_agent;
                agent_changed = true;
            }
            *cur = remote.clone();
            (changed, moved, agent_changed)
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
            *self.inner.cached_remote_socket.lock() = None;
            *self.inner.cached_direct_endpoint.lock() = None;
            *self.inner.cached_effective_config.lock() = None;
            self.inner.last_hello_ms.store(0, Ordering::Relaxed);
            self.inner.reconfigured.store(true, Ordering::SeqCst);
        }
        if moved {
            self.reset();
        } else if changed {
            self.kick(true);
        } else if agent_changed && self.inner.status.lock().phase != Phase::Connected {
            self.kick(false);
        }
        Ok(())
    }

    /// Forces the supervisor to tear down its current tunnel and re-dial using the latest
    /// configuration and disk files (e.g. after a referenced WireGuard `config_file` is updated
    /// in place without changing the `WireGuardConfig` path field).
    pub fn force_reconnect(&self) {
        {
            let _cur = self.inner.remote.lock();
            let _cur_wg = self.inner.wireguard.lock();
            self.inner.settings.fetch_add(1, Ordering::SeqCst);
        }
        {
            let mut status = self.inner.status.lock();
            status.via = None;
            status.daemon_id = None;
        }
        *self.inner.cached_remote_socket.lock() = None;
        *self.inner.cached_direct_endpoint.lock() = None;
        *self.inner.cached_effective_config.lock() = None;
        self.inner.last_hello_ms.store(0, Ordering::Relaxed);
        self.inner.reconfigured.store(true, Ordering::SeqCst);
        self.reset();
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let wake_wg = {
            let w = self.inner.wake.lock();
            self.inner.stop.store(true, Ordering::Release);
            let mut wake_wg = false;
            if let Some(ref cancel) = w.in_flight_cancel {
                cancel.store(true, Ordering::Release);
                wake_wg = true;
            }
            if let Some(ref stream) = w.in_flight_stream {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            self.inner.cond.notify_all();
            wake_wg
        };
        if wake_wg {
            crate::wireguard::WgPool::shared().notify_waiters();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

enum HoldOutcome {
    /// A speculative wake replacement succeeded and atomically took over the local socket.
    Replaced(Tunnel),
    Ended {
        reason: String,
        /// True when the tunnel was dropped by a failed requested probe (wake/network reset or
        /// client disconnect check), so `run` bypasses accumulated backoff.
        probe_failed: bool,
    },
    Failed {
        failure: Failure,
        /// True when a requested wake/restart probe failed during fresh dial, so `run` resets
        /// accumulated backoff instead of sleeping up to `MAX_BACKOFF`.
        probe_failed: bool,
    },
}

#[derive(Debug)]
enum Failure {
    Attention(String),
    Transient(String),
    NotInstalled(String),
    Upgrade(String),
    /// The host's daemon was down and has been started: try again right away.
    Restarted(String),
    /// Superseded by a wake/network reset: retry immediately with zero backoff.
    Cancelled,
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
    reaped: bool,
    stderr: Arc<Mutex<String>>,
    eof_r: Option<OwnedFd>,
    stderr_eof: Arc<AtomicBool>,
    front_relay: Option<SshFrontRelay>,
    _wg_bridge: Option<crate::wireguard::WgTcpBridge>,
    wg_tunnel: Option<Arc<thurm_wg::WgTunnel>>,
    wg_pool_key: Option<String>,
}

impl Tunnel {
    fn stderr(&self) -> String {
        self.stderr.lock().trim().to_owned()
    }

    /// `Some(status)` once ssh has exited and been reaped.
    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        if self.reaped {
            return None;
        }
        match self.child.try_wait() {
            Ok(Some(s)) => {
                self.reaped = true;
                Some(s)
            }
            Ok(None) => None,
            Err(_) => {
                self.reaped = true;
                None
            }
        }
    }

    /// `Some(exit code)` once ssh is gone.
    fn exited(&mut self) -> Option<Option<i32>> {
        if self.reaped {
            return Some(None);
        }
        match self.child.try_wait() {
            Ok(Some(s)) => {
                self.reaped = true;
                Some(s.code())
            }
            Ok(None) => None,
            Err(_) => {
                self.reaped = true;
                Some(None)
            }
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.front_relay = None;
        if self.reaped {
            return;
        }
        #[cfg(unix)]
        {
            let pid = self.child.id();
            if pid > 1 && pid <= libc::pid_t::MAX as u32 {
                unsafe {
                    libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                }
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.reaped = true;
    }
}

fn set_fd_cloexec(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn set_fd_nonblocking(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    let status = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if status < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, status | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn cloexec_nonblocking_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_fd_cloexec(r.as_raw_fd())?;
    set_fd_cloexec(w.as_raw_fd())?;
    set_fd_nonblocking(r.as_raw_fd())?;
    set_fd_nonblocking(w.as_raw_fd())?;
    Ok((r, w))
}

pub(crate) fn poll_fds(fds: &mut [libc::pollfd], timeout_ms: libc::c_int) -> std::io::Result<libc::c_int> {
    loop {
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc >= 0 {
            return Ok(rc);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn wait_stderr_eof(eof_r: Option<&OwnedFd>, timeout: Duration) -> bool {
    let Some(fd) = eof_r else {
        std::thread::sleep(timeout.min(Duration::from_millis(50)));
        return false;
    };
    let mut fds = [libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN | libc::POLLHUP,
        revents: 0,
    }];
    match poll_fds(
        &mut fds,
        timeout.as_millis().min(i32::MAX as u128) as libc::c_int,
    ) {
        Ok(rc) => {
            rc > 0
                && (fds[0].revents
                    & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                    != 0
        }
        Err(_) => false,
    }
}

#[cfg(target_vendor = "apple")]
struct TunnelWaiter {
    kq: OwnedFd,
    _dir: Option<OwnedFd>,
}

#[cfg(target_vendor = "apple")]
impl TunnelWaiter {
    fn new(local: &Path, eof_r: Option<&OwnedFd>) -> Option<Self> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let kq_raw = unsafe { libc::kqueue() };
        if kq_raw < 0 {
            return None;
        }
        let kq = unsafe { OwnedFd::from_raw_fd(kq_raw) };
        if set_fd_cloexec(kq.as_raw_fd()).is_err() {
            return None;
        }
        let dir = local.parent().and_then(|p| {
            let c_dir = CString::new(p.as_os_str().as_bytes()).ok()?;
            let fd = unsafe { libc::open(c_dir.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
            if fd >= 0 {
                Some(unsafe { OwnedFd::from_raw_fd(fd) })
            } else {
                None
            }
        });
        let mut changes = Vec::new();
        if let Some(ref d) = dir {
            changes.push(libc::kevent {
                ident: d.as_raw_fd() as libc::uintptr_t,
                filter: libc::EVFILT_VNODE,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: libc::NOTE_WRITE | libc::NOTE_RENAME | libc::NOTE_EXTEND,
                data: 0,
                udata: std::ptr::null_mut(),
            });
        }
        if let Some(e) = eof_r {
            changes.push(libc::kevent {
                ident: e.as_raw_fd() as libc::uintptr_t,
                filter: libc::EVFILT_READ,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            });
        }
        if !changes.is_empty() {
            let rc = unsafe {
                libc::kevent(
                    kq.as_raw_fd(),
                    changes.as_ptr(),
                    changes.len() as libc::c_int,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            if rc < 0 {
                return None;
            }
        }
        Some(Self { kq, _dir: dir })
    }

    fn wait(&self, timeout: Duration) {
        let mut out = [libc::kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        }; 2];
        let ts = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos() as libc::c_long,
        };
        loop {
            let rc = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    out.as_mut_ptr(),
                    out.len() as libc::c_int,
                    &ts,
                )
            };
            if rc >= 0 {
                break;
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                break;
            }
        }
    }
}

/// A connected host's tunnel.
enum Link {
    Ssh(Tunnel),
    Tailnet(Relay),
    Iroh(crate::iroh::IrohRelay),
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

type Preopened = (UnixStream, thurm_tailnet_client::Session);

/// What a relay's connections tell it, and the supervisor reads.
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
    wake_w: UnixStream,
    preopened: Mutex<Option<Preopened>>,
}

impl RelayShared {
    fn new(wake_w: UnixStream, preopened: Option<Preopened>) -> Self {
        Self {
            stop: AtomicBool::new(false),
            failure: Mutex::new(None),
            route: Mutex::new(None),
            conns: Mutex::new(HashMap::new()),
            wake_w,
            preopened: Mutex::new(preopened),
        }
    }
}

impl Relay {
    #[cfg(test)]
    fn start(
        listener: UnixListener,
        target: TailnetTarget,
        dial_socket: PathBuf,
        name: &str,
    ) -> std::io::Result<Relay> {
        Self::start_with_preopened(listener, target, dial_socket, name, None)
    }

    fn start_with_preopened(
        listener: UnixListener,
        target: TailnetTarget,
        dial_socket: PathBuf,
        name: &str,
        preopened: Option<Preopened>,
    ) -> std::io::Result<Relay> {
        // Polled, so stopping doesn't wait for a connection.
        listener.set_nonblocking(true)?;
        let (wake_r, wake_w) = thurm_config::unix_socket_pair()?;
        wake_r.set_nonblocking(true)?;
        let shared = Arc::new(RelayShared::new(wake_w, preopened));
        let ours = shared.clone();
        let target = Arc::new(target);
        let dial_socket = Arc::new(dial_socket);
        let thread = std::thread::Builder::new()
            .name(format!("relay-{name}"))
            .spawn(move || {
                let next = AtomicU64::new(0);
                while !ours.stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            let id = next.fetch_add(1, Ordering::Relaxed);
                            match conn.try_clone() {
                                Ok(c) => ours.conns.lock().insert(id, c),
                                Err(_) => continue,
                            };
                            let (target, dial_socket) = (target.clone(), dial_socket.clone());
                            let shared = ours.clone();
                            if let Err(e) = std::thread::Builder::new()
                                .name("thurm-relay-conn".into())
                                .spawn(move || {
                                    relay_one(conn, &target, &dial_socket, &shared);
                                    shared.conns.lock().remove(&id);
                                })
                            {
                                ours.conns.lock().remove(&id);
                                *ours.failure.lock() = Some(RelayFailure::Local(format!(
                                    "spawning relay handler: {e}"
                                )));
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            let mut fds = [
                                libc::pollfd {
                                    fd: listener.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                                libc::pollfd {
                                    fd: wake_r.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                            ];
                            let _ = poll_fds(&mut fds, -1);
                        }
                        Err(e) => {
                            *ours.failure.lock() =
                                Some(RelayFailure::Local(format!("the local socket: {e}")));
                            let mut fds = [libc::pollfd {
                                fd: wake_r.as_raw_fd(),
                                events: libc::POLLIN,
                                revents: 0,
                            }];
                            let _ = poll_fds(&mut fds, 500);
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
        self.shared.stop.store(true, Ordering::Release);
        let _ = self.shared.wake_w.shutdown(std::net::Shutdown::Write);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        for (_, conn) in self.shared.conns.lock().drain() {
            let _ = conn.shutdown(std::net::Shutdown::Both);
        }
        drop(self.shared.preopened.lock().take());
    }
}

pub(crate) fn preopened_healthy(stream: &UnixStream) -> bool {
    let mut fds = [libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN | libc::POLLERR | libc::POLLHUP,
        revents: 0,
    }];
    let Ok(_) = poll_fds(&mut fds, 0) else {
        return false;
    };
    if (fds[0].revents & (libc::POLLERR | libc::POLLHUP)) != 0 {
        return false;
    }
    if (fds[0].revents & libc::POLLIN) != 0 {
        // Distinguish queued unsolicited frames (e.g. ConfigReloaded) from peer EOF.
        let mut b = 0u8;
        let n = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                (&mut b as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n == 0 {
            return false;
        }
        if n < 0 {
            let err = std::io::Error::last_os_error();
            return err.kind() == std::io::ErrorKind::WouldBlock;
        }
    }
    true
}

/// Carries one local connection over its own tailnet connection until either side ends, unless
/// the relay stopped meanwhile.
fn relay_one(conn: UnixStream, target: &TailnetTarget, dial_socket: &Path, shared: &RelayShared) {
    // An accepted socket inherits the listener's non-blocking mode on macOS.
    if conn.set_nonblocking(false).is_err() {
        return;
    }
    if shared.stop.load(Ordering::Acquire) {
        return;
    }
    let preopened = shared.preopened.lock().take();
    if let Some((pre_stream, pre_session)) = preopened {
        if preopened_healthy(&pre_stream) && pre_stream.set_nonblocking(false).is_ok() {
            if shared.stop.load(Ordering::Acquire) {
                return;
            }
            splice(conn, pre_stream);
            drop(pre_session);
            return;
        }
        drop(pre_stream);
        drop(pre_session);
    }
    let opened = match tn::open(target, dial_socket, thurm_tailnet_client::CONNECT_TIMEOUT) {
        Ok(o) => o,
        Err(e) => {
            *shared.failure.lock() = Some(RelayFailure::Open(e));
            return;
        }
    };
    // Stopped while dialing: the host was disabled, removed or moved; don't reach the old one.
    if shared.stop.load(Ordering::Acquire) {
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

/// Hands off the already-open, already-verified SSH `direct-streamlocal` channel from
/// `await_tunnel` to the first local client connecting to `<name>.sock` (saving 1 full WAN RTT
/// of `SSH_MSG_CHANNEL_OPEN`), then immediately atomically renames the backend `ssh -N -L` socket
/// back onto `<name>.sock` so all subsequent clients connect directly to `ssh` with zero relay.
struct SshFrontShared {
    stop_accept: AtomicBool,
    shutdown_active: AtomicBool,
    restored: AtomicBool,
    local: PathBuf,
    backend: PathBuf,
    preopened: Mutex<Option<UnixStream>>,
    conns: Mutex<Vec<UnixStream>>,
    wake_w: UnixStream,
}

struct SshFrontRelay {
    shared: Arc<SshFrontShared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SshFrontRelay {
    fn install(source_sock: &Path, local: &Path, pre_stream: UnixStream) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt;
        let backend = local.with_extension("b");
        let front_tmp = local.with_extension("f");
        if backend == local || front_tmp == local || backend == source_sock || front_tmp == source_sock {
            return None;
        }
        let _ = std::fs::remove_file(&front_tmp);
        let _ = std::fs::remove_file(&backend);
        let listener = UnixListener::bind(&front_tmp).ok()?;
        if std::fs::set_permissions(&front_tmp, std::fs::Permissions::from_mode(0o600)).is_err() {
            let _ = std::fs::remove_file(&front_tmp);
            return None;
        }
        if listener.set_nonblocking(true).is_err() {
            let _ = std::fs::remove_file(&front_tmp);
            return None;
        }
        let (wake_r, wake_w) = match thurm_config::unix_socket_pair() {
            Ok((r, w)) if r.set_nonblocking(true).is_ok() => (r, w),
            _ => {
                let _ = std::fs::remove_file(&front_tmp);
                return None;
            }
        };
        if std::fs::rename(source_sock, &backend).is_err() {
            let _ = std::fs::remove_file(&front_tmp);
            return None;
        }
        if std::fs::rename(&front_tmp, local).is_err() {
            let _ = std::fs::rename(&backend, source_sock);
            let _ = std::fs::remove_file(&front_tmp);
            return None;
        }
        let shared = Arc::new(SshFrontShared {
            stop_accept: AtomicBool::new(false),
            shutdown_active: AtomicBool::new(false),
            restored: AtomicBool::new(false),
            local: local.to_path_buf(),
            backend,
            preopened: Mutex::new(Some(pre_stream)),
            conns: Mutex::new(Vec::new()),
            wake_w,
        });
        let ours = shared.clone();
        let thread = match std::thread::Builder::new()
            .name("thurm-ssh-front".into())
            .spawn(move || {
                let handle_conn = |conn: UnixStream, shared: &Arc<SshFrontShared>| {
                    if conn.set_nonblocking(false).is_err() {
                        return;
                    }
                    {
                        let mut conns = shared.conns.lock();
                        if shared.shutdown_active.load(Ordering::Acquire) {
                            return;
                        }
                        if let Ok(c) = conn.try_clone() {
                            conns.push(c);
                        }
                    }
                    let pre = shared.preopened.lock().take();
                    let shared_c = Arc::clone(shared);
                    let _ = std::thread::Builder::new()
                        .name("thurm-ssh-front-conn".into())
                        .spawn(move || {
                            let upstream = match pre {
                                Some(s) if preopened_healthy(&s) && s.set_nonblocking(false).is_ok() => {
                                    Some(s)
                                }
                                _ => {
                                    // Connect to backend if still there, else restored local.
                                    UnixStream::connect(&shared_c.backend)
                                        .or_else(|_| UnixStream::connect(&shared_c.local))
                                        .ok()
                                }
                            };
                            if let Some(up) = upstream
                                && !shared_c.shutdown_active.load(Ordering::Acquire)
                            {
                                splice(conn, up);
                            }
                        });
                };

                while !ours.stop_accept.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            // Restore direct `ssh -N -L` socket at `local` immediately so every
                            // future connection bypasses this one-shot handoff relay.
                            if !ours.restored.swap(true, Ordering::AcqRel) {
                                let _ = std::fs::rename(&ours.backend, &ours.local);
                            }
                            handle_conn(conn, &ours);
                            // Drain any already-queued connections on the replaced listener.
                            const MAX_DRAIN: usize = 16;
                            for _ in 0..MAX_DRAIN {
                                match listener.accept() {
                                    Ok((extra, _)) => handle_conn(extra, &ours),
                                    Err(_) => break,
                                }
                            }
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            let mut fds = [
                                libc::pollfd {
                                    fd: listener.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                                libc::pollfd {
                                    fd: wake_r.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                            ];
                            let _ = poll_fds(&mut fds, -1);
                        }
                        Err(_) => break,
                    }
                }
            }) {
            Ok(t) => t,
            Err(_) => {
                let _ = std::fs::rename(&shared.backend, &shared.local);
                return None;
            }
        };
        Some(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Stops accepting new connections on the front relay, drops any unused preopened stream, and
    /// restores `ssh -N -L`'s socket directly onto `local` without closing already-active clients.
    fn restore_direct(&mut self) {
        self.shared.stop_accept.store(true, Ordering::Release);
        drop(self.shared.preopened.lock().take());
        let _ = self.shared.wake_w.shutdown(std::net::Shutdown::Write);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if !self.shared.restored.swap(true, Ordering::AcqRel) {
            let _ = std::fs::rename(&self.shared.backend, &self.shared.local);
        }
    }
}

impl Drop for SshFrontRelay {
    fn drop(&mut self) {
        self.shared.stop_accept.store(true, Ordering::Release);
        self.shared.shutdown_active.store(true, Ordering::Release);
        drop(self.shared.preopened.lock().take());
        let _ = self.shared.wake_w.shutdown(std::net::Shutdown::Write);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        for c in self.shared.conns.lock().drain(..) {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }
        let _ = std::fs::remove_file(&self.shared.backend);
    }
}

/// Copies both ways until either side ends, then closes both.
pub(crate) fn splice(a: UnixStream, b: UnixStream) {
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
    let Ok(up) = std::thread::Builder::new()
        .name("thurm-relay-splice".into())
        .spawn(move || {
            let mut b_wr = &b2;
            let _ = std::io::copy(&mut a_rd, &mut b_wr);
            close(&a2, &b2);
        })
    else {
        close(&a, &b);
        return;
    };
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
        let name = self.remote.lock().name.clone();
        match &self.remote_dir {
            Some(dir) => dir.join(format!("{name}.sock")),
            None => thurm_config::remote_socket_path(&name),
        }
    }

    fn prepare_remote_dir(&self) -> std::io::Result<PathBuf> {
        match &self.remote_dir {
            Some(dir) => crate::ssh::prepare_dir_in(dir),
            None => crate::ssh::prepare_dir(),
        }
    }

    fn run(self: Arc<Self>) {
        let name = self.remote.lock().name.clone();
        if self.write_state {
            reap_stale_tunnel(&name);
        }
        let mut attempt = 0u32;
        let mut fast_recovery = false;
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
            let allow_fast_retry = match self.connect(attempt) {
                Ok(link) => {
                    fast_recovery = true;
                    let mut current = link;
                    let (ended, connected) = loop {
                        let connected = Instant::now();
                        let ended = match current {
                            Link::Ssh(tunnel) => self.hold(tunnel),
                            Link::Tailnet(relay) => self.hold_relay(relay),
                            Link::Iroh(relay) => self.hold_iroh_relay(relay),
                        };
                        if let HoldOutcome::Replaced(new_tunnel) = ended {
                            attempt = 0;
                            current = Link::Ssh(new_tunnel);
                            continue;
                        }
                        break (ended, connected);
                    };
                    let healthy = connected.elapsed() >= HEALTHY_AFTER;
                    if healthy {
                        attempt = 0;
                    }
                    if self.stopped() {
                        break;
                    }
                    match ended {
                        HoldOutcome::Replaced(_) => unreachable!(),
                        HoldOutcome::Ended {
                            reason,
                            probe_failed,
                        } => {
                            self.set(|s| {
                                s.phase = Phase::Reconnecting;
                                s.message = Some(reason);
                                s.tunnel_pid = None;
                                s.via = None;
                            });
                            // A settings edit, a healthy tunnel dropping (e.g. after sleep), or a
                            // requested wake/restart probe finding a dead tunnel reconnects
                            // immediately without waiting out accumulated backoff.
                            if self.reconfigured.swap(false, Ordering::SeqCst)
                                || healthy
                                || probe_failed
                            {
                                attempt = 0;
                                continue;
                            }
                            // On a first unexpected drop of an established tunnel (`attempt == 0`),
                            // retry once immediately and bump `attempt` so repeated rapid drops
                            // still back off exponentially up to `MAX_BACKOFF`.
                            if attempt == 0 {
                                attempt = 1;
                                continue;
                            }
                        }
                        // The host refused, or its daemon went down: as on the first connection.
                        HoldOutcome::Failed {
                            failure,
                            probe_failed,
                        } => {
                            let is_transient = matches!(
                                failure,
                                Failure::Transient(_) | Failure::Restarted(_)
                            );
                            self.set(|s| {
                                s.tunnel_pid = None;
                                s.via = None;
                            });
                            let restarted = self.report(failure);
                            if restarted || probe_failed {
                                attempt = 0;
                            }
                            if restarted {
                                continue;
                            }
                            let delay = if is_transient && fast_recovery {
                                recovery_backoff(attempt)
                            } else {
                                backoff(attempt)
                            };
                            attempt = attempt.saturating_add(1);
                            let retry_at = now_secs() + delay.as_secs();
                            self.set(|s| s.retry_at = Some(retry_at));
                            if let Some(kick) = self.wait(Some(delay)) {
                                attempt = 0;
                                if kick == KickMode::Reset {
                                    fast_recovery = true;
                                }
                            }
                            continue;
                        }
                    }
                    true
                }
                Err(Failure::Cancelled) => {
                    attempt = 0;
                    fast_recovery = true;
                    continue;
                }
                Err(f) => {
                    let transient = matches!(f, Failure::Transient(_) | Failure::Restarted(_));
                    if self.report(f) {
                        attempt = 0;
                    }
                    fast_recovery && transient
                }
            };
            let delay = if allow_fast_retry {
                recovery_backoff(attempt)
            } else {
                backoff(attempt)
            };
            let reach_ep = if allow_fast_retry && attempt < 6 {
                let cur_settings = self.settings.load(Ordering::SeqCst);
                self.cached_direct_endpoint
                    .lock()
                    .as_ref()
                    .filter(|(s, _)| *s == cur_settings)
                    .map(|(_, ep)| ep.clone())
            } else {
                None
            };
            let wait_delay = if reach_ep.is_some() {
                delay.max(Duration::from_millis(800))
            } else {
                delay
            };
            attempt = attempt.saturating_add(1);
            let retry_at = now_secs() + wait_delay.as_secs();
            self.set(|s| s.retry_at = Some(retry_at));
            let wait_started = Instant::now();
            let watcher = reach_ep.and_then(|ep| {
                ReachabilityWatcher::start_with_notify(
                    ep,
                    self.banner_probe_timeout(),
                    Arc::downgrade(&self),
                )
            });
            let mut kick = self.wait_or_flag(
                Some(wait_delay),
                watcher.as_ref().map(|w| w.done.as_ref()),
            );
            let recovered = watcher
                .as_ref()
                .is_some_and(|w| w.recovered.load(Ordering::Acquire));
            let already_up = watcher
                .as_ref()
                .is_some_and(|w| w.already_up.load(Ordering::Acquire));
            drop(watcher);
            if kick.is_none() && !recovered && already_up && !self.stopped() {
                // Port 22 was already reachable: honor normal `delay` without extending it.
                if let Some(rem) = delay
                    .checked_sub(wait_started.elapsed())
                    .filter(|d| !d.is_zero())
                {
                    kick = self.wait(Some(rem));
                }
            }
            if let Some(kick) = kick {
                attempt = 0;
                if kick == KickMode::Reset {
                    fast_recovery = true;
                }
            } else if recovered {
                attempt = 0;
            }
        }
        let _ = std::fs::remove_file(self.local_socket());
        self.set(|s| {
            s.phase = Phase::Stopped;
            s.retry_at = None;
        });
    }

    /// Sleeps until `timeout`, a kick or stop. Returns the kick mode if woken by a kick.
    fn wait(&self, timeout: Option<Duration>) -> Option<KickMode> {
        self.wait_or_flag(timeout, None)
    }

    fn wait_or_flag(
        &self,
        timeout: Option<Duration>,
        wake_flag: Option<&AtomicBool>,
    ) -> Option<KickMode> {
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        let mut w = self.wake.lock();
        while w.pending.is_none()
            && !self.stopped()
            && !wake_flag.is_some_and(|f| f.load(Ordering::Acquire))
        {
            match deadline {
                Some(d) => {
                    if self.cond.wait_until(&mut w, d).timed_out() {
                        break;
                    }
                }
                None => self.cond.wait(&mut w),
            }
        }
        w.pending.take()
    }

    fn begin_connect(&self) -> ConnectCancelGuard<'_> {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut w = self.wake.lock();
        w.pending = None;
        if self.stopped() {
            cancel.store(true, Ordering::Release);
        } else {
            w.in_flight_cancel = Some(cancel.clone());
        }
        ConnectCancelGuard {
            inner: self,
            cancel,
        }
    }

    /// Registers a cancellation token for an active post-connect health probe without clearing
    /// any already-queued kick in `WakeState::pending`.
    fn begin_probe_cancel(&self) -> ConnectCancelGuard<'_> {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut w = self.wake.lock();
        if self.stopped() || self.reconfigured.load(Ordering::SeqCst) {
            cancel.store(true, Ordering::Release);
        } else {
            w.in_flight_cancel = Some(cancel.clone());
        }
        ConnectCancelGuard {
            inner: self,
            cancel,
        }
    }

    /// The destination now: its ssh target, socket, tailnet address and settings number, all
    /// read under the one lock `update` changes them under.
    fn destination(&self) -> Destination {
        let remote = self.remote.lock();
        let wg_cfg = self.wireguard.lock().clone();
        Destination {
            settings: self.settings.load(Ordering::SeqCst),
            ssh: self.ssh.lock().clone(),
            socket: remote.socket.clone(),
            tailnet: remote.tailnet.clone(),
            iroh: remote.iroh.clone(),
            wireguard_name: remote.wireguard.clone(),
            wireguard_config: wg_cfg,
        }
    }

    /// The settings number of the destination the current connection was made with.
    fn connected_settings(&self) -> u64 {
        self.connecting.lock().as_ref().map_or(0, |d| d.settings)
    }

    fn connect(self: &Arc<Self>, attempt: u32) -> Result<Link, Failure> {
        // This attempt uses one destination throughout, and its status says which.
        self.reconfigured.store(false, Ordering::SeqCst);
        let guard = self.begin_connect();
        let dest = self.destination();
        *self.connecting.lock() = Some(dest.clone());
        let remote_name = self.remote.lock().name.clone();
        if dest.tailnet.is_some() && dest.wireguard_name.is_some() {
            return Err(Failure::Attention(format!(
                "remote {:?} cannot combine tailnet and wireguard transports",
                remote_name
            )));
        }
        if dest.tailnet.is_some() && dest.iroh.is_some() {
            return Err(Failure::Attention(format!(
                "remote {:?} cannot combine tailnet and iroh transports",
                remote_name
            )));
        }
        if dest.iroh.is_some() && dest.wireguard_name.is_some() {
            return Err(Failure::Attention(format!(
                "remote {:?} cannot combine iroh and wireguard transports",
                remote_name
            )));
        }
        if self.remote.lock().mode == thurm_config::RemoteMode::Direct && dest.iroh.is_some() {
            return Err(Failure::Attention(format!(
                "remote {:?} cannot combine mode = \"direct\" with iroh transport",
                remote_name
            )));
        }
        if let Some(t) = &dest.tailnet {
            self.connect_tailnet(t).map(Link::Tailnet)
        } else if let Some(iroh) = &dest.iroh {
            self.connect_iroh(iroh, &guard.cancel).map(Link::Iroh)
        } else {
            self.connect_ssh(&dest, &guard.cancel, attempt)
                .map(Link::Ssh)
        }
    }

    /// Probes the daemon over a dedicated Iroh QUIC stream (`Hello` + `DaemonId` + `Ping`),
    /// closes the probe stream, and starts an [`crate::iroh::IrohRelay`] on the local socket so
    /// each accepted local client gets a fresh QUIC stream.
    fn connect_iroh(
        &self,
        iroh: &thurm_config::IrohRemoteTarget,
        cancel: &AtomicBool,
    ) -> Result<crate::iroh::IrohRelay, Failure> {
        if self.stopped() || cancel.load(Ordering::Acquire) {
            return Err(Failure::Cancelled);
        }
        let name = self.remote.lock().name.clone();
        let (client, target) = match &self.iroh_override {
            Some((client, target)) => (client.clone(), target.clone()),
            None => {
                let target =
                    crate::iroh::target_from_config(iroh).map_err(Failure::Attention)?;
                let client =
                    crate::iroh::shared_iroh_client().map_err(Failure::Attention)?;
                (client, target)
            }
        };
        self.prepare_remote_dir()
            .map_err(|e| Failure::Attention(e.to_string()))?;
        let checked = match crate::iroh::probe_connect_cancellable(
            &client,
            &target,
            crate::iroh::CONNECT_TIMEOUT,
            Some(cancel),
        ) {
            Ok(c) => c,
            Err(crate::iroh::ProbeError::Cancelled) => return Err(Failure::Cancelled),
            Err(crate::iroh::ProbeError::CapacityExhausted) => {
                return Err(Failure::Transient(format!(
                    "connecting to {name} over Iroh failed: peer stream capacity full"
                )));
            }
            Err(crate::iroh::ProbeError::Failed(e)) => {
                client.disconnect_peer(&target.endpoint_id());
                return Err(Failure::Transient(format!(
                    "connecting to {name} over Iroh failed: {e}"
                )));
            }
        };
        if self.stopped() || cancel.load(Ordering::Acquire) {
            return Err(Failure::Cancelled);
        }
        if !checked.is_compatible() {
            return Err(Failure::Upgrade(
                crate::iroh::incompatible_protocol_message(&name, checked.protocol),
            ));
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
        let relay =
            crate::iroh::IrohRelay::start_at(listener, Some(local), client, target, &name)
                .map_err(|e| Failure::Attention(format!("starting the iroh relay: {e}")))?;
        let upgrade_available = !crate::install::same_build(thurm_proto::BUILD, &checked.build);
        self.set(|s| {
            s.tunnel_pid = None;
            s.phase = Phase::Connected;
            s.settings = self.connected_settings();
            s.message = None;
            s.retry_at = None;
            s.remote_build = Some(checked.build);
            s.remote_protocol = Some(checked.protocol);
            s.upgrade_available = upgrade_available;
            s.via = None;
            s.daemon_id = checked.daemon_id;
        });
        Ok(relay)
    }

    /// Opens one connection over the tailnet to check the daemon there, then relays the local
    /// socket to it.
    fn connect_tailnet(&self, tailnet: &str) -> Result<Relay, Failure> {
        let name = self.remote.lock().name.clone();
        let target = thurm_config::parse_remote_tailnet(tailnet).map_err(Failure::Attention)?;
        self.prepare_remote_dir()
            .map_err(|e| Failure::Attention(e.to_string()))?;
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
        let pinged = hello_stream_reusable(stream, Duration::from_secs(10), true);
        let (preopened, version, build, capabilities, daemon_id) = match pinged {
            Ok((stream, h)) => (
                stream.map(|s| (s, session)),
                h.version,
                h.build,
                h.capabilities,
                h.daemon_id,
            ),
            Err(PingError::Protocol(v)) => {
                drop(session);
                (None, v, String::new(), Vec::new(), None)
            }
            Err(PingError::Unreachable(e)) => {
                drop(session);
                return Err(Failure::Transient(format!(
                    "the daemon on {name} does not answer over the tailnet: {e}"
                )));
            }
        };
        if !thurm_proto::hello_compatible(version, &capabilities) || build.is_empty() {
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
        let relay = Relay::start_with_preopened(listener, target, dial_socket, &name, preopened)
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
            Failure::Cancelled => return true,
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
        if dest.wireguard_name.is_some() {
            return Err("tailnet fallback must not bypass wireguard".into());
        }
        let name = self.remote.lock().name.clone();
        let (ssh, configured) = (dest.ssh, dest.socket);
        let ssh = ssh.ok_or_else(|| crate::no_ssh_target(&name))?;
        let (host, start_rc) =
            probe_and_start(&ssh, configured.as_deref()).map_err(|e| e.to_string())?;
        if configured.is_none() && host.info.is_none() {
            return Err("the thurm there is too old to say where its daemon listens".into());
        }
        match start_rc {
            Some(0) => Ok(()),
            Some(3) => Err("thurmd is not installed".into()),
            Some(code) => Err(format!("starting thurmd exited with {code}")),
            None => Err("thurm is not installed on the host".into()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_ssh_tunnel(
        self: &Arc<Self>,
        ssh: &Ssh,
        local: &Path,
        remote_socket: &str,
        connect_timeout_secs: Option<u64>,
        wg_bridge: Option<crate::wireguard::WgTcpBridge>,
        wg_tunnel: Option<Arc<thurm_wg::WgTunnel>>,
        wg_pool_key: Option<String>,
    ) -> Result<Tunnel, Failure> {
        let _ = std::fs::remove_file(local);
        let mut cmd = ssh
            .try_tunnel_command_with_timeout(local, remote_socket, connect_timeout_secs)
            .map_err(Failure::Attention)?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| Failure::Attention(format!("cannot run ssh: {e}")))?;
        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_eof = Arc::new(AtomicBool::new(false));
        let (eof_r, eof_w) = cloexec_nonblocking_pipe()
            .map(|(r, w)| (Some(r), Some(w)))
            .unwrap_or((None, None));
        if let Some(mut pipe) = child.stderr.take() {
            let sink = stderr.clone();
            let eof_flag = stderr_eof.clone();
            let inner_weak = Arc::downgrade(self);
            if std::thread::Builder::new()
                .name("thurm-ssh-stderr".into())
                .spawn(move || {
                    let eof_w = eof_w;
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
                    drop(eof_w);
                    if let Some(inner) = inner_weak.upgrade() {
                        let _w = inner.wake.lock();
                        eof_flag.store(true, Ordering::Release);
                        inner.cond.notify_all();
                    } else {
                        eof_flag.store(true, Ordering::Release);
                    }
                })
                .is_err()
            {
                // Thread spawn failed; wake waiter anyway.
                stderr_eof.store(true, Ordering::Release);
            }
        } else {
            drop(eof_w);
            stderr_eof.store(true, Ordering::Release);
        }
        Ok(Tunnel {
            child,
            reaped: false,
            stderr,
            eof_r,
            stderr_eof,
            front_relay: None,
            _wg_bridge: wg_bridge,
            wg_tunnel,
            wg_pool_key,
        })
    }

    fn finish_ssh_tunnel(
        &self,
        tunnel: Tunnel,
        ssh: &Ssh,
        version: u32,
        build: String,
        capabilities: Vec<String>,
        daemon_id: Option<String>,
    ) -> Result<Tunnel, Failure> {
        // Stop accepting new TCP connections on the bridge listener now that `ssh -N -L` is
        // connected and verified; its active forward connection remains alive until drop.
        if let Some(ref bridge) = tunnel._wg_bridge {
            bridge.stop_accepting();
        }
        if !thurm_proto::hello_compatible(version, &capabilities) {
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

    fn identify_opt_cancellable_in_slot(
        &self,
        socket: &Path,
        timeout: Duration,
        need_daemon_id: bool,
        cancel: &AtomicBool,
        custom_slot: Option<&Mutex<Option<UnixStream>>>,
    ) -> Result<(Option<UnixStream>, Hello), PingError> {
        if self.stopped() || cancel.load(Ordering::Acquire) {
            return Err(PingError::Unreachable("cancelled".into()));
        }
        let stream =
            UnixStream::connect(socket).map_err(|e| PingError::Unreachable(e.to_string()))?;
        if let Some(slot) = custom_slot {
            struct CustomSlotGuard<'a>(&'a Mutex<Option<UnixStream>>);
            impl Drop for CustomSlotGuard<'_> {
                fn drop(&mut self) {
                    *self.0.lock() = None;
                }
            }
            {
                let mut s = slot.lock();
                if self.stopped() || cancel.load(Ordering::Acquire) {
                    return Err(PingError::Unreachable("cancelled".into()));
                }
                *s = stream.try_clone().ok();
            }
            let _guard = CustomSlotGuard(slot);
            return hello_stream_cancellable_reusable(stream, timeout, need_daemon_id, cancel);
        }
        let _guard = {
            let mut w = self.wake.lock();
            if self.stopped() || cancel.load(Ordering::Acquire) {
                return Err(PingError::Unreachable("cancelled".into()));
            }
            w.in_flight_stream = stream.try_clone().ok();
            StreamCancelGuard { inner: self }
        };
        hello_stream_cancellable_reusable(stream, timeout, need_daemon_id, cancel)
    }

    fn identify_opt_cancellable(
        &self,
        socket: &Path,
        timeout: Duration,
        need_daemon_id: bool,
        cancel: &AtomicBool,
    ) -> Result<Hello, PingError> {
        self.identify_opt_cancellable_in_slot(socket, timeout, need_daemon_id, cancel, None)
            .map(|(_, h)| h)
    }

    /// Loads and forward-checks `ssh -G` for `ssh`, reusing a recently verified snapshot (within
    /// [`EFFECTIVE_CONFIG_CACHE_TTL`] and matching config file mtimes) during a rapid reconnect
    /// burst while always refreshing after sleep or config edits.
    fn verified_effective_config(
        &self,
        ssh: &Ssh,
        settings: u64,
        cancel: &AtomicBool,
    ) -> Result<String, Failure> {
        let stamp = ssh_config_stamp(&ssh.config);
        {
            let guard = self.cached_effective_config.lock();
            if let Some(ref c) = *guard
                && c.settings == settings
                && c.target == ssh.target
                && c.program == ssh.program
                && c.config == ssh.config
                && c.extra == ssh.extra
                && c.ssh_agent == ssh.ssh_agent
                && c.stamp == stamp
                && c.checked_at.elapsed() < EFFECTIVE_CONFIG_CACHE_TTL
            {
                return Ok(c.effective.clone());
            }
        }
        let map_ssh_err = |e: SshError| -> Failure {
            if cancel.load(Ordering::Acquire) && !self.stopped() {
                Failure::Cancelled
            } else {
                e.into()
            }
        };
        let effective = ssh
            .effective_config_cancellable(cancel)
            .map_err(map_ssh_err)?;
        crate::ssh::check_forwards(&effective).map_err(Failure::Attention)?;
        *self.cached_effective_config.lock() = Some(CachedEffectiveConfig {
            settings,
            target: ssh.target.clone(),
            program: ssh.program.clone(),
            config: ssh.config.clone(),
            extra: ssh.extra.clone(),
            ssh_agent: ssh.ssh_agent.clone(),
            stamp,
            effective: effective.clone(),
            checked_at: Instant::now(),
        });
        Ok(effective)
    }

    fn connect_ssh(
        self: &Arc<Self>,
        dest: &Destination,
        cancel: &AtomicBool,
        attempt: u32,
    ) -> Result<Tunnel, Failure> {
        let Some(mut ssh) = dest.ssh.clone() else {
            return Err(Failure::Attention(crate::no_ssh_target(
                &self.remote.lock().name,
            )));
        };
        let configured_socket = dest.socket.clone();
        self.prepare_remote_dir()
            .map_err(|e| Failure::Attention(e.to_string()))?;

        let map_ssh_err = |e: SshError| -> Failure {
            if cancel.load(Ordering::Acquire) && !self.stopped() {
                Failure::Cancelled
            } else {
                e.into()
            }
        };

        let effective = self.verified_effective_config(&ssh, dest.settings, cancel)?;
        let direct_endpoint = if dest.wireguard_name.is_none() {
            parse_direct_ssh_endpoint(&effective)
        } else {
            None
        };
        *self.cached_direct_endpoint.lock() = direct_endpoint
            .as_ref()
            .map(|ep| (dest.settings, ep.clone()));

        let (wg_tunnel, mut wg_bridge, wg_pool_key) = if let Some(wg_name) = &dest.wireguard_name {
            let wg_cfg = dest.wireguard_config.as_ref().ok_or_else(|| {
                Failure::Attention(format!(
                    "remote {:?} references unknown wireguard profile {:?}",
                    self.remote.lock().name,
                    wg_name
                ))
            })?;
            let resolved = crate::wireguard::resolve_wg_config(wg_name, wg_cfg)
                .map_err(Failure::Attention)?;
            let pool_key = format!("profile:{wg_name}");
            let tunnel = match crate::wireguard::WgPool::shared()
                .get_or_connect_cancellable(&pool_key, resolved, cancel)
                .map_err(|e| match e {
                    thurm_wg::WgError::Config(_) | thurm_wg::WgError::AddressNotAllowed(_) => {
                        Failure::Attention(e.to_string())
                    }
                    other => Failure::Transient(other.to_string()),
                })? {
                crate::wireguard::WgAcquire::Connected(tunnel) => tunnel,
                crate::wireguard::WgAcquire::Cancelled => {
                    return Err(if self.stopped() {
                        Failure::Transient("stopped".into())
                    } else {
                        Failure::Cancelled
                    });
                }
            };
            let (bridged, bridge) = crate::wireguard::ssh_over_wireguard_from_effective(
                &ssh,
                &effective,
                Arc::clone(&tunnel),
                crate::wireguard::WgBridgeOptions {
                    max_conns: None,
                    accept_timeout: Some(Duration::from_secs(60)),
                },
            )?;
            ssh = bridged;
            (Some(tunnel), Some(bridge), Some(pool_key))
        } else {
            (None, None, None)
        };

        let invalidate_stale_wg = |err: &Failure| {
            if matches!(err, Failure::Transient(_) | Failure::Cancelled)
                && let (Some(key), Some(tunnel)) = (wg_pool_key.as_deref(), wg_tunnel.as_ref())
            {
                crate::wireguard::WgPool::shared().invalidate_if_same(key, tunnel);
            }
        };

        let local = self.local_socket();

        // Fast path: if we already connected to this exact destination before, try forwarding
        // directly to the cached remote socket in a single SSH handshake. Always refresh DaemonId
        // on Hello so a replacement host behind the same SSH alias is never misattributed.
        let cached_socket = self
            .cached_remote_socket
            .lock()
            .as_ref()
            .filter(|(s, _)| *s == dest.settings)
            .map(|(_, sock)| sock.clone());
        if let Some(remote_socket) = cached_socket {
            // Escalate TCP+banner ConnectTimeout across retries (2s -> 4s -> 8s -> 15s) so a
            // stale post-wake route or blackholed IPv6 address fails fast and re-dials on the
            // refreshed network stack without starving slow legitimate ProxyJump/high-RTT links.
            let mut redials = 0u32;
            loop {
                let connect_timeout = match attempt.saturating_add(redials) {
                    0 => Some(2),
                    1 => Some(4),
                    2 => Some(8),
                    _ => None,
                };
                let mut tunnel = self.spawn_ssh_tunnel(
                    &ssh,
                    &local,
                    &remote_socket,
                    connect_timeout,
                    wg_bridge.take(),
                    wg_tunnel.clone(),
                    wg_pool_key.clone(),
                )?;
                let watch_ep = if redials == 0 {
                    direct_endpoint.as_ref()
                } else {
                    None
                };
                match self.await_tunnel_in_slot(
                    &mut tunnel,
                    &local,
                    true,
                    cancel,
                    true,
                    None,
                    watch_ep,
                ) {
                    Ok(AwaitOutcome::Ready(version, build, capabilities, daemon_id, pre_stream)) => {
                        if let Some(pre) = pre_stream {
                            tunnel.front_relay = SshFrontRelay::install(&local, &local, pre);
                        }
                        return self.finish_ssh_tunnel(
                            tunnel,
                            &ssh,
                            version,
                            build,
                            capabilities,
                            daemon_id,
                        );
                    }
                    Ok(AwaitOutcome::Redial) => {
                        wg_bridge = tunnel._wg_bridge.take();
                        drop(tunnel);
                        redials += 1;
                        continue;
                    }
                    Ok(AwaitOutcome::DaemonDown) => {
                        wg_bridge = tunnel._wg_bridge.take();
                        drop(tunnel);
                        *self.cached_remote_socket.lock() = None;
                        break;
                    }
                    Err(e) => {
                        invalidate_stale_wg(&e);
                        return Err(e);
                    }
                }
            }
        }

        let (host, start_rc): (HostInfo, Option<i32>) =
            match probe_and_start_cancellable(&ssh, configured_socket.as_deref(), cancel) {
                Ok(res) => res,
                Err(e) => {
                    let f = map_ssh_err(e);
                    invalidate_stale_wg(&f);
                    return Err(f);
                }
            };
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
        match start_rc {
            Some(0) => {}
            Some(3) => return Err(Failure::Transient("thurmd is not installed".into())),
            Some(code) => {
                return Err(Failure::Transient(format!(
                    "starting thurmd exited with {code}"
                )));
            }
            None => return Err(Failure::Transient("failed to start thurmd".into())),
        }

        let mut tunnel = self.spawn_ssh_tunnel(
            &ssh,
            &local,
            &remote_socket,
            None,
            wg_bridge.take(),
            wg_tunnel.clone(),
            wg_pool_key.clone(),
        )?;
        let need_daemon_id = host
            .info
            .as_ref()
            .and_then(|i| i.daemon_id.as_ref())
            .is_none();
        let (version, build, capabilities, daemon_id, pre_stream) =
            match self.await_tunnel(&mut tunnel, &local, need_daemon_id, cancel, false) {
                Ok(AwaitOutcome::Ready(v, b, caps, did, pre)) => (v, b, caps, did, pre),
                Ok(AwaitOutcome::DaemonDown | AwaitOutcome::Redial) => {
                    return Err(Failure::Transient("the daemon does not answer".into()));
                }
                Err(e) => {
                    invalidate_stale_wg(&e);
                    return Err(e);
                }
            };
        let daemon_id = daemon_id.or(host.info.as_ref().and_then(|i| i.daemon_id.clone()));
        if let Some(pre) = pre_stream {
            tunnel.front_relay = SshFrontRelay::install(&local, &local, pre);
        }
        let tunnel = self.finish_ssh_tunnel(tunnel, &ssh, version, build, capabilities, daemon_id)?;
        *self.cached_remote_socket.lock() = Some((dest.settings, remote_socket));
        Ok(tunnel)
    }

    /// Waits for the forward to answer. Returns the daemon's protocol, build, capabilities and
    /// optional identifier, or [`AwaitOutcome::DaemonDown`] on a fast-path reconnect when the
    /// remote socket refuses connections.
    fn speculative_replace_grace(&self) -> Duration {
        let hello_ms = self.last_hello_ms.load(Ordering::Relaxed);
        if hello_ms == 0 {
            SPECULATIVE_REPLACE_GRACE
        } else {
            Duration::from_millis(hello_ms.saturating_add(15).clamp(50, 180))
        }
    }

    fn banner_probe_timeout(&self) -> Duration {
        let hello_ms = self.last_hello_ms.load(Ordering::Relaxed);
        if hello_ms == 0 {
            BANNER_PROBE_TIMEOUT
        } else {
            Duration::from_millis(hello_ms.saturating_mul(2).saturating_add(60).clamp(180, 500))
        }
    }

    fn await_tunnel(
        &self,
        t: &mut Tunnel,
        local: &Path,
        need_daemon_id: bool,
        cancel: &AtomicBool,
        fast_path: bool,
    ) -> Result<AwaitOutcome, Failure> {
        self.await_tunnel_in_slot(t, local, need_daemon_id, cancel, fast_path, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn await_tunnel_in_slot(
        &self,
        t: &mut Tunnel,
        local: &Path,
        need_daemon_id: bool,
        cancel: &AtomicBool,
        fast_path: bool,
        custom_slot: Option<&Mutex<Option<UnixStream>>>,
        direct_endpoint: Option<&DirectSshEndpoint>,
    ) -> Result<AwaitOutcome, Failure> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(20);
        #[cfg(target_vendor = "apple")]
        let waiter = TunnelWaiter::new(local, t.eof_r.as_ref());
        let mut eof_signaled = false;
        let mut first_socket_seen: Option<Instant> = None;
        let mut reach_watcher: Option<ReachabilityWatcher> = None;
        #[cfg(not(target_vendor = "apple"))]
        let mut poll_delay = Duration::from_millis(2);
        loop {
            if self.stopped() {
                return Err(Failure::Transient("stopped".into()));
            }
            if cancel.load(Ordering::Acquire) {
                return Err(Failure::Cancelled);
            }
            if let Some(code) = t.exited() {
                let _ = wait_stderr_eof(t.eof_r.as_ref(), Duration::from_millis(200));
                let err = t.stderr();
                return Err(match code {
                    Some(255) | None => crate::ssh::classify(&err).into(),
                    Some(code) => Failure::Transient(format!("ssh exited ({code}): {err}")),
                });
            }
            let exists = local.exists();
            if exists {
                // Socket is bound: SSH completed TCP/KEX/auth, so stop any reachability watcher.
                reach_watcher = None;
            } else {
                if reach_watcher
                    .as_ref()
                    .is_some_and(|w| w.recovered.load(Ordering::Acquire))
                {
                    return Ok(AwaitOutcome::Redial);
                }
                if fast_path
                    && reach_watcher.is_none()
                    && let Some(ep) = direct_endpoint
                    && started.elapsed() >= STALLED_DIAL_PROBE_AFTER
                {
                    reach_watcher =
                        ReachabilityWatcher::start(ep.clone(), self.banner_probe_timeout());
                }
            }
            if exists {
                let seen = *first_socket_seen.get_or_insert_with(Instant::now);
                let probe_timeout = if fast_path {
                    Duration::from_secs(2)
                } else {
                    Duration::from_secs(5)
                };
                let hello_started = Instant::now();
                match self.identify_opt_cancellable_in_slot(
                    local,
                    probe_timeout,
                    need_daemon_id,
                    cancel,
                    custom_slot,
                ) {
                    Ok((pre_stream, h)) => {
                        if self.stopped() {
                            return Err(Failure::Transient("stopped".into()));
                        }
                        if cancel.load(Ordering::Acquire) {
                            return Err(Failure::Cancelled);
                        }
                        let hello_ms = hello_started.elapsed().as_millis().clamp(1, 5000) as u64;
                        self.last_hello_ms.store(hello_ms, Ordering::Relaxed);
                        return Ok(AwaitOutcome::Ready(
                            h.version,
                            h.build,
                            h.capabilities,
                            h.daemon_id,
                            pre_stream,
                        ));
                    }
                    Err(PingError::Protocol(v)) => {
                        if self.stopped() {
                            return Err(Failure::Transient("stopped".into()));
                        }
                        if cancel.load(Ordering::Acquire) {
                            return Err(Failure::Cancelled);
                        }
                        return Ok(AwaitOutcome::Ready(v, String::new(), Vec::new(), None, None));
                    }
                    Err(PingError::Unreachable(_)) if cancel.load(Ordering::Acquire) => {
                        return Err(if self.stopped() {
                            Failure::Transient("stopped".into())
                        } else {
                            Failure::Cancelled
                        });
                    }
                    Err(PingError::Unreachable(_)) if fast_path => {
                        if let Some(code) = t.exited() {
                            let _ = wait_stderr_eof(t.eof_r.as_ref(), Duration::from_millis(200));
                            let err = t.stderr();
                            return Err(match code {
                                Some(255) | None => crate::ssh::classify(&err).into(),
                                Some(code) => {
                                    Failure::Transient(format!("ssh exited ({code}): {err}"))
                                }
                            });
                        }
                        let err_lower = t.stderr().to_ascii_lowercase();
                        if err_lower.contains("open failed")
                            || err_lower.contains("connect failed")
                            || err_lower.contains("no such file")
                            || err_lower.contains("connection refused")
                            || seen.elapsed() >= FAST_PATH_SOCKET_PROBE_BUDGET
                        {
                            return Ok(AwaitOutcome::DaemonDown);
                        }
                    }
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
            let Some(rem) = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                return Err(Failure::Transient("timed out setting up the tunnel".into()));
            };
            #[cfg(target_vendor = "apple")]
            {
                let cap = if exists {
                    Duration::from_millis(2)
                } else if reach_watcher.is_some() {
                    Duration::from_millis(10)
                } else {
                    Duration::from_millis(50)
                };
                if let Some(ref w) = waiter {
                    w.wait(rem.min(cap));
                } else {
                    let wait_for = rem.min(Duration::from_millis(5));
                    if eof_signaled {
                        std::thread::sleep(wait_for);
                    } else {
                        eof_signaled = wait_stderr_eof(t.eof_r.as_ref(), wait_for);
                    }
                }
            }
            #[cfg(not(target_vendor = "apple"))]
            {
                let wait_for = rem.min(poll_delay);
                if eof_signaled {
                    std::thread::sleep(wait_for);
                } else {
                    eof_signaled = wait_stderr_eof(t.eof_r.as_ref(), wait_for);
                }
                poll_delay = match poll_delay.as_millis() {
                    2 => Duration::from_millis(5),
                    _ => Duration::from_millis(10),
                };
            }
        }
    }

    /// Watches a connected Iroh relay until a wake/probe or a failed dial finds the peer gone,
    /// or the supervisor stops.
    fn hold_iroh_relay(&self, relay: crate::iroh::IrohRelay) -> HoldOutcome {
        loop {
            let restart = self
                .wait(Some(Duration::from_millis(500)))
                .is_some_and(KickMode::should_probe);
            if self.stopped() {
                return HoldOutcome::Ended {
                    reason: "stopped".into(),
                    probe_failed: false,
                };
            }
            if !self.remote.lock().enabled {
                return HoldOutcome::Ended {
                    reason: "disabled".into(),
                    probe_failed: false,
                };
            }
            if self.reconfigured.load(Ordering::SeqCst) {
                return HoldOutcome::Ended {
                    reason: "the host's settings changed".into(),
                    probe_failed: false,
                };
            }
            if !relay.local_socket_intact() {
                // Local Unix socket was unlinked or replaced: promptly rebind the local relay
                // without disconnecting the healthy pooled QUIC connection.
                return HoldOutcome::Ended {
                    reason: "local iroh relay socket disappeared".into(),
                    probe_failed: true,
                };
            }
            let failed = relay.take_failure();
            if !restart && failed.is_none() {
                continue;
            }
            if restart {
                crate::iroh::notify_iroh_network_change();
                relay.notify_network_change();
            }
            // Probe directly via IrohClient with a supervisor-owned cancellation token so health
            // checks never consume a local relay slot, tolerate saturated QUIC stream credit, and
            // cancel promptly on Supervisor drop/reset without evicting the pooled peer.
            let probe_guard = self.begin_probe_cancel();
            let probe_res = relay.probe(PROBE_TIMEOUT, &probe_guard.cancel);
            drop(probe_guard);
            match probe_res {
                Ok(checked) if checked.is_compatible() => {
                    if !relay.local_socket_intact() {
                        return HoldOutcome::Ended {
                            reason: "local iroh relay socket disappeared".into(),
                            probe_failed: true,
                        };
                    }
                    self.note_build(checked.build);
                }
                Ok(_) => {
                    return HoldOutcome::Ended {
                        reason: "the daemon there now speaks another protocol".into(),
                        probe_failed: restart,
                    };
                }
                Err(crate::iroh::ProbeError::CapacityExhausted) => {
                    // Pooled QUIC connection is alive but stream capacity is temporarily full:
                    // treat as inconclusive without disconnecting healthy active streams.
                    if !relay.local_socket_intact() {
                        return HoldOutcome::Ended {
                            reason: "local iroh relay socket disappeared".into(),
                            probe_failed: true,
                        };
                    }
                }
                Err(crate::iroh::ProbeError::Cancelled) => {
                    // Never disconnect the pooled peer on cancellation; inspect why we cancelled.
                    if self.stopped() {
                        return HoldOutcome::Ended {
                            reason: "stopped".into(),
                            probe_failed: false,
                        };
                    }
                    if !self.remote.lock().enabled {
                        return HoldOutcome::Ended {
                            reason: "disabled".into(),
                            probe_failed: false,
                        };
                    }
                    if self.reconfigured.load(Ordering::SeqCst) {
                        return HoldOutcome::Ended {
                            reason: "the host's settings changed".into(),
                            probe_failed: false,
                        };
                    }
                }
                Err(crate::iroh::ProbeError::Failed(e)) => {
                    relay.disconnect_peer();
                    let latest = relay.take_failure().or(failed);
                    let reason = match latest {
                        Some(crate::iroh::IrohRelayFailure::Open(m)) => {
                            format!("iroh connection failed: {m}")
                        }
                        Some(crate::iroh::IrohRelayFailure::Local(m)) => m,
                        None => format!("the connection stopped answering ({e})"),
                    };
                    return HoldOutcome::Ended {
                        reason,
                        probe_failed: restart,
                    };
                }
            }
        }
    }

    /// Watches a connected tailnet relay until a restart or a failed connection finds the
    /// host gone, or stop. Returns why it ended, or a failure classified like a first
    /// connection's (the host refused this Mac, its daemon went down).
    fn hold_relay(&self, relay: Relay) -> HoldOutcome {
        let local = self.local_socket();
        loop {
            let restart = self
                .wait(Some(Duration::from_millis(500)))
                .is_some_and(KickMode::should_probe);
            if self.stopped() {
                return HoldOutcome::Ended {
                    reason: "stopped".into(),
                    probe_failed: false,
                };
            }
            if !self.remote.lock().enabled {
                return HoldOutcome::Ended {
                    reason: "disabled".into(),
                    probe_failed: false,
                };
            }
            if self.reconfigured.load(Ordering::SeqCst) {
                return HoldOutcome::Ended {
                    reason: "the host's settings changed".into(),
                    probe_failed: false,
                };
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
            // A probe must test a fresh tailnet connection rather than consuming an unused
            // preopened WS that was opened before a kick or failure.
            drop(relay.shared.preopened.lock().take());
            // One connection failing may be a blip: the host is gone once a fresh one fails.
            match ping(&local, PROBE_TIMEOUT) {
                Ok((_, build)) => self.note_build(build),
                Err(PingError::Protocol(_)) => {
                    return HoldOutcome::Ended {
                        reason: "the daemon there now speaks another protocol".into(),
                        probe_failed: restart,
                    };
                }
                Err(e) => {
                    // The fresh connection's own failure says best what happened.
                    let latest = relay.shared.failure.lock().take().or(failed);
                    return match latest {
                        Some(RelayFailure::Open(e)) => HoldOutcome::Failed {
                            failure: self.tailnet_failure(e),
                            probe_failed: restart,
                        },
                        Some(RelayFailure::Local(m)) => HoldOutcome::Ended {
                            reason: m,
                            probe_failed: restart,
                        },
                        None => HoldOutcome::Ended {
                            reason: format!("the connection stopped answering ({e:?})"),
                            probe_failed: restart,
                        },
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
    /// Returns why it ended and whether a requested probe triggered the drop.
    fn hold(self: &Arc<Self>, mut tunnel: Tunnel) -> HoldOutcome {
        let local = self.local_socket();
        let mut eof_wait_started: Option<Instant> = None;
        loop {
            if tunnel.wg_tunnel.as_ref().is_some_and(|t| !t.is_alive()) {
                return HoldOutcome::Ended {
                    reason: "WireGuard tunnel closed".into(),
                    probe_failed: false,
                };
            }
            if let Some(status) = tunnel.try_wait() {
                let err = tunnel.stderr();
                let reason = if err.is_empty() {
                    format!("ssh exited ({status})")
                } else {
                    last_line(&err)
                };
                return HoldOutcome::Ended {
                    reason,
                    probe_failed: false,
                };
            }
            let saw_eof = tunnel.stderr_eof.load(Ordering::Acquire);
            let kick = if saw_eof {
                let first = *eof_wait_started.get_or_insert_with(Instant::now);
                if first.elapsed() < Duration::from_millis(50) {
                    self.wait(Some(Duration::from_millis(2)))
                } else {
                    self.wait(Some(Duration::from_millis(500)))
                }
            } else {
                self.wait_or_flag(Some(Duration::from_millis(500)), Some(&tunnel.stderr_eof))
            };
            if self.stopped() {
                return HoldOutcome::Ended {
                    reason: "stopped".into(),
                    probe_failed: false,
                };
            }
            if !self.remote.lock().enabled {
                return HoldOutcome::Ended {
                    reason: "disabled".into(),
                    probe_failed: false,
                };
            }
            if self.reconfigured.load(Ordering::SeqCst) {
                return HoldOutcome::Ended {
                    reason: "the host's settings changed".into(),
                    probe_failed: false,
                };
            }
            let Some(kick) = kick.filter(|k| k.should_probe()) else {
                continue;
            };

            // A wake/restart probe must always test a fresh channel on `ssh -N -L` rather than
            // consuming an unused preopened stream from before sleep.
            if let Some(ref mut relay) = tunnel.front_relay {
                relay.restore_direct();
            }

            let speculative_target = if kick == KickMode::Reset && tunnel.wg_tunnel.is_none() {
                let dest = self.destination();
                let cached = self
                    .cached_remote_socket
                    .lock()
                    .as_ref()
                    .filter(|(s, _)| *s == dest.settings)
                    .map(|(_, sock)| sock.clone());
                match (dest.ssh, dest.tailnet, dest.wireguard_name, cached) {
                    (Some(ssh), None, None, Some(remote_socket)) => Some((ssh, remote_socket)),
                    _ => None,
                }
            } else {
                None
            };

            if let Some((ssh, remote_socket)) = speculative_target {
                match self.probe_or_speculative_replace(&mut tunnel, &local, ssh, remote_socket) {
                    SpecProbeResult::Alive => continue,
                    SpecProbeResult::Replaced(new_tunnel) => {
                        return HoldOutcome::Replaced(new_tunnel);
                    }
                    SpecProbeResult::Dead(reason) => {
                        return HoldOutcome::Ended {
                            reason,
                            probe_failed: true,
                        };
                    }
                }
            }

            let probe_guard = self.begin_connect();
            match self.identify_opt_cancellable(
                &local,
                SSH_PROBE_TIMEOUT,
                false,
                &probe_guard.cancel,
            ) {
                Ok(h) => self.note_build(h.build),
                Err(PingError::Protocol(_)) => {
                    return HoldOutcome::Ended {
                        reason: "the daemon there now speaks another protocol".into(),
                        probe_failed: true,
                    };
                }
                Err(_) => {
                    if let (Some(key), Some(wg)) =
                        (tunnel.wg_pool_key.as_deref(), tunnel.wg_tunnel.as_ref())
                    {
                        crate::wireguard::WgPool::shared().invalidate_if_same(key, wg);
                    }
                    return HoldOutcome::Ended {
                        reason: "the connection stopped answering".into(),
                        probe_failed: true,
                    };
                }
            }
        }
    }

    /// Probes the current SSH tunnel on a wake `Reset` and, if it does not answer within
    /// [`SPECULATIVE_REPLACE_GRACE`], races a speculative replacement `ssh -N -L` on a staging
    /// socket. Healthy tunnels (even on high-RTT links) win the probe without disruption; dead
    /// half-open tunnels swap onto the verified replacement as soon as it connects.
    fn probe_or_speculative_replace(
        self: &Arc<Self>,
        tunnel: &mut Tunnel,
        local: &Path,
        ssh: Ssh,
        remote_socket: String,
    ) -> SpecProbeResult {
        struct RaceState {
            old_result: Option<Result<Hello, PingError>>,
            spec_result: Option<SpecReady>,
            spec_done: bool,
        }

        let probe_guard = self.begin_connect();
        let master_cancel = probe_guard.cancel.clone();
        let old_cancel = Arc::new(AtomicBool::new(false));
        let spec_cancel = Arc::new(AtomicBool::new(false));
        let spec_stream: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
        let staging = staging_socket_path(local);
        if staging == local {
            return match self.identify_opt_cancellable(
                local,
                SSH_PROBE_TIMEOUT,
                false,
                &master_cancel,
            ) {
                Ok(h) => {
                    self.note_build(h.build);
                    SpecProbeResult::Alive
                }
                Err(PingError::Protocol(_)) => {
                    SpecProbeResult::Dead("the daemon there now speaks another protocol".into())
                }
                Err(_) => SpecProbeResult::Dead("the connection stopped answering".into()),
            };
        }
        let race = Arc::new((
            Mutex::new(RaceState {
                old_result: None,
                spec_result: None,
                spec_done: false,
            }),
            Condvar::new(),
        ));

        let shutdown_old_stream = || {
            if let Some(ref s) = self.wake.lock().in_flight_stream {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        };
        let shutdown_spec_stream = || {
            if let Some(ref s) = *spec_stream.lock() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        };

        // 1. Spawn the existing-tunnel probe on a helper thread.
        let mut old_thread = {
            let inner = Arc::clone(self);
            let local_p = local.to_path_buf();
            let cancel = old_cancel.clone();
            let race = race.clone();
            match std::thread::Builder::new()
                .name("thurm-ssh-probe".into())
                .spawn(move || {
                    let res =
                        inner.identify_opt_cancellable(&local_p, SSH_PROBE_TIMEOUT, false, &cancel);
                    let (mu, cv) = &*race;
                    mu.lock().old_result = Some(res);
                    cv.notify_all();
                }) {
                Ok(t) => Some(t),
                Err(_) => {
                    // Fall back to direct synchronous probe if thread spawn fails.
                    return match self.identify_opt_cancellable(
                        local,
                        SSH_PROBE_TIMEOUT,
                        false,
                        &master_cancel,
                    ) {
                        Ok(h) => {
                            self.note_build(h.build);
                            SpecProbeResult::Alive
                        }
                        Err(PingError::Protocol(_)) => SpecProbeResult::Dead(
                            "the daemon there now speaks another protocol".into(),
                        ),
                        Err(_) => {
                            SpecProbeResult::Dead("the connection stopped answering".into())
                        }
                    };
                }
            }
        };

        let mut spec_thread: Option<std::thread::JoinHandle<()>> = None;
        let grace_deadline = Instant::now() + self.speculative_replace_grace();

        let outcome = loop {
            if self.stopped()
                || master_cancel.load(Ordering::Acquire)
                || self.reconfigured.load(Ordering::SeqCst)
                || !self.remote.lock().enabled
                || tunnel.try_wait().is_some()
            {
                break SpecProbeResult::Dead("the connection stopped answering".into());
            }

            let (old_done, spec_ready) = {
                let (mu, cv) = &*race;
                let mut st = mu.lock();
                if st.old_result.is_none() && st.spec_result.is_none() {
                    let slice = if spec_thread.is_none() {
                        grace_deadline
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(20))
                    } else {
                        Duration::from_millis(20)
                    };
                    if !slice.is_zero() {
                        cv.wait_for(&mut st, slice);
                    }
                }
                (st.old_result.take(), st.spec_result.take())
            };

            // Check existing-tunnel probe result first: if the old tunnel proved alive, keep it.
            if let Some(res) = old_done {
                match res {
                    Ok(h) => {
                        self.note_build(h.build);
                        break SpecProbeResult::Alive;
                    }
                    Err(PingError::Protocol(_)) => {
                        break SpecProbeResult::Dead(
                            "the daemon there now speaks another protocol".into(),
                        );
                    }
                    Err(_) => {
                        // If a speculative replacement ALSO just finished, prefer taking it over
                        // discarding a live replacement tunnel!
                        if let Some(ready) = spec_ready {
                            old_cancel.store(true, Ordering::Release);
                            shutdown_old_stream();
                            if let Some(t) = old_thread.take() {
                                let _ = t.join();
                            }
                            break self.commit_speculative_tunnel(tunnel, local, &staging, ready);
                        }
                        break SpecProbeResult::Dead("the connection stopped answering".into());
                    }
                }
            }

            if let Some(ready) = spec_ready {
                old_cancel.store(true, Ordering::Release);
                shutdown_old_stream();
                if let Some(t) = old_thread.take() {
                    let _ = t.join();
                }
                break self.commit_speculative_tunnel(tunnel, local, &staging, ready);
            }

            // Launch the speculative replacement once the grace period elapses.
            if spec_thread.is_none() && Instant::now() >= grace_deadline {
                let inner = Arc::clone(self);
                let staging_p = staging.clone();
                let ssh_c = ssh.clone();
                let remote_sock = remote_socket.clone();
                let cancel = spec_cancel.clone();
                let slot = spec_stream.clone();
                let race_c = race.clone();
                spec_thread = std::thread::Builder::new()
                    .name("thurm-ssh-spec".into())
                    .spawn(move || {
                        let res = inner.run_speculative_ssh(
                            &ssh_c,
                            &staging_p,
                            &remote_sock,
                            &cancel,
                            &slot,
                        );
                        let (mu, cv) = &*race_c;
                        let mut st = mu.lock();
                        st.spec_result = res;
                        st.spec_done = true;
                        cv.notify_all();
                    })
                    .ok();
            }
        };

        // Cancel and join both helper threads before returning (never leave detached threads).
        old_cancel.store(true, Ordering::Release);
        spec_cancel.store(true, Ordering::Release);
        shutdown_old_stream();
        shutdown_spec_stream();
        if let Some(t) = old_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = spec_thread {
            let _ = t.join();
        }
        // Drop any unconsumed speculative tunnel and clean up any leftover staging socket.
        if let Some(unused) = race.0.lock().spec_result.take() {
            drop(unused.tunnel);
        }
        let _ = std::fs::remove_file(&staging);
        outcome
    }

    fn run_speculative_ssh(
        self: &Arc<Self>,
        ssh: &Ssh,
        staging: &Path,
        remote_socket: &str,
        cancel: &AtomicBool,
        slot: &Mutex<Option<UnixStream>>,
    ) -> Option<SpecReady> {
        let settings = self.settings.load(Ordering::SeqCst);
        let effective = self.verified_effective_config(ssh, settings, cancel).ok()?;
        let direct_endpoint = parse_direct_ssh_endpoint(&effective);
        let mut spec_attempt = 0u32;
        loop {
            if self.stopped() || cancel.load(Ordering::Acquire) {
                return None;
            }
            let connect_timeout = match spec_attempt {
                0 => Some(2),
                1 => Some(4),
                _ => None,
            };
            let mut new_tunnel = match self.spawn_ssh_tunnel(
                ssh,
                staging,
                remote_socket,
                connect_timeout,
                None,
                None,
                None,
            ) {
                Ok(t) => t,
                Err(_) => return None,
            };
            match self.await_tunnel_in_slot(
                &mut new_tunnel,
                staging,
                true,
                cancel,
                true,
                Some(slot),
                direct_endpoint.as_ref(),
            ) {
                Ok(AwaitOutcome::Ready(version, build, capabilities, daemon_id, pre_stream)) => {
                    return Some(SpecReady {
                        tunnel: new_tunnel,
                        ssh: ssh.clone(),
                        version,
                        build,
                        capabilities,
                        daemon_id,
                        pre_stream,
                    });
                }
                Ok(AwaitOutcome::Redial) => {
                    drop(new_tunnel);
                    let _ = std::fs::remove_file(staging);
                    spec_attempt = spec_attempt.saturating_add(1);
                    continue;
                }
                Ok(AwaitOutcome::DaemonDown) => {
                    drop(new_tunnel);
                    let _ = std::fs::remove_file(staging);
                    return None;
                }
                Err(Failure::Transient(_)) => {
                    drop(new_tunnel);
                    let _ = std::fs::remove_file(staging);
                    let delay = recovery_backoff(spec_attempt);
                    spec_attempt = spec_attempt.saturating_add(1);
                    let watcher = direct_endpoint
                        .as_ref()
                        .and_then(|ep| {
                            ReachabilityWatcher::start(ep.clone(), self.banner_probe_timeout())
                        });
                    let wait_for = if watcher.is_some() {
                        delay.max(SSH_PROBE_TIMEOUT)
                    } else {
                        delay
                    };
                    let until = Instant::now() + wait_for;
                    let mut fallback_deadline: Option<Instant> = None;
                    while Instant::now() < until {
                        if self.stopped() || cancel.load(Ordering::Acquire) {
                            return None;
                        }
                        if let Some(ref w) = watcher {
                            if w.recovered.load(Ordering::Acquire) {
                                break;
                            }
                            if w.already_up.load(Ordering::Acquire) && fallback_deadline.is_none() {
                                // Port 22 was already answering; don't extend wait past `delay`.
                                fallback_deadline = Some(until.min(Instant::now() + delay));
                            }
                            if let Some(fd) = fallback_deadline
                                && Instant::now() >= fd
                            {
                                break;
                            }
                            let slice = fallback_deadline
                                .unwrap_or(until)
                                .saturating_duration_since(Instant::now())
                                .min(Duration::from_millis(20));
                            if !slice.is_zero() {
                                w.wait_slice(slice);
                            }
                        } else {
                            std::thread::sleep(
                                until
                                    .saturating_duration_since(Instant::now())
                                    .min(Duration::from_millis(15)),
                            );
                        }
                    }
                    drop(watcher);
                }
                Err(_) => {
                    drop(new_tunnel);
                    let _ = std::fs::remove_file(staging);
                    return None;
                }
            }
        }
    }

    fn commit_speculative_tunnel(
        &self,
        old_tunnel: &mut Tunnel,
        local: &Path,
        staging: &Path,
        ready: SpecReady,
    ) -> SpecProbeResult {
        let SpecReady {
            tunnel: mut new_tunnel,
            ssh,
            version,
            build,
            capabilities,
            daemon_id,
            pre_stream,
        } = ready;
        if !thurm_proto::hello_compatible(version, &capabilities) || build.is_empty() {
            drop(new_tunnel);
            let _ = std::fs::remove_file(staging);
            return SpecProbeResult::Dead("the daemon there now speaks another protocol".into());
        }
        // Emit Reconnecting and kill the dead old ssh process BEFORE moving the verified new
        // socket into place so existing app/CLI clients disconnect cleanly from the dead tunnel
        // and immediately reconnect to the new live tunnel when Phase::Connected fires.
        self.set(|s| {
            s.phase = Phase::Reconnecting;
            s.message = Some("the connection stopped answering".into());
            s.tunnel_pid = None;
            s.via = None;
        });
        // Close any active spliced front-relay connection on the dead tunnel and kill old ssh.
        old_tunnel.front_relay = None;
        if !old_tunnel.reaped {
            #[cfg(unix)]
            {
                let pid = old_tunnel.child.id();
                if pid > 1 && pid <= libc::pid_t::MAX as u32 {
                    unsafe {
                        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                    }
                }
            }
            let _ = old_tunnel.child.kill();
            let _ = old_tunnel.child.wait();
            old_tunnel.reaped = true;
        }
        if let Some(pre) = pre_stream {
            new_tunnel.front_relay = SshFrontRelay::install(staging, local, pre);
            if new_tunnel.front_relay.is_none() && std::fs::rename(staging, local).is_err() {
                drop(new_tunnel);
                let _ = std::fs::remove_file(staging);
                return SpecProbeResult::Dead("the connection stopped answering".into());
            }
        } else if std::fs::rename(staging, local).is_err() {
            drop(new_tunnel);
            let _ = std::fs::remove_file(staging);
            return SpecProbeResult::Dead("the connection stopped answering".into());
        }
        match self.finish_ssh_tunnel(new_tunnel, &ssh, version, build, capabilities, daemon_id) {
            Ok(finished) => SpecProbeResult::Replaced(finished),
            Err(_) => SpecProbeResult::Dead("the connection stopped answering".into()),
        }
    }
}

struct SpecReady {
    tunnel: Tunnel,
    ssh: Ssh,
    version: u32,
    build: String,
    capabilities: Vec<String>,
    daemon_id: Option<String>,
    pre_stream: Option<UnixStream>,
}

enum SpecProbeResult {
    Alive,
    Replaced(Tunnel),
    Dead(String),
}

fn staging_socket_path(local: &Path) -> PathBuf {
    local.with_extension("s")
}

#[derive(Debug)]
enum AwaitOutcome {
    Ready(u32, String, Vec<String>, Option<String>, Option<UnixStream>),
    DaemonDown,
    /// Reachability watcher proved the network transitioned from unreachable/blackholed to
    /// reachable while `ssh` remained stalled on a pre-recovery socket; immediately re-dial.
    Redial,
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
    if old.transport == Transport::Direct || old.socket.is_empty() {
        return;
    }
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
    let staging = staging_socket_path(Path::new(socket));
    let staging = staging.to_string_lossy();
    (first == "ssh" || first.ends_with("/ssh"))
        && args.contains(" -N ")
        && (args.contains(&format!("-L {socket}:")) || args.contains(&format!("-L {staging}:")))
}

/// Atomically persists `<state_dir>/<name>.state` for `s`.
pub fn write_state_file(s: &Status) {
    let path = thurm_config::remote_state_path(&s.name);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_string(s) {
        let tmp = path.with_extension(format!("state.tmp{}", std::process::id()));
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Removes `<state_dir>/<name>.state` if present.
pub fn remove_state_file(name: &str) {
    let _ = std::fs::remove_file(thurm_config::remote_state_path(name));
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
            enabled: false,
            ..Default::default()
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
            enabled: false,
            clipboard_read,
            ..Default::default()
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
            ..Default::default()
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
            enabled: false,
            ..Default::default()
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

    #[test]
    fn relay_drop_wakes_immediately_without_accept_sleep() {
        let dir = scratch("rdrop");
        let local = dir.join("l.sock");
        let target = thurm_config::parse_remote_tailnet("ws://127.0.0.1:1").unwrap();
        let relay =
            Relay::start(UnixListener::bind(&local).unwrap(), target, dir.join("d.sock"), "t")
                .unwrap();
        // Let the accept thread enter `poll([listener, wake_r], -1)`.
        std::thread::sleep(Duration::from_millis(5));
        let started = Instant::now();
        drop(relay);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(300),
            "Relay::drop waited on accept poll: {elapsed:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn counting_gateway(daemon: PathBuf) -> (u16, Arc<AtomicU64>, tokio::sync::watch::Sender<bool>) {
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::Message;

        let rt = fakes::rt();
        let ln = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let port = ln.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicU64::new(0));
        let accepts_bg = accepts.clone();
        let (stop_tx, mut stop) = tokio::sync::watch::channel(false);
        rt.spawn(async move {
            loop {
                let (tcp, _) = tokio::select! {
                    a = ln.accept() => match a { Ok(a) => a, Err(_) => break },
                    _ = stop.changed() => break,
                };
                let daemon = daemon.clone();
                let accepts_bg = accepts_bg.clone();
                let mut stop = stop.clone();
                tokio::spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    accepts_bg.fetch_add(1, Ordering::SeqCst);
                    let Ok(unix) = tokio::net::UnixStream::connect(&daemon).await else {
                        return;
                    };
                    let (mut sink, mut stream) = ws.split();
                    let (mut rd, mut wr) = unix.into_split();
                    let down = async {
                        let mut buf = vec![0u8; 64 * 1024];
                        while let Ok(n) = rd.read(&mut buf).await {
                            if n == 0
                                || sink
                                    .send(Message::Binary(buf[..n].to_vec().into()))
                                    .await
                                    .is_err()
                            {
                                break;
                            }
                        }
                    };
                    let up = async {
                        while let Some(Ok(msg)) = stream.next().await {
                            if let Message::Binary(b) = msg
                                && wr.write_all(&b).await.is_err()
                            {
                                break;
                            }
                        }
                    };
                    tokio::select! {
                        _ = down => {}
                        _ = up => {}
                        _ = stop.changed() => {}
                    }
                });
            }
        });
        (port, accepts, stop_tx)
    }

    #[test]
    fn relay_reuses_preopened_ws_and_falls_back_when_closed() {
        let dir = scratch("reuse");
        let daemon_sock = dir.join("daemon.sock");
        fakes::daemon(&daemon_sock);
        let dial_sock = dir.join("d.sock");
        fakes::dial_socket(&dial_sock);
        let (port, accepts, _stop) = counting_gateway(daemon_sock);
        let target = thurm_config::parse_remote_tailnet(&format!("ws://127.0.0.1:{port}")).unwrap();

        // 1. Preopened WS from hello_stream_reusable is reused on the first local connection.
        let opened = tn::open(&target, &dial_sock, thurm_tailnet_client::CONNECT_TIMEOUT).unwrap();
        let (pre_stream, hello) =
            hello_stream_reusable(opened.stream, Duration::from_secs(5), true).unwrap();
        let pre_stream = pre_stream.expect("clean DaemonId exchange should keep stream reusable");
        assert_eq!(hello.version, PROTOCOL_VERSION);
        assert_eq!(accepts.load(Ordering::SeqCst), 1);

        let local = dir.join("l.sock");
        let relay = Relay::start_with_preopened(
            UnixListener::bind(&local).unwrap(),
            target.clone(),
            dial_sock.clone(),
            "reuse",
            Some((pre_stream, opened.session)),
        )
        .unwrap();

        let (v, _) = ping(&local, Duration::from_secs(5)).unwrap();
        assert_eq!(v, PROTOCOL_VERSION);
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "first client should reuse preopened WS"
        );

        let (v2, _) = ping(&local, Duration::from_secs(5)).unwrap();
        assert_eq!(v2, PROTOCOL_VERSION);
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "second client should open a fresh WS"
        );
        drop(relay);

        // 2. If the preopened stream closed before the first local client arrives, relay_one
        // discards it and falls back to opening a new WS.
        let (dead_stream, dead_peer) = UnixStream::pair().unwrap();
        drop(dead_peer);
        let opened2 = tn::open(&target, &dial_sock, thurm_tailnet_client::CONNECT_TIMEOUT).unwrap();
        let local2 = dir.join("l2.sock");
        let relay2 = Relay::start_with_preopened(
            UnixListener::bind(&local2).unwrap(),
            target,
            dial_sock,
            "fallback",
            Some((dead_stream, opened2.session)),
        )
        .unwrap();
        let before = accepts.load(Ordering::SeqCst);
        let (v3, _) = ping(&local2, Duration::from_secs(5)).unwrap();
        assert_eq!(v3, PROTOCOL_VERSION);
        assert_eq!(accepts.load(Ordering::SeqCst), before + 1);
        drop(relay2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn supervisor_accepts_hello_compatible() {
        let dir = scratch("compat");
        let sock = dir.join("daemon.sock");
        let ln = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            for conn in ln.incoming() {
                let Ok(mut conn) = conn else { break };
                std::thread::spawn(move || {
                    while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                        let result = match env.request {
                            Request::Hello { .. } => Ok(Response::Hello {
                                version: thurm_proto::MIN_COMPATIBLE_PROTOCOL,
                                daemon_pid: 1,
                                restored: false,
                                build: "compat-build".into(),
                                capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.into()],
                            }),
                            _ => Ok(Response::Ok),
                        };
                        if codec::write_message(
                            &mut conn,
                            &ServerMessage::Response { id: env.id, result },
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });

        let stream = UnixStream::connect(&sock).unwrap();
        let (reusable, hello) = hello_stream_reusable(stream, Duration::from_secs(5), false).unwrap();
        assert!(reusable.is_some());
        assert!(thurm_proto::hello_compatible(
            hello.version,
            &hello.capabilities
        ));
        assert_eq!(hello.build, "compat-build");
        assert!(
            hello
                .capabilities
                .iter()
                .any(|c| c == thurm_proto::CAP_ACTIVE_SIZE)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hello_stream_reusable_discards_stream_when_daemon_id_stalls() {
        let (client, mut peer) = UnixStream::pair().unwrap();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            assert!(matches!(hello.request, Request::Hello { .. }));
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: thurm_proto::BUILD.into(),
                        capabilities: vec![
                            thurm_proto::CAP_ACTIVE_SIZE.into(),
                            thurm_proto::CAP_DAEMON_ID.into(),
                        ],
                    }),
                },
            )
            .unwrap();
            // Read DaemonId, write only a partial frame prefix (no full response), and stall.
            let did: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            assert!(matches!(did.request, Request::DaemonId));
            let _ = std::io::Write::write_all(&mut peer, &[0x10, 0x00, 0x00, 0x00, 0x01]);
            let _ = stop_rx.recv_timeout(Duration::from_secs(5));
        });

        let (reusable, hello) =
            hello_stream_reusable(client, Duration::from_millis(100), true).unwrap();
        assert!(
            reusable.is_none(),
            "partially read/stalled DaemonId must discard stream rather than splicing mid-frame"
        );
        assert_eq!(hello.version, PROTOCOL_VERSION);
        assert!(hello.daemon_id.is_none());

        let _ = stop_tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn hello_stream_tarpit_byte_drip_and_event_flood_fail_within_deadline() {
        // 1. Slowloris byte-drip tarpit: peer declares a 128-byte frame then drips 1 byte every 25ms.
        // Without a total wall-clock deadline, each read would reset SO_RCVTIMEO forever.
        {
            let (client, mut peer) = UnixStream::pair().unwrap();
            let (stop_tx, stop_rx) = std::sync::mpsc::channel();
            let server = std::thread::spawn(move || {
                use std::io::Write;
                let _ = codec::read_message::<_, Envelope>(&mut peer);
                let _ = peer.write_all(&128u32.to_le_bytes());
                for _ in 0..30 {
                    if stop_rx.try_recv().is_ok() {
                        break;
                    }
                    if peer.write_all(&[0u8]).is_err() {
                        break;
                    }
                    let _ = peer.flush();
                    std::thread::sleep(Duration::from_millis(25));
                }
            });
            let timeout = Duration::from_millis(120);
            let started = Instant::now();
            let res = hello_stream_reusable(client, timeout, true);
            let elapsed = started.elapsed();
            let _ = stop_tx.send(());
            let _ = server.join();
            assert!(matches!(res, Err(PingError::Unreachable(_))), "{res:?}");
            assert!(
                elapsed <= Duration::from_millis(400),
                "slowloris tarpit bypassed handshake deadline: {elapsed:?}"
            );
        }

        // 2. Streaming non-matching Event frames every 20ms: must hit the wall-clock deadline.
        {
            let (client, mut peer) = UnixStream::pair().unwrap();
            let (stop_tx, stop_rx) = std::sync::mpsc::channel();
            let server = std::thread::spawn(move || {
                let _ = codec::read_message::<_, Envelope>(&mut peer);
                for _ in 0..30 {
                    if stop_rx.try_recv().is_ok() {
                        break;
                    }
                    if codec::write_message(
                        &mut peer,
                        &ServerMessage::Event(thurm_proto::Event::ConfigReloaded),
                    )
                    .is_err()
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            let timeout = Duration::from_millis(120);
            let started = Instant::now();
            let res = hello_stream_reusable(client, timeout, true);
            let elapsed = started.elapsed();
            let _ = stop_tx.send(());
            let _ = server.join();
            assert!(matches!(res, Err(PingError::Unreachable(_))), "{res:?}");
            assert!(
                elapsed <= Duration::from_millis(400),
                "event flood tarpit bypassed handshake deadline: {elapsed:?}"
            );
        }

        // 3. Immediate burst of > MAX_HELLO_SKIP_FRAMES events before Hello -> rejected by frame cap.
        {
            let (client, mut peer) = UnixStream::pair().unwrap();
            let server = std::thread::spawn(move || {
                let _ = codec::read_message::<_, Envelope>(&mut peer);
                for _ in 0..(MAX_HELLO_SKIP_FRAMES + 5) {
                    if codec::write_message(
                        &mut peer,
                        &ServerMessage::Event(thurm_proto::Event::ConfigReloaded),
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            });
            let res = hello_stream_reusable(client, Duration::from_secs(2), true);
            let _ = server.join();
            assert!(matches!(res, Err(PingError::Unreachable(_))), "{res:?}");
        }
    }

    #[test]
    fn await_tunnel_wakes_on_socket_and_fast_exits_on_stderr_eof() {
        let dir = scratch("await");
        let remote = RemoteConfig {
            name: "await-test".into(),
            host: "me@nowhere".into(),
            ..Default::default()
        };
        let inner = Inner {
            remote: Mutex::new(remote),
            ssh: Mutex::new(None),
            wireguard: Mutex::new(None),
            status: Mutex::new(Status::new(&RemoteConfig {
                name: "await-test".into(),
                host: "me@nowhere".into(),
                ..Default::default()
            })),
            wake: Mutex::new(WakeState::default()),
            cached_remote_socket: Mutex::new(None),
            cached_direct_endpoint: Mutex::new(None),
            cached_effective_config: Mutex::new(None),
            last_hello_ms: AtomicU64::new(0),
            reconfigured: AtomicBool::new(false),
            settings: AtomicU64::new(0),
            connecting: Mutex::new(None),
            cond: Condvar::new(),
            stop: AtomicBool::new(false),
            write_state: false,
            listener: Box::new(|_| {}),
            remote_dir: None,
            iroh_override: None,
        };

        // 1. Socket creation wakes kqueue/poll and completes without waiting for a 50ms sleep.
        let local = dir.join("tunnel.sock");
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 10"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (_eof_r, eof_w) = cloexec_nonblocking_pipe().unwrap();
        let mut tunnel = Tunnel {
            child,
            reaped: false,
            stderr: Arc::new(Mutex::new(String::new())),
            eof_r: Some(_eof_r),
            stderr_eof: Arc::new(AtomicBool::new(false)),
            front_relay: None,
            _wg_bridge: None,
            wg_tunnel: None,
            wg_pool_key: None,
        };
        let local_bg = local.clone();
        let server_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            let ln = UnixListener::bind(&local_bg).unwrap();
            if let Ok((mut conn, _)) = ln.accept()
                && let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn)
            {
                let _ = codec::write_message(
                    &mut conn,
                    &ServerMessage::Response {
                        id: env.id,
                        result: Ok(Response::Hello {
                            version: PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: thurm_proto::BUILD.into(),
                            capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.into()],
                        }),
                    },
                );
            }
        });
        let cancel = AtomicBool::new(false);
        let AwaitOutcome::Ready(ver, build, caps, _id, _pre) = inner
            .await_tunnel(&mut tunnel, &local, false, &cancel, false)
            .unwrap()
        else {
            panic!("unexpected DaemonDown on non-fast-path await_tunnel");
        };
        assert_eq!(ver, PROTOCOL_VERSION);
        assert_eq!(build, thurm_proto::BUILD);
        assert!(thurm_proto::hello_compatible(ver, &caps));
        drop(eof_w);
        drop(tunnel);
        server_thread.join().unwrap();

        // 2. Exited child + stderr EOF returns immediately without 50ms sleep.
        let mut child2 = std::process::Command::new("/bin/sh")
            .args(["-c", "echo 'Permission denied (publickey)' >&2; exit 255"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (eof_r2, eof_w2) = cloexec_nonblocking_pipe().unwrap();
        let stderr2 = Arc::new(Mutex::new(String::new()));
        let mut pipe2 = child2.stderr.take().unwrap();
        let sink2 = stderr2.clone();
        let reader2 = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = pipe2.read_to_string(&mut s);
            *sink2.lock() = s;
            drop(eof_w2);
        });
        let _ = reader2.join();
        let _ = child2.wait();
        let mut tunnel2 = Tunnel {
            child: child2,
            reaped: true,
            stderr: stderr2,
            eof_r: Some(eof_r2),
            stderr_eof: Arc::new(AtomicBool::new(true)),
            front_relay: None,
            _wg_bridge: None,
            wg_tunnel: None,
            wg_pool_key: None,
        };
        let local2 = dir.join("missing.sock");
        let started = Instant::now();
        let err = inner
            .await_tunnel(&mut tunnel2, &local2, false, &cancel, false)
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(45),
            "await_tunnel slept on exit: {elapsed:?}"
        );
        assert!(
            matches!(err, Failure::Attention(ref m) if m.contains("Permission denied")),
            "{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_status_uses_direct_transport_and_empty_socket() {
        let r = RemoteConfig {
            name: "directbox".into(),
            host: "me@directbox".into(),
            mode: thurm_config::RemoteMode::Direct,
            forward_links: false,
            ..Default::default()
        };
        let s = Status::new_direct(&r, Phase::Connected, Some("direct · mosh".into()));
        assert_eq!(s.transport, Transport::Direct);
        assert!(s.socket.is_empty());
        assert_eq!(s.phase, Phase::Connected);
        assert_eq!(s.message.as_deref(), Some("direct · mosh"));
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""transport":"direct""#), "{json}");
        assert_eq!(serde_json::from_str::<Status>(&json).unwrap(), s);
    }

    /// Writes an executable fake `ssh` script into `dir` and returns `(Ssh, script_path)`.
    fn fake_ssh(dir: &Path, body: &str) -> Ssh {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-ssh");
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = dir.join("empty_ssh_config");
        std::fs::write(&cfg, "").unwrap();
        Ssh {
            target: "me@fake".into(),
            config: cfg,
            program: script,
            extra: vec![],
            ssh_agent: crate::SshAgentConfig::default(),
        }
    }

    fn wait_phase(
        rx: &std::sync::mpsc::Receiver<Status>,
        want: Phase,
        timeout: Duration,
    ) -> Option<Status> {
        let deadline = Instant::now() + timeout;
        while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(rem) {
                Ok(s) if s.phase == want => return Some(s),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
        None
    }

    #[test]
    fn dead_ssh_tunnel_wake_probe_fails_fast() {
        let dir = scratch("wakeprobe");
        let name = format!("wp{}", std::process::id());
        let local_sock = dir.join(format!("{name}.sock"));

        // Start a local UnixListener that answers the initial await_tunnel Hello+DaemonId,
        // then blackholes subsequent connections (simulating a NAT-dropped TCP socket after sleep).
        let blackhole = Arc::new(AtomicBool::new(false));
        let bh_bg = blackhole.clone();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_bg = stop_srv.clone();
        let sock_bg = local_sock.clone();
        let srv = std::thread::spawn(move || {
            let mut held = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                if !sock_bg.exists() {
                    let Ok(ln) = UnixListener::bind(&sock_bg) else {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let _ = ln.set_nonblocking(true);
                    while !stop_bg.load(Ordering::Acquire) && sock_bg.exists() {
                        match ln.accept() {
                            Ok((mut conn, _)) => {
                                let _ = conn.set_nonblocking(false);
                                if bh_bg.load(Ordering::Acquire) {
                                    // Hold open without answering (half-open TCP after sleep).
                                    held.push(conn);
                                } else if let Ok(Some(env)) =
                                    codec::read_message::<_, Envelope>(&mut conn)
                                {
                                    let _ = codec::write_message(
                                        &mut conn,
                                        &ServerMessage::Response {
                                            id: env.id,
                                            result: Ok(Response::Hello {
                                                version: PROTOCOL_VERSION,
                                                daemon_pid: 1,
                                                restored: false,
                                                build: thurm_proto::BUILD.into(),
                                                capabilities: vec![
                                                    thurm_proto::CAP_ACTIVE_SIZE.into(),
                                                ],
                                            }),
                                        },
                                    );
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            drop(held);
        });

        let info_json = serde_json::to_string(&crate::ThurmInfo {
            socket: "/remote/thurmd.sock".into(),
            ..crate::ThurmInfo::current()
        })
        .unwrap();
        let script = format!(
            concat!(
                "#!/bin/sh\n",
                "for a in \"$@\"; do\n",
                "  if [ \"$a\" = \"-G\" ]; then echo 'hostname 127.0.0.1'; exit 0; fi\n",
                "  if [ \"$a\" = \"-N\" ]; then exec sleep 60; fi\n",
                "done\n",
                "echo 'os=Linux'\n",
                "echo 'arch=x86_64'\n",
                "echo 'home=/home/me'\n",
                "echo 'thurm=/usr/bin/thurm'\n",
                "printf 'info=%s\\n' '{info_json}'\n",
                "echo 'daemon_start_rc=0'\n",
            ),
            info_json = info_json,
        );
        let ssh = fake_ssh(&dir, &script);
        let (tx, rx) = std::sync::mpsc::channel();
        let remote = RemoteConfig {
            name: name.clone(),
            host: "me@fake".into(),
            enabled: true,
            ..Default::default()
        };
        let sup = Supervisor::start_in_dir(remote, Some(ssh), dir.clone(), move |s| {
            let _ = tx.send(s.clone());
        });

        let connected = wait_phase(&rx, Phase::Connected, Duration::from_secs(5))
            .expect("initial tunnel should connect");
        assert_eq!(connected.phase, Phase::Connected);

        // Simulate sleep: tunnel stays alive locally, remote side stops answering.
        blackhole.store(true, Ordering::Release);
        let started = Instant::now();
        sup.kick(true);
        let reconnecting = wait_phase(&rx, Phase::Reconnecting, Duration::from_secs(5));
        let elapsed = started.elapsed();

        stop_srv.store(true, Ordering::Release);
        drop(sup);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            reconnecting.is_some(),
            "dead SSH tunnel wake probe did not drop tunnel within 5s (elapsed={elapsed:?})"
        );
    }

    #[test]
    fn kick_resets_exponential_backoff_attempt() {
        let dir = scratch("kickbackoff");
        let name = format!("kb{}", std::process::id());
        let script = concat!(
            "#!/bin/sh\n",
            "for a in \"$@\"; do\n",
            "  if [ \"$a\" = \"-G\" ]; then echo 'hostname 127.0.0.1'; exit 0; fi\n",
            "done\n",
            "echo 'ssh: connect to host fake port 22: Connection refused' >&2\n",
            "exit 255\n",
        );
        let ssh = fake_ssh(&dir, script);
        let (tx, rx) = std::sync::mpsc::channel();
        let remote = RemoteConfig {
            name: name.clone(),
            host: "me@fake".into(),
            enabled: true,
            ..Default::default()
        };
        let sup = Supervisor::start_in_dir(remote, Some(ssh), dir.clone(), move |s| {
            let _ = tx.send(s.clone());
        });

        // Wait until backoff climbs to >= 4s (attempt 0 -> 1s, attempt 1 -> 2s, attempt 2 -> 4s).
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut saw_high_backoff = false;
        while Instant::now() < deadline {
            if let Ok(s) = rx.recv_timeout(Duration::from_millis(200))
                && let Some(retry_at) = s.retry_at
                && retry_at.saturating_sub(now_secs()) >= 3
            {
                saw_high_backoff = true;
                break;
            }
        }
        assert!(saw_high_backoff, "expected backoff to climb to >= 4s");

        // Drain queued events, then simulate wake/network-up kick.
        while rx.try_recv().is_ok() {}
        sup.kick(false);

        // Next failure right after kick must schedule a fresh 1s backoff, not 8s+.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut next_delay = None;
        while Instant::now() < deadline {
            if let Ok(s) = rx.recv_timeout(Duration::from_millis(200))
                && let Some(retry_at) = s.retry_at
            {
                next_delay = Some(retry_at.saturating_sub(now_secs()));
                break;
            }
        }
        drop(sup);
        let _ = std::fs::remove_dir_all(&dir);

        let delay = next_delay.expect("expected retry_at after kicked failure");
        assert!(
            delay <= 2,
            "kick did not reset exponential backoff: next retry scheduled in {delay}s"
        );
    }

    #[test]
    fn drop_cancels_inflight_probe_promptly() {
        let dir = scratch("dropprobe");
        let name = format!("dp{}", std::process::id());
        let started_marker = dir.join("probe-started");
        let script = format!(
            concat!(
                "#!/bin/sh\n",
                "for a in \"$@\"; do\n",
                "  if [ \"$a\" = \"-G\" ]; then echo 'hostname 127.0.0.1'; exit 0; fi\n",
                "done\n",
                "touch '{}'\n",
                "sleep 25\n",
            ),
            started_marker.display()
        );
        let ssh = fake_ssh(&dir, &script);
        let remote = RemoteConfig {
            name,
            host: "me@fake".into(),
            enabled: true,
            ..Default::default()
        };
        let sup = Supervisor::start_in_dir(remote, Some(ssh), dir.clone(), |_| {});
        let wait_dl = Instant::now() + Duration::from_secs(5);
        while !started_marker.exists() {
            assert!(Instant::now() < wait_dl, "probe never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let drop_start = Instant::now();
        drop(sup);
        let elapsed = drop_start.elapsed();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            elapsed < Duration::from_secs(2),
            "Supervisor::drop blocked behind hung probe_and_start: {elapsed:?}"
        );
    }

    #[test]
    fn fast_path_reconnect_skips_probe_and_falls_back_when_daemon_down() {
        let dir = scratch("fastpath");
        let name = format!("fp{}", std::process::id());
        let local_sock = dir.join(format!("{name}.sock"));

        let probe_log = dir.join("probes");
        let tunnel_log = dir.join("tunnels");
        let tunnel_ready = dir.join("tunnel-ready");
        let tunnel_ready_bg = tunnel_ready.clone();
        let daemon_down = Arc::new(AtomicBool::new(false));
        let daemon_down_bg = daemon_down.clone();
        let daemon_id_val = Arc::new(Mutex::new("daemon-1".to_owned()));
        let daemon_id_bg = daemon_id_val.clone();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_bg = stop_srv.clone();
        let sock_bg = local_sock.clone();

        // Fake tunnel listener that accepts on `local_sock` once `fake-ssh -N` signals ready:
        // - When `daemon_down == false`, answers Hello and DaemonId normally.
        // - When `daemon_down == true`, closes immediately (simulating OpenSSH channel open failure
        //   when remote thurmd is not running).
        let srv = std::thread::spawn(move || {
            loop {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                if !sock_bg.exists() && tunnel_ready_bg.exists() {
                    let _ = std::fs::remove_file(&tunnel_ready_bg);
                    let Ok(ln) = UnixListener::bind(&sock_bg) else {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let _ = ln.set_nonblocking(true);
                    while !stop_bg.load(Ordering::Acquire) && sock_bg.exists() {
                        match ln.accept() {
                            Ok((mut conn, _)) => {
                                let _ = conn.set_nonblocking(false);
                                if daemon_down_bg.load(Ordering::Acquire) {
                                    drop(conn);
                                    continue;
                                }
                                while let Ok(Some(env)) =
                                    codec::read_message::<_, Envelope>(&mut conn)
                                {
                                    let result = match env.request {
                                        Request::Hello { .. } => Ok(Response::Hello {
                                            version: PROTOCOL_VERSION,
                                            daemon_pid: 1,
                                            restored: false,
                                            build: thurm_proto::BUILD.into(),
                                            capabilities: vec![
                                                thurm_proto::CAP_ACTIVE_SIZE.into(),
                                                thurm_proto::CAP_DAEMON_ID.into(),
                                            ],
                                        }),
                                        Request::DaemonId => {
                                            Ok(Response::Text(daemon_id_bg.lock().clone()))
                                        }
                                        _ => Ok(Response::Ok),
                                    };
                                    if codec::write_message(
                                        &mut conn,
                                        &ServerMessage::Response { id: env.id, result },
                                    )
                                    .is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        });

        let daemon_down_file = dir.join("daemon-down");
        let info_json = serde_json::to_string(&crate::ThurmInfo {
            socket: "/remote/thurmd.sock".into(),
            daemon_id: Some("daemon-1".into()),
            ..crate::ThurmInfo::current()
        })
        .unwrap();
        let script = format!(
            concat!(
                "#!/bin/sh\n",
                "for a in \"$@\"; do\n",
                "  if [ \"$a\" = \"-G\" ]; then echo 'hostname 127.0.0.1'; exit 0; fi\n",
                "  if [ \"$a\" = \"-N\" ]; then\n",
                "    echo 1 >> '{tunnel_log}'\n",
                "    if [ -f '{down_file}' ]; then\n",
                "      echo 'channel 1: open failed: connect failed: Connection refused' >&2\n",
                "    fi\n",
                "    touch '{tunnel_ready}'\n",
                "    exec sleep 60\n",
                "  fi\n",
                "done\n",
                "echo 1 >> '{probe_log}'\n",
                "rm -f '{down_file}'\n",
                "echo 'os=Linux'\n",
                "echo 'arch=x86_64'\n",
                "echo 'home=/home/me'\n",
                "echo 'thurm=/usr/bin/thurm'\n",
                "printf 'info=%s\\n' '{info_json}'\n",
                "echo 'daemon_start_rc=0'\n",
            ),
            tunnel_log = tunnel_log.display(),
            tunnel_ready = tunnel_ready.display(),
            probe_log = probe_log.display(),
            down_file = daemon_down_file.display(),
            info_json = info_json,
        );
        let ssh = fake_ssh(&dir, &script);
        let (tx, rx) = std::sync::mpsc::channel();
        let remote = RemoteConfig {
            name: name.clone(),
            host: "me@fake".into(),
            enabled: true,
            ..Default::default()
        };
        let sup = Supervisor::start_in_dir(remote, Some(ssh), dir.clone(), move |s| {
            let _ = tx.send(s.clone());
        });

        // 1. Initial connect: runs probe_and_start once + tunnel once, sees daemon-1.
        let s1 = wait_phase(&rx, Phase::Connected, Duration::from_secs(5))
            .expect("initial connect failed");
        assert_eq!(s1.daemon_id.as_deref(), Some("daemon-1"));
        let count_lines = |p: &Path| {
            std::fs::read_to_string(p)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };
        assert_eq!(count_lines(&probe_log), 1);
        assert_eq!(count_lines(&tunnel_log), 1);

        // 2. Tunnel dies while remote daemon is still running (with a refreshed daemon_id):
        //    fast-path skips probe_and_start AND refreshes daemon_id to daemon-2!
        *daemon_id_val.lock() = "daemon-2".into();
        let pid1 = s1.tunnel_pid.expect("tunnel pid 1");
        unsafe { libc::kill(pid1 as libc::pid_t, libc::SIGKILL) };
        let s2 = wait_phase(&rx, Phase::Connected, Duration::from_secs(5))
            .expect("fast-path reconnect failed");
        assert_ne!(s2.tunnel_pid, Some(pid1));
        assert_eq!(
            s2.daemon_id.as_deref(),
            Some("daemon-2"),
            "fast-path reconnect must refresh daemon_id rather than keeping stale status"
        );
        assert_eq!(
            count_lines(&probe_log),
            1,
            "reconnect to same host with running daemon must skip probe_and_start"
        );
        assert_eq!(count_lines(&tunnel_log), 2);

        // 3. Tunnel dies AND remote daemon is down: fast-path detects failure and falls back to probe_and_start!
        daemon_down.store(true, Ordering::Release);
        std::fs::write(&daemon_down_file, b"1").unwrap();
        let down_file_watch = daemon_down_file.clone();
        let daemon_down_watch = daemon_down.clone();
        let stop_watch = stop_srv.clone();
        let watcher = std::thread::spawn(move || {
            while !stop_watch.load(Ordering::Acquire) {
                if !down_file_watch.exists() {
                    daemon_down_watch.store(false, Ordering::Release);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let pid2 = s2.tunnel_pid.expect("tunnel pid 2");
        unsafe { libc::kill(pid2 as libc::pid_t, libc::SIGKILL) };
        let s3 = wait_phase(&rx, Phase::Connected, Duration::from_secs(8))
            .expect("fallback to probe_and_start after daemon down failed");
        assert_ne!(s3.tunnel_pid, Some(pid2));
        assert_eq!(
            count_lines(&probe_log),
            2,
            "fast-path failure when remote daemon is down must fall back to probe_and_start"
        );

        stop_srv.store(true, Ordering::Release);
        drop(sup);
        let _ = watcher.join();
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_cancels_inflight_connect_and_probe_kick_does_not() {
        let dir = scratch("resetcancel");
        let name = format!("rc{}", std::process::id());
        let local_sock = dir.join(format!("{name}.sock"));

        let started_marker = dir.join("attempt-started");
        let net_up_marker = dir.join("net-up");
        let attempt_log = dir.join("attempts");
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_bg = stop_srv.clone();
        let sock_bg = local_sock.clone();
        let srv = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                if !sock_bg.exists() {
                    let Ok(ln) = UnixListener::bind(&sock_bg) else {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let _ = ln.set_nonblocking(true);
                    while !stop_bg.load(Ordering::Acquire) && sock_bg.exists() {
                        match ln.accept() {
                            Ok((mut conn, _)) => {
                                let _ = conn.set_nonblocking(false);
                                if let Ok(Some(env)) =
                                    codec::read_message::<_, Envelope>(&mut conn)
                                {
                                    let _ = codec::write_message(
                                        &mut conn,
                                        &ServerMessage::Response {
                                            id: env.id,
                                            result: Ok(Response::Hello {
                                                version: PROTOCOL_VERSION,
                                                daemon_pid: 1,
                                                restored: false,
                                                build: thurm_proto::BUILD.into(),
                                                capabilities: vec![
                                                    thurm_proto::CAP_ACTIVE_SIZE.into(),
                                                ],
                                            }),
                                        },
                                    );
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let info_json = serde_json::to_string(&crate::ThurmInfo {
            socket: "/remote/thurmd.sock".into(),
            ..crate::ThurmInfo::current()
        })
        .unwrap();
        let script = format!(
            concat!(
                "#!/bin/sh\n",
                "for a in \"$@\"; do\n",
                "  if [ \"$a\" = \"-G\" ]; then echo 'hostname 127.0.0.1'; exit 0; fi\n",
                "  if [ \"$a\" = \"-N\" ]; then exec sleep 60; fi\n",
                "done\n",
                "echo 1 >> '{attempt_log}'\n",
                "touch '{started}'\n",
                "if [ ! -f '{net_up}' ]; then\n",
                "  sleep 25\n",
                "  exit 255\n",
                "fi\n",
                "echo 'os=Linux'\n",
                "echo 'arch=x86_64'\n",
                "echo 'home=/home/me'\n",
                "echo 'thurm=/usr/bin/thurm'\n",
                "printf 'info=%s\\n' '{info_json}'\n",
                "echo 'daemon_start_rc=0'\n",
            ),
            attempt_log = attempt_log.display(),
            started = started_marker.display(),
            net_up = net_up_marker.display(),
            info_json = info_json,
        );
        let ssh = fake_ssh(&dir, &script);
        let (tx, rx) = std::sync::mpsc::channel();
        let remote = RemoteConfig {
            name: name.clone(),
            host: "me@fake".into(),
            enabled: true,
            ..Default::default()
        };
        let sup = Supervisor::start_in_dir(remote, Some(ssh), dir.clone(), move |s| {
            let _ = tx.send(s.clone());
        });

        let dl = Instant::now() + Duration::from_secs(5);
        while !started_marker.exists() {
            assert!(Instant::now() < dl, "first attempt never started");
            std::thread::sleep(Duration::from_millis(10));
        }

        sup.kick(true);
        std::thread::sleep(Duration::from_millis(120));
        let count_after_probe_kick = std::fs::read_to_string(&attempt_log)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        assert_eq!(
            count_after_probe_kick, 1,
            "kick(true) must not cancel an already-in-flight connect attempt"
        );

        std::fs::write(&net_up_marker, b"1").unwrap();
        let reset_start = Instant::now();
        sup.reset();
        let connected = wait_phase(&rx, Phase::Connected, Duration::from_secs(4));
        let elapsed = reset_start.elapsed();

        stop_srv.store(true, Ordering::Release);
        drop(sup);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            connected.is_some(),
            "Supervisor::reset() did not cancel hung pre-wake probe and reconnect promptly (elapsed={elapsed:?})"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "reset reconnect took too long: {elapsed:?}"
        );
    }

    #[test]
    fn reset_of_short_lived_tunnel_after_failures_bypasses_backoff() {
        let dir = scratch("shortlive");
        let name = format!("sl{}", std::process::id());
        let local_sock = dir.join(format!("{name}.sock"));

        let allow_connect = dir.join("allow-connect");
        let blackhole = Arc::new(AtomicBool::new(false));
        let bh_bg = blackhole.clone();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_bg = stop_srv.clone();
        let sock_bg = local_sock.clone();
        let srv = std::thread::spawn(move || {
            let mut held = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                if !sock_bg.exists() {
                    let Ok(ln) = UnixListener::bind(&sock_bg) else {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let _ = ln.set_nonblocking(true);
                    while !stop_bg.load(Ordering::Acquire) && sock_bg.exists() {
                        match ln.accept() {
                            Ok((mut conn, _)) => {
                                let _ = conn.set_nonblocking(false);
                                if bh_bg.load(Ordering::Acquire) {
                                    held.push(conn);
                                    continue;
                                }
                                while let Ok(Some(env)) =
                                    codec::read_message::<_, Envelope>(&mut conn)
                                {
                                    let result = match env.request {
                                        Request::Hello { .. } => Ok(Response::Hello {
                                            version: PROTOCOL_VERSION,
                                            daemon_pid: 1,
                                            restored: false,
                                            build: thurm_proto::BUILD.into(),
                                            capabilities: vec![
                                                thurm_proto::CAP_ACTIVE_SIZE.into(),
                                            ],
                                        }),
                                        _ => Ok(Response::Ok),
                                    };
                                    if codec::write_message(
                                        &mut conn,
                                        &ServerMessage::Response { id: env.id, result },
                                    )
                                    .is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            drop(held);
        });

        let info_json = serde_json::to_string(&crate::ThurmInfo {
            socket: "/remote/thurmd.sock".into(),
            ..crate::ThurmInfo::current()
        })
        .unwrap();
        let script = format!(
            concat!(
                "#!/bin/sh\n",
                "for a in \"$@\"; do\n",
                "  if [ \"$a\" = \"-G\" ]; then echo 'hostname 127.0.0.1'; exit 0; fi\n",
                "  if [ \"$a\" = \"-N\" ]; then exec sleep 60; fi\n",
                "done\n",
                "if [ ! -f '{allow}' ]; then\n",
                "  echo 'ssh: connect to host fake port 22: Connection refused' >&2\n",
                "  exit 255\n",
                "fi\n",
                "echo 'os=Linux'\n",
                "echo 'arch=x86_64'\n",
                "echo 'home=/home/me'\n",
                "echo 'thurm=/usr/bin/thurm'\n",
                "printf 'info=%s\\n' '{info_json}'\n",
                "echo 'daemon_start_rc=0'\n",
            ),
            allow = allow_connect.display(),
            info_json = info_json,
        );
        let ssh = fake_ssh(&dir, &script);
        let (tx, rx) = std::sync::mpsc::channel();
        let remote = RemoteConfig {
            name: name.clone(),
            host: "me@fake".into(),
            enabled: true,
            ..Default::default()
        };
        let sup = Supervisor::start_in_dir(remote, Some(ssh), dir.clone(), move |s| {
            let _ = tx.send(s.clone());
        });

        // Accumulate backoff >= 4s (attempts 0, 1, 2 -> 1s, 2s, 4s).
        let dl = Instant::now() + Duration::from_secs(6);
        let mut saw_backoff = false;
        while Instant::now() < dl {
            if let Ok(s) = rx.recv_timeout(Duration::from_millis(200))
                && let Some(retry_at) = s.retry_at
                && retry_at.saturating_sub(now_secs()) >= 3
            {
                saw_backoff = true;
                break;
            }
        }
        assert!(saw_backoff, "expected accumulated backoff >= 4s");

        // Let the next scheduled attempt connect naturally (keeping attempt >= 3, < HEALTHY_AFTER).
        std::fs::write(&allow_connect, b"1").unwrap();
        let s1 = wait_phase(&rx, Phase::Connected, Duration::from_secs(8))
            .expect("expected connection after prior failures");
        let pid1 = s1.tunnel_pid.expect("pid 1");

        // Immediately blackhole the short-lived tunnel and trigger wake reset.
        // Once the probe fails (~3s), flip blackhole back off and assert it reconnects
        // immediately without sleeping out the 8s+ accumulated backoff.
        blackhole.store(true, Ordering::Release);
        let reset_at = Instant::now();
        sup.reset();
        let _reconn = wait_phase(&rx, Phase::Reconnecting, Duration::from_secs(5))
            .expect("probe should drop dead short-lived tunnel");
        blackhole.store(false, Ordering::Release);
        let s2 = wait_phase(&rx, Phase::Connected, Duration::from_secs(3));
        let total = reset_at.elapsed();

        stop_srv.store(true, Ordering::Release);
        drop(sup);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);

        let s2 = s2.expect("failed wake probe on short-lived tunnel must bypass backoff");
        assert_ne!(s2.tunnel_pid, Some(pid1));
        assert!(
            total < Duration::from_secs(6),
            "short-lived tunnel wake probe waited out accumulated backoff: {total:?}"
        );
    }

    #[test]
    fn reset_cancels_blackholed_hello_promptly() {
        let dir = scratch("bhhello");
        let name = format!("bh{}", std::process::id());
        let local_sock = dir.join(format!("{name}.sock"));

        let blackhole = Arc::new(AtomicBool::new(true));
        let bh_bg = blackhole.clone();
        let hello_accepted = Arc::new(AtomicBool::new(false));
        let acc_bg = hello_accepted.clone();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_bg = stop_srv.clone();
        let sock_bg = local_sock.clone();
        let srv = std::thread::spawn(move || {
            let mut held = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                if !sock_bg.exists() {
                    let Ok(ln) = UnixListener::bind(&sock_bg) else {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let _ = ln.set_nonblocking(true);
                    while !stop_bg.load(Ordering::Acquire) && sock_bg.exists() {
                        match ln.accept() {
                            Ok((mut conn, _)) => {
                                let _ = conn.set_nonblocking(false);
                                if bh_bg.load(Ordering::Acquire) {
                                    // Read client Hello and stall forever without replying.
                                    let _ = codec::read_message::<_, Envelope>(&mut conn);
                                    acc_bg.store(true, Ordering::Release);
                                    held.push(conn);
                                    continue;
                                }
                                while let Ok(Some(env)) =
                                    codec::read_message::<_, Envelope>(&mut conn)
                                {
                                    let result = match env.request {
                                        Request::Hello { .. } => Ok(Response::Hello {
                                            version: PROTOCOL_VERSION,
                                            daemon_pid: 1,
                                            restored: false,
                                            build: thurm_proto::BUILD.into(),
                                            capabilities: vec![
                                                thurm_proto::CAP_ACTIVE_SIZE.into(),
                                            ],
                                        }),
                                        _ => Ok(Response::Ok),
                                    };
                                    if codec::write_message(
                                        &mut conn,
                                        &ServerMessage::Response { id: env.id, result },
                                    )
                                    .is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            drop(held);
        });

        let info_json = serde_json::to_string(&crate::ThurmInfo {
            socket: "/remote/thurmd.sock".into(),
            ..crate::ThurmInfo::current()
        })
        .unwrap();
        let script = format!(
            concat!(
                "#!/bin/sh\n",
                "for a in \"$@\"; do\n",
                "  if [ \"$a\" = \"-G\" ]; then echo 'hostname 127.0.0.1'; exit 0; fi\n",
                "  if [ \"$a\" = \"-N\" ]; then exec sleep 60; fi\n",
                "done\n",
                "echo 'os=Linux'\n",
                "echo 'arch=x86_64'\n",
                "echo 'home=/home/me'\n",
                "echo 'thurm=/usr/bin/thurm'\n",
                "printf 'info=%s\\n' '{info_json}'\n",
                "echo 'daemon_start_rc=0'\n",
            ),
            info_json = info_json,
        );
        let ssh = fake_ssh(&dir, &script);
        let (tx, rx) = std::sync::mpsc::channel();
        let remote = RemoteConfig {
            name: name.clone(),
            host: "me@fake".into(),
            enabled: true,
            ..Default::default()
        };
        let sup = Supervisor::start_in_dir(remote, Some(ssh), dir.clone(), move |s| {
            let _ = tx.send(s.clone());
        });

        // Wait until await_tunnel has sent Hello and is blocked waiting for a reply (5s timeout).
        let dl = Instant::now() + Duration::from_secs(5);
        while !hello_accepted.load(Ordering::Acquire) {
            assert!(Instant::now() < dl, "blackholed Hello never arrived");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Flip peer healthy and send reset: must interrupt the 5s Hello read and connect in < 2s.
        blackhole.store(false, Ordering::Release);
        let reset_at = Instant::now();
        sup.reset();
        let connected = wait_phase(&rx, Phase::Connected, Duration::from_secs(2));
        let elapsed = reset_at.elapsed();

        stop_srv.store(true, Ordering::Release);
        drop(sup);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            connected.is_some(),
            "reset did not interrupt blackholed Hello promptly (elapsed={elapsed:?})"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "blackholed Hello cancel took too long: {elapsed:?}"
        );
    }

    #[test]
    fn tailnet_hold_relay_preserves_probe_failed_on_dial_failure() {
        let dir = scratch("tnprobe");
        let name = format!("tnp{}", std::process::id());
        let local = dir.join(format!("{name}.sock"));
        let dial_sock = dir.join("d.sock");
        fakes::dial_socket(&dial_sock);

        let remote = RemoteConfig {
            name: name.clone(),
            host: "me@fake".into(),
            tailnet: Some("ws://127.0.0.1:1".into()),
            enabled: true,
            ..Default::default()
        };
        let make_inner = || Inner {
            remote: Mutex::new(remote.clone()),
            ssh: Mutex::new(None),
            wireguard: Mutex::new(None),
            status: Mutex::new(Status::new(&remote)),
            wake: Mutex::new(WakeState::default()),
            cached_remote_socket: Mutex::new(None),
            cached_direct_endpoint: Mutex::new(None),
            cached_effective_config: Mutex::new(None),
            last_hello_ms: AtomicU64::new(0),
            reconfigured: AtomicBool::new(false),
            settings: AtomicU64::new(0),
            connecting: Mutex::new(None),
            cond: Condvar::new(),
            stop: AtomicBool::new(false),
            listener: Box::new(|_| {}),
            write_state: false,
            remote_dir: Some(dir.clone()),
            iroh_override: None,
        };

        let target = thurm_config::parse_remote_tailnet("ws://127.0.0.1:1").unwrap();

        // 1. Requested wake reset probe whose fresh tailnet dial fails must preserve
        //    `probe_failed == true` so `run` resets accumulated backoff.
        let inner = make_inner();
        let relay = Relay::start(
            UnixListener::bind(&local).unwrap(),
            target.clone(),
            dial_sock.clone(),
            &name,
        )
        .unwrap();
        inner.wake.lock().pending = Some(KickMode::Reset);
        let outcome = inner.hold_relay(relay);
        let _ = std::fs::remove_file(&local);
        assert!(
            matches!(
                outcome,
                HoldOutcome::Failed {
                    probe_failed: true,
                    ..
                }
            ),
            "expected Failed with probe_failed=true on reset probe dial error, got {:?}",
            match outcome {
                HoldOutcome::Replaced(_) => "Replaced".into(),
                HoldOutcome::Ended {
                    reason,
                    probe_failed,
                } => format!("Ended({reason}, probe_failed={probe_failed})"),
                HoldOutcome::Failed {
                    failure,
                    probe_failed,
                } => format!("Failed({failure:?}, probe_failed={probe_failed})"),
            }
        );

        // 2. Unrequested background relay failure must keep `probe_failed == false`.
        let inner2 = make_inner();
        let relay2 = Relay::start(
            UnixListener::bind(&local).unwrap(),
            target,
            dial_sock,
            &name,
        )
        .unwrap();
        *relay2.shared.failure.lock() = Some(RelayFailure::Open(OpenError::Connect(
            ConnectError::Unreachable("dial refused".into()),
        )));
        let outcome2 = inner2.hold_relay(relay2);
        let _ = std::fs::remove_file(&local);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            matches!(
                outcome2,
                HoldOutcome::Failed {
                    probe_failed: false,
                    ..
                }
            ),
            "expected Failed with probe_failed=false on unrequested relay failure"
        );
    }

    #[test]
    fn parse_direct_ssh_endpoint_handles_families_and_skips_proxies() {
        let ep = parse_direct_ssh_endpoint(
            "hostname devbox.example.com\nport 2222\naddressfamily inet\nproxycommand none\nproxyjump none\n",
        )
        .expect("direct endpoint");
        assert_eq!(ep.hostname, "devbox.example.com");
        assert_eq!(ep.port, 2222);
        assert_eq!(ep.family, AddrFamily::V4Only);

        let ep6 = parse_direct_ssh_endpoint("hostname ::1\naddressfamily inet6\n")
            .expect("v6 default port");
        assert_eq!(ep6.port, 22);
        assert_eq!(ep6.family, AddrFamily::V6Only);

        assert!(
            parse_direct_ssh_endpoint("hostname devbox\nproxyjump bastion\n").is_none(),
            "ProxyJump hosts must skip direct TCP banner probing"
        );
        assert!(
            parse_direct_ssh_endpoint("hostname devbox\nproxycommand nc %h %p\n").is_none(),
            "ProxyCommand hosts must skip direct TCP banner probing"
        );
    }

    #[test]
    fn interleave_addrs_interleaves_ipv6_and_ipv4() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
        let v6a = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 22);
        let v6b = SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)), 22);
        let v4a = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 22);
        let v4b = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 22);
        assert_eq!(
            interleave_addrs([v6a, v6b, v4a, v4b]),
            vec![v6a, v4a, v6b, v4b]
        );
    }

    #[test]
    fn recovery_backoff_starts_subsecond_and_caps_at_max() {
        assert!(recovery_backoff(0) < Duration::from_secs(1));
        for i in 0..20 {
            assert!(recovery_backoff(i) <= recovery_backoff(i + 1));
        }
        assert_eq!(recovery_backoff(100), MAX_BACKOFF);
    }

    #[test]
    fn stale_tunnel_recognizes_staging_socket() {
        let staging_args = "ssh -F /c -o BatchMode=yes -N -T -L /x/loop.s:/r.sock devbox";
        assert!(is_stale_tunnel(staging_args, "/x/loop.sock"));
    }

    #[test]
    fn hello_stream_cancellable_pipelines_daemon_id_and_tolerates_legacy_daemon() {
        // 1. Modern daemon advertising CAP_DAEMON_ID receives pipelined Hello+DaemonId.
        {
            let (client, mut peer) = UnixStream::pair().unwrap();
            let srv = std::thread::spawn(move || {
                let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
                let did: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
                assert!(matches!(hello.request, Request::Hello { .. }));
                assert!(matches!(did.request, Request::DaemonId));
                codec::write_message(
                    &mut peer,
                    &ServerMessage::Response {
                        id: hello.id,
                        result: Ok(Response::Hello {
                            version: PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: thurm_proto::BUILD.into(),
                            capabilities: vec![
                                thurm_proto::CAP_ACTIVE_SIZE.into(),
                                thurm_proto::CAP_DAEMON_ID.into(),
                            ],
                        }),
                    },
                )
                .unwrap();
                codec::write_message(
                    &mut peer,
                    &ServerMessage::Response {
                        id: did.id,
                        result: Ok(Response::Text("pipelined-id".into())),
                    },
                )
                .unwrap();
            });
            let cancel = AtomicBool::new(false);
            let h = hello_stream_cancellable(client, Duration::from_secs(2), true, &cancel).unwrap();
            srv.join().unwrap();
            assert_eq!(h.daemon_id.as_deref(), Some("pipelined-id"));
        }

        // 2. Legacy daemon without CAP_DAEMON_ID only reads Hello and closes without hanging.
        {
            let (client, mut peer) = UnixStream::pair().unwrap();
            let srv = std::thread::spawn(move || {
                let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
                assert!(matches!(hello.request, Request::Hello { .. }));
                codec::write_message(
                    &mut peer,
                    &ServerMessage::Response {
                        id: hello.id,
                        result: Ok(Response::Hello {
                            version: PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: thurm_proto::BUILD.into(),
                            capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.into()],
                        }),
                    },
                )
                .unwrap();
            });
            let cancel = AtomicBool::new(false);
            let h = hello_stream_cancellable(client, Duration::from_secs(2), true, &cancel).unwrap();
            srv.join().unwrap();
            assert_eq!(h.daemon_id, None);
        }
    }

    #[test]
    fn speculative_wake_replaces_dead_tunnel_faster_than_probe_timeout() {
        let dir = scratch("specwake");
        let name = format!("sw{}", std::process::id());
        let local_sock = dir.join(format!("{name}.sock"));
        let staging_sock = staging_socket_path(&local_sock);

        let old_blackhole = Arc::new(AtomicBool::new(false));
        let ob_bg = old_blackhole.clone();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_bg = stop_srv.clone();
        let local_bg = local_sock.clone();
        let staging_bg = staging_sock.clone();
        let spec_ready = dir.join("spec-ready");
        let spec_ready_bg = spec_ready.clone();

        let srv = std::thread::spawn(move || {
            let mut held = Vec::new();
            let mut local_ln: Option<UnixListener> = None;
            let mut staging_ln: Option<UnixListener> = None;
            while !stop_bg.load(Ordering::Acquire) {
                if !local_bg.exists() {
                    local_ln = UnixListener::bind(&local_bg).ok().inspect(|ln| {
                        let _ = ln.set_nonblocking(true);
                    });
                }
                if spec_ready_bg.exists() && !staging_bg.exists() {
                    let _ = std::fs::remove_file(&spec_ready_bg);
                    staging_ln = UnixListener::bind(&staging_bg).ok().inspect(|ln| {
                        let _ = ln.set_nonblocking(true);
                    });
                }
                if let Some(ref ln) = local_ln
                    && let Ok((mut conn, _)) = ln.accept()
                {
                    let _ = conn.set_nonblocking(false);
                    if ob_bg.load(Ordering::Acquire) {
                        held.push(conn);
                    } else if let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                        let _ = codec::write_message(
                            &mut conn,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Hello {
                                    version: PROTOCOL_VERSION,
                                    daemon_pid: 1,
                                    restored: false,
                                    build: thurm_proto::BUILD.into(),
                                    capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.into()],
                                }),
                            },
                        );
                    }
                }
                if let Some(ref ln) = staging_ln
                    && let Ok((mut conn, _)) = ln.accept()
                {
                    let _ = conn.set_nonblocking(false);
                    if let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                        let _ = codec::write_message(
                            &mut conn,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Hello {
                                    version: PROTOCOL_VERSION,
                                    daemon_pid: 1,
                                    restored: false,
                                    build: thurm_proto::BUILD.into(),
                                    capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.into()],
                                }),
                            },
                        );
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            drop(held);
        });

        let info_json = serde_json::to_string(&crate::ThurmInfo {
            socket: "/remote/thurmd.sock".into(),
            ..crate::ThurmInfo::current()
        })
        .unwrap();
        let script = format!(
            concat!(
                "#!/bin/sh\n",
                "for a in \"$@\"; do\n",
                "  if [ \"$a\" = \"-G\" ]; then echo 'hostname 127.0.0.1'; echo 'proxycommand none'; exit 0; fi\n",
                "  case \"$a\" in\n",
                "    *.s:*) touch '{spec_ready}'; exec sleep 60 ;;\n",
                "  esac\n",
                "done\n",
                "for a in \"$@\"; do\n",
                "  if [ \"$a\" = \"-N\" ]; then exec sleep 60; fi\n",
                "done\n",
                "echo 'os=Linux'\n",
                "echo 'arch=x86_64'\n",
                "echo 'home=/home/me'\n",
                "echo 'thurm=/usr/bin/thurm'\n",
                "printf 'info=%s\\n' '{info_json}'\n",
                "echo 'daemon_start_rc=0'\n",
            ),
            spec_ready = spec_ready.display(),
            info_json = info_json,
        );
        let ssh = fake_ssh(&dir, &script);
        let (tx, rx) = std::sync::mpsc::channel();
        let remote = RemoteConfig {
            name: name.clone(),
            host: "me@fake".into(),
            enabled: true,
            ..Default::default()
        };
        let sup = Supervisor::start_in_dir(remote, Some(ssh), dir.clone(), move |s| {
            let _ = tx.send(s.clone());
        });

        let s1 = wait_phase(&rx, Phase::Connected, Duration::from_secs(5))
            .expect("initial tunnel should connect");
        let pid1 = s1.tunnel_pid.expect("pid 1");

        // Blackhole old tunnel; speculative wake replacement must swap onto a new tunnel well
        // before SSH_PROBE_TIMEOUT (3s) expires.
        old_blackhole.store(true, Ordering::Release);
        while rx.try_recv().is_ok() {}
        let t0 = Instant::now();
        sup.reset();
        let _reconn = wait_phase(&rx, Phase::Reconnecting, Duration::from_secs(2))
            .expect("expected Reconnecting emit on speculative swap");
        let s2 = wait_phase(&rx, Phase::Connected, Duration::from_secs(2))
            .expect("expected Connected emit on speculative swap");
        let elapsed = t0.elapsed();

        stop_srv.store(true, Ordering::Release);
        drop(sup);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);

        assert_ne!(s2.tunnel_pid, Some(pid1));
        assert!(
            elapsed < Duration::from_millis(1500),
            "speculative wake replacement did not beat SSH_PROBE_TIMEOUT: {elapsed:?}"
        );
    }

    #[test]
    fn resolve_addrs_cancellable_fast_paths_ip_and_honors_stop() {
        let stop = AtomicBool::new(false);
        let ep_v4 = DirectSshEndpoint {
            hostname: "127.0.0.1".into(),
            port: 2222,
            family: AddrFamily::Any,
        };
        let addrs = resolve_addrs_cancellable(&ep_v4, Duration::from_millis(200), &stop);
        assert_eq!(addrs.len(), 1);
        assert_eq!(addrs[0].port(), 2222);

        let ep_mismatch = DirectSshEndpoint {
            hostname: "127.0.0.1".into(),
            port: 2222,
            family: AddrFamily::V6Only,
        };
        assert!(resolve_addrs_cancellable(&ep_mismatch, Duration::from_millis(200), &stop).is_empty());

        stop.store(true, Ordering::Release);
        assert!(resolve_addrs_cancellable(&ep_v4, Duration::from_millis(200), &stop).is_empty());
    }

    #[test]
    fn ssh_front_relay_reuses_preopened_stream_and_restores_direct_socket() {
        let dir = scratch("frontrelay");
        let local = dir.join("box.sock");
        let ln = UnixListener::bind(&local).unwrap();
        let accepts = Arc::new(AtomicU64::new(0));
        let accepts_bg = accepts.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        ln.set_nonblocking(true).unwrap();
        let srv = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match ln.accept() {
                    Ok((mut conn, _)) => {
                        let _ = conn.set_nonblocking(false);
                        accepts_bg.fetch_add(1, Ordering::SeqCst);
                        std::thread::spawn(move || {
                            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                                let result = match env.request {
                                    Request::Hello { .. } => Ok(Response::Hello {
                                        version: PROTOCOL_VERSION,
                                        daemon_pid: 1,
                                        restored: false,
                                        build: thurm_proto::BUILD.into(),
                                        capabilities: vec![
                                            thurm_proto::CAP_ACTIVE_SIZE.into(),
                                            thurm_proto::CAP_DAEMON_ID.into(),
                                        ],
                                    }),
                                    Request::DaemonId => Ok(Response::Text("front-id".into())),
                                    _ => Ok(Response::Ok),
                                };
                                if codec::write_message(
                                    &mut conn,
                                    &ServerMessage::Response { id: env.id, result },
                                )
                                .is_err()
                                {
                                    break;
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        let stream = UnixStream::connect(&local).unwrap();
        let cancel = AtomicBool::new(false);
        let (pre, hello) =
            hello_stream_cancellable_reusable(stream, Duration::from_secs(2), true, &cancel)
                .unwrap();
        let pre = pre.expect("pipelined Hello+DaemonId on modern daemon must be reusable");
        assert_eq!(hello.daemon_id.as_deref(), Some("front-id"));
        assert_eq!(accepts.load(Ordering::SeqCst), 1);

        let relay = SshFrontRelay::install(&local, &local, pre).expect("install front relay");
        // First client reuses the preopened backend stream (accepts stays 1) and restores direct socket.
        let (v1, _) = ping(&local, Duration::from_secs(2)).unwrap();
        assert_eq!(v1, PROTOCOL_VERSION);
        assert_eq!(accepts.load(Ordering::SeqCst), 1);

        // Second client connects directly to the restored backend listener (accepts becomes 2).
        let (v2, _) = ping(&local, Duration::from_secs(2)).unwrap();
        assert_eq!(v2, PROTOCOL_VERSION);
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
        assert!(!local.with_extension("b").exists());

        stop.store(true, Ordering::Release);
        drop(relay);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verified_effective_config_caches_and_invalidates_on_file_edit() {
        let dir = scratch("effcache");
        let calls = dir.join("calls");
        let script = format!(
            concat!(
                "#!/bin/sh\n",
                "echo 1 >> '{calls}'\n",
                "if grep -q 'RemoteForward' \"$2\" 2>/dev/null; then\n",
                "  echo 'remoteforward 2222 [localhost]:22'\n",
                "else\n",
                "  echo 'hostname 127.0.0.1'\n",
                "fi\n",
            ),
            calls = calls.display(),
        );
        let ssh = fake_ssh(&dir, &script);
        let remote = RemoteConfig {
            name: "ec".into(),
            host: "me@fake".into(),
            enabled: false,
            ..Default::default()
        };
        let inner = Inner {
            remote: Mutex::new(remote.clone()),
            ssh: Mutex::new(Some(ssh.clone())),
            wireguard: Mutex::new(None),
            status: Mutex::new(Status::new(&remote)),
            wake: Mutex::new(WakeState::default()),
            cached_remote_socket: Mutex::new(None),
            cached_direct_endpoint: Mutex::new(None),
            cached_effective_config: Mutex::new(None),
            last_hello_ms: AtomicU64::new(0),
            reconfigured: AtomicBool::new(false),
            settings: AtomicU64::new(0),
            connecting: Mutex::new(None),
            cond: Condvar::new(),
            stop: AtomicBool::new(false),
            listener: Box::new(|_| {}),
            write_state: false,
            remote_dir: Some(dir.clone()),
            iroh_override: None,
        };
        let cancel = AtomicBool::new(false);
        let eff1 = inner.verified_effective_config(&ssh, 0, &cancel).unwrap();
        assert!(eff1.contains("hostname 127.0.0.1"));
        let eff2 = inner.verified_effective_config(&ssh, 0, &cancel).unwrap();
        assert_eq!(eff1, eff2);
        let count = std::fs::read_to_string(&calls).unwrap().lines().count();
        assert_eq!(count, 1, "second call within TTL should reuse cached ssh -G");

        // Editing the ssh config file must invalidate the cache immediately and refuse RemoteForward.
        std::fs::write(&ssh.config, "RemoteForward 2222 localhost:22\n").unwrap();
        let err = inner.verified_effective_config(&ssh, 0, &cancel).unwrap_err();
        assert!(matches!(err, Failure::Attention(_)), "{err:?}");
        let count_after = std::fs::read_to_string(&calls).unwrap().lines().count();
        assert_eq!(count_after, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn run_in_sigpipe_default_child(fn_name: &str, body: impl FnOnce()) {
        const SENTINEL: &str = "THURM_SIGPIPE_CHILD";
        if std::env::var_os(SENTINEL).as_deref() != Some(std::ffi::OsStr::new("1")) {
            use std::os::unix::process::ExitStatusExt;
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::{fn_name}",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = std::process::Command::new(exe)
                .args(["--exact", &test_name, "--nocapture"])
                .env(SENTINEL, "1")
                .output()
                .expect("run SIGPIPE subprocess test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{fn_name} failed under SIG_DFL (status={:?}, signal={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status,
                output.status.signal()
            );
            return;
        }
        unsafe {
            assert_ne!(
                libc::signal(libc::SIGPIPE, libc::SIG_DFL),
                libc::SIG_ERR,
                "reset SIGPIPE to SIG_DFL"
            );
        }
        body();
    }

    #[test]
    fn ssh_front_relay_restore_and_drop_survive_sigpipe_default() {
        run_in_sigpipe_default_child(
            "ssh_front_relay_restore_and_drop_survive_sigpipe_default",
            || {
                let dir = scratch("frontsig");
                let local = dir.join("box.sock");
                let ln = UnixListener::bind(&local).unwrap();
                let stop = Arc::new(AtomicBool::new(false));
                let stop_bg = stop.clone();
                ln.set_nonblocking(true).unwrap();
                let srv = std::thread::spawn(move || {
                    while !stop_bg.load(Ordering::Acquire) {
                        match ln.accept() {
                            Ok((mut conn, _)) => {
                                let _ = conn.set_nonblocking(false);
                                std::thread::spawn(move || {
                                    while let Ok(Some(env)) =
                                        codec::read_message::<_, Envelope>(&mut conn)
                                    {
                                        let result = match env.request {
                                            Request::Hello { .. } => Ok(Response::Hello {
                                                version: PROTOCOL_VERSION,
                                                daemon_pid: 1,
                                                restored: false,
                                                build: thurm_proto::BUILD.into(),
                                                capabilities: vec![
                                                    thurm_proto::CAP_ACTIVE_SIZE.into(),
                                                    thurm_proto::CAP_DAEMON_ID.into(),
                                                ],
                                            }),
                                            Request::DaemonId => {
                                                Ok(Response::Text("front-sig".into()))
                                            }
                                            _ => Ok(Response::Ok),
                                        };
                                        if codec::write_message(
                                            &mut conn,
                                            &ServerMessage::Response { id: env.id, result },
                                        )
                                        .is_err()
                                        {
                                            break;
                                        }
                                    }
                                });
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                            Err(_) => break,
                        }
                    }
                });

                let cancel = AtomicBool::new(false);
                let make_pre = || {
                    let stream = UnixStream::connect(&local).unwrap();
                    let (pre, _) = hello_stream_cancellable_reusable(
                        stream,
                        Duration::from_secs(2),
                        true,
                        &cancel,
                    )
                    .unwrap();
                    pre.expect("reusable preopened stream")
                };

                // 1. After the first client connects, `thurm-ssh-front` exits and closes `wake_r`.
                // Both `restore_direct()` and `Drop` must survive under `SIGPIPE = SIG_DFL`.
                let mut relay =
                    SshFrontRelay::install(&local, &local, make_pre()).expect("install relay");
                let (v1, _) = ping(&local, Duration::from_secs(2)).unwrap();
                assert_eq!(v1, PROTOCOL_VERSION);
                let deadline = Instant::now() + Duration::from_secs(2);
                while !relay.thread.as_ref().is_some_and(|t| t.is_finished()) {
                    assert!(Instant::now() < deadline, "thurm-ssh-front did not exit");
                    std::thread::sleep(Duration::from_millis(2));
                }
                relay.restore_direct();
                drop(relay);

                // 2. Dropping `SshFrontRelay` directly without `restore_direct()` must also survive.
                let relay2 =
                    SshFrontRelay::install(&local, &local, make_pre()).expect("install relay 2");
                let (v2, _) = ping(&local, Duration::from_secs(2)).unwrap();
                assert_eq!(v2, PROTOCOL_VERSION);
                let deadline = Instant::now() + Duration::from_secs(2);
                while !relay2.thread.as_ref().is_some_and(|t| t.is_finished()) {
                    assert!(Instant::now() < deadline, "thurm-ssh-front 2 did not exit");
                    std::thread::sleep(Duration::from_millis(2));
                }
                drop(relay2);

                stop.store(true, Ordering::Release);
                let _ = srv.join();
                let _ = std::fs::remove_dir_all(&dir);
            },
        );
    }

    #[test]
    fn tunnel_stderr_eof_after_drop_survives_sigpipe_default() {
        run_in_sigpipe_default_child(
            "tunnel_stderr_eof_after_drop_survives_sigpipe_default",
            || {
                let dir = scratch("stderreof");
                let gate = dir.join("release");
                let ssh = fake_ssh(
                    &dir,
                    &format!(
                        "#!/bin/sh\nwhile [ ! -e '{}' ]; do sleep 0.01; done\n",
                        gate.display()
                    ),
                );
                let remote = RemoteConfig {
                    name: "eof".into(),
                    host: "me@fake".into(),
                    enabled: false,
                    ..Default::default()
                };
                let inner = Arc::new(Inner {
                    remote: Mutex::new(remote.clone()),
                    ssh: Mutex::new(Some(ssh.clone())),
                    wireguard: Mutex::new(None),
                    status: Mutex::new(Status::new(&remote)),
                    wake: Mutex::new(WakeState::default()),
                    cached_remote_socket: Mutex::new(None),
                    cached_direct_endpoint: Mutex::new(None),
                    cached_effective_config: Mutex::new(None),
                    last_hello_ms: AtomicU64::new(0),
                    reconfigured: AtomicBool::new(false),
                    settings: AtomicU64::new(0),
                    connecting: Mutex::new(None),
                    cond: Condvar::new(),
                    stop: AtomicBool::new(false),
                    listener: Box::new(|_| {}),
                    write_state: false,
                    remote_dir: Some(dir.clone()),
                    iroh_override: None,
                });
                let mut tunnel = inner
                    .spawn_ssh_tunnel(
                        &ssh,
                        &dir.join("t.sock"),
                        "/tmp/remote.sock",
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
                let stderr_eof = tunnel.stderr_eof.clone();
                // Close the read end before releasing the child so the stderr thread always
                // observes EOF after `eof_r` is closed.
                let eof_r = tunnel.eof_r.take().expect("eof_r present");
                drop(eof_r);
                std::fs::write(&gate, b"1").unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !stderr_eof.load(Ordering::Acquire) {
                    assert!(Instant::now() < deadline, "stderr_eof was never set");
                    std::thread::sleep(Duration::from_millis(5));
                }
                drop(tunnel);
                let _ = std::fs::remove_dir_all(&dir);
            },
        );
    }

    #[test]
    fn relay_drop_after_accept_thread_exits_survives_sigpipe_default() {
        run_in_sigpipe_default_child(
            "relay_drop_after_accept_thread_exits_survives_sigpipe_default",
            || {
                let dir = scratch("relaysig");
                let local = dir.join("l.sock");
                let target = thurm_config::parse_remote_tailnet("ws://127.0.0.1:1").unwrap();
                let mut relay = Relay::start(
                    UnixListener::bind(&local).unwrap(),
                    target,
                    dir.join("d.sock"),
                    "sigpipe",
                )
                .unwrap();
                // Force the accept thread to exit and drop `wake_r` before `Relay::drop` runs.
                relay.shared.stop.store(true, Ordering::Release);
                let _ = UnixStream::connect(&local);
                relay.thread.take().unwrap().join().unwrap();
                drop(relay);
                let _ = std::fs::remove_dir_all(&dir);
            },
        );
    }
}
