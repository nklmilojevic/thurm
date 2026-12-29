//! A host without Thurm, for the iOS app: a small daemon inside the app that speaks the daemon
//! protocol over one end of a socket pair (the other goes to
//! `thurm_client::Client::from_stream`), so the app shows its shells like any host's panes.
//!
//! Each pane is a shell on the host: on an ssh channel ([`thurm_ssh::Shell`]), or in a mosh
//! session ([`thurm_mosh::MoshSession`]) started over ssh, which survives the phone changing
//! networks and the app being suspended. Like `thurmd`, it keeps every pane's terminal: that
//! answers the host's terminal queries (ssh), is what a subscribing app replays (`Attach`), and
//! gives the screens a mosh diff starts from.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use thurm_mosh::bootstrap::{self, BootstrapError};
use thurm_mosh::{MoshEvent, MoshSession, Status};
use thurm_proto::{
    CAP_ACTIVE_SIZE, CAP_IDEMPOTENCY, CAP_PANE_UID, CreatePane, Envelope, Event, LAYOUT_NO_WINDOW,
    PaneId, PaneIdentity, PaneInfo, PaneSize, ProgramMatch, Request, Response, ServerMessage,
    codec, validate_idempotency_key,
};
pub use thurm_ssh::{
    AuthCallback, AuthOptions, CancelToken, DirectAuth, HostKeyProbe, PromptItem, PromptKind,
    PromptOutcome, PromptRequest, SecretBytes, SecretString,
};
use thurm_ssh::{
    DeviceKey, Session, SessionError, Shell, ShellEvent, Target,
    resolve_direct_private_key_with_cancel,
};
use thurm_term::{EngineConfig, TermEvent, Terminal};

/// A host as the app saved it.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct DirectTarget {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Trusted host keys, as `SHA256:<base64>` fingerprints; empty until the user trusts one.
    #[serde(default)]
    pub host_keys: Vec<String>,
    #[serde(default)]
    pub mode: Mode,
    /// `mosh-server`'s path on the host, when the login shell's PATH misses it.
    #[serde(default)]
    pub mosh_server: Option<String>,
    /// The UDP port or range (`60000:61000`) for mosh, when a firewall needs it.
    #[serde(default)]
    pub mosh_ports: Option<String>,
    /// Allow Tailscale SSH keyless (`none`) and interactive `https://` check-URL approval.
    #[serde(default)]
    pub allow_tailscale_ssh: bool,
    /// Optional SSH transport compression override (`None` / `Some(true)` enables delayed zlib;
    /// `Some(false)` disables SSH transport compression).
    #[serde(default)]
    pub ssh_compression: Option<bool>,
    /// Optional in-app userspace WireGuard tunnel configuration carrying SSH and Mosh traffic.
    /// When set, all TCP (SSH) and UDP (Mosh) dials go strictly through `WgTunnel`
    /// (`WgTunnel::connect_tcp` / `WgTunnel::connect_udp`) and OS DNS / raw OS UDP are disabled
    /// so traffic never leaks outside the WireGuard tunnel.
    #[serde(default)]
    pub wireguard: Option<thurm_remote::wireguard::WireGuardSpec>,
}

/// How new shells reach the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// mosh, or ssh when mosh can't start there.
    #[default]
    Mosh,
    MoshOnly,
    Ssh,
}

/// Why connecting failed.
#[derive(Debug)]
pub enum DirectError {
    /// The host showed this key and none is trusted yet: ask the user.
    UnknownHostKey(String),
    /// The host showed this key, not a trusted one.
    HostKeyChanged(String),
    /// The host only presented unsupported host key algorithms (e.g. RSA).
    UnsupportedHostKey(String),
    /// The host presented an OpenSSH host certificate, which is not supported.
    UnsupportedHostCertificate,
    /// The host does not accept the device's key.
    KeyRejected,
    /// The host rejected the supplied password.
    PasswordRejected,
    /// The host rejected the imported private key.
    ImportedKeyRejected,
    /// An encrypted imported private key requires a passphrase.
    PassphraseRequired,
    /// The supplied passphrase failed to decrypt the imported private key.
    BadPassphrase,
    /// The imported private key uses an unsupported algorithm (e.g. RSA).
    UnsupportedKey(String),
    /// The imported private key is malformed.
    InvalidKey(String),
    /// The local SSH agent socket failed safety checks.
    UnsafeAgentSocket(String),
    /// The local SSH agent socket could not be reached or read.
    AgentUnavailable(String),
    /// Tailscale SSH check mode requires interactive browser approval at this `https://` URL.
    TailscaleCheckRequired(String),
    /// Authentication was cancelled before completing.
    AuthCancelled,
    /// Authentication failed (password / interactive / non-key auth).
    AuthFailed(String),
    Failed(String),
}

impl std::fmt::Display for DirectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DirectError::UnknownHostKey(k) => write!(f, "the host's key {k} is not trusted yet"),
            DirectError::HostKeyChanged(k) => {
                write!(
                    f,
                    "the host's key changed to {k}; it may have been reinstalled"
                )
            }
            DirectError::UnsupportedHostKey(m) => f.write_str(m),
            DirectError::UnsupportedHostCertificate => f.write_str(
                "the host presented an OpenSSH host certificate, which is not supported",
            ),
            DirectError::KeyRejected => f.write_str(
                "the host did not accept this device's key; add it to ~/.ssh/authorized_keys there",
            ),
            DirectError::PasswordRejected => f.write_str("the host rejected the password"),
            DirectError::ImportedKeyRejected => {
                f.write_str("the host rejected the imported private key")
            }
            DirectError::PassphraseRequired => {
                f.write_str("private key is encrypted and requires a passphrase")
            }
            DirectError::BadPassphrase => f.write_str("incorrect private key passphrase"),
            DirectError::UnsupportedKey(m)
            | DirectError::InvalidKey(m)
            | DirectError::UnsafeAgentSocket(m)
            | DirectError::AgentUnavailable(m) => f.write_str(m),
            DirectError::TailscaleCheckRequired(url) => {
                write!(f, "tailscale ssh approval required: {url}")
            }
            DirectError::AuthCancelled => f.write_str("authentication cancelled"),
            DirectError::AuthFailed(m) | DirectError::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for DirectError {}

impl From<SessionError> for DirectError {
    fn from(e: SessionError) -> Self {
        match e {
            SessionError::UnknownHostKey(k) => DirectError::UnknownHostKey(k),
            SessionError::HostKeyChanged(k) => DirectError::HostKeyChanged(k),
            SessionError::UnsupportedHostKey(m) => DirectError::UnsupportedHostKey(m),
            SessionError::UnsupportedHostCertificate => DirectError::UnsupportedHostCertificate,
            SessionError::KeyRejected => DirectError::KeyRejected,
            SessionError::PasswordRejected => DirectError::PasswordRejected,
            SessionError::ImportedKeyRejected => DirectError::ImportedKeyRejected,
            SessionError::PassphraseRequired => DirectError::PassphraseRequired,
            SessionError::BadPassphrase => DirectError::BadPassphrase,
            SessionError::UnsupportedKey(m) => DirectError::UnsupportedKey(m),
            SessionError::InvalidKey(m) => DirectError::InvalidKey(m),
            SessionError::UnsafeAgentSocket(m) => DirectError::UnsafeAgentSocket(m),
            SessionError::AgentUnavailable(m) => DirectError::AgentUnavailable(m),
            SessionError::TailscaleCheckRequired(url) => DirectError::TailscaleCheckRequired(url),
            SessionError::AuthCancelled => DirectError::AuthCancelled,
            SessionError::AuthFailed(m) => DirectError::AuthFailed(m),
            SessionError::Ssh(e) => DirectError::Failed(e.to_string()),
        }
    }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const EXEC_TIMEOUT: Duration = Duration::from_secs(20);
/// Happy Eyeballs stagger between resolved addresses when dialing multiple candidates.
const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);
/// How long the other dials of a race may still win after one got a host-key or key-rejected
/// answer, before that answer is shown.
const FATAL_GRACE: Duration = Duration::from_secs(1);
/// Deadline for a single background DNS lookup triggered by `Direct::wake`.
const WAKE_DNS_TIMEOUT: Duration = Duration::from_secs(5);
/// Hard cap on concurrent blocking OS DNS lookups per `Direct` instance so repeated mobile wakes
/// during a DNS blackout cannot accumulate unbounded threads, while still letting a newer
/// network's wake bypass a stalled lookup from the previous network.
const MAX_WAKE_DNS_IN_FLIGHT: usize = 4;
/// How long ending the server waits for shells still starting (an ssh connection and a mosh
/// bootstrap, each with its own timeout).
const CREATING_TIMEOUT: Duration = Duration::from_secs(60);
/// Tests widen the moment between a shell starting and its pane having it (its first output
/// can come in it).
#[cfg(test)]
static SSH_START_DELAY_MS: AtomicU64 = AtomicU64::new(0);
/// Test hook: pause after `connect()` returns inside `Inner::session()` so `shutdown()` can race.
#[cfg(test)]
static RECONNECT_DELAY_MS: AtomicU64 = AtomicU64::new(0);

/// How long a new mosh session has to hear from its server over UDP (several startup probes)
/// before the pane gives up on mosh: a firewall dropping UDP looks like nothing at all.
const MOSH_ANSWER: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(10)
};

/// A served host. Dropping it cancels any in-flight reconnect/DNS work and closes the
/// internal server socket so the server ends its shells and releases the device key promptly.
pub struct Direct {
    inner: Arc<Inner>,
}

impl Drop for Direct {
    fn drop(&mut self) {
        self.inner.cancel();
    }
}

type WakeResolver =
    dyn Fn(&str, u16) -> Result<Vec<SocketAddr>, DirectError> + Send + Sync + 'static;

enum WakeAction {
    Dns {
        resolve: Arc<WakeResolver>,
        timeout: Duration,
    },
    WgRebind {
        tunnel: Arc<thurm_wg::WgTunnel>,
        timeout: Duration,
    },
    WgReconnect {
        spec: thurm_remote::wireguard::WireGuardSpec,
        old_tunnel: Option<Arc<thurm_wg::WgTunnel>>,
        timeout: Duration,
    },
}

fn spawn_wake_action_locked(
    dns: &mut WakeDnsState,
    inner: &Arc<Inner>,
    my_gen: u64,
    action: WakeAction,
) -> Option<tokio::task::JoinHandle<()>> {
    let Some(rt) = inner.mosh_rt.lock().as_ref().map(|r| r.handle().clone()) else {
        dns.in_flight = dns.in_flight.saturating_sub(1);
        return None;
    };
    if let Some(prev) = dns.active_task.take() {
        prev.abort();
    }

    struct SlotGuard(Arc<Inner>);
    impl Drop for SlotGuard {
        fn drop(&mut self) {
            let mut dns = self.0.wake_dns.lock();
            dns.in_flight = dns.in_flight.saturating_sub(1);
            if self.0.closed.load(Ordering::SeqCst) {
                dns.pending_action = None;
                return;
            }
            if dns.latest_gen > dns.started_gen
                && dns.in_flight < MAX_WAKE_DNS_IN_FLIGHT
                && let Some(next_action) = dns.pending_action.take()
            {
                dns.in_flight += 1;
                let next_gen = dns.latest_gen;
                dns.started_gen = next_gen;
                let _ = spawn_wake_action_locked(&mut dns, &self.0, next_gen, next_action);
            }
        }
    }

    let handle = match action {
        WakeAction::Dns { resolve, timeout } => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let blocking_inner = Arc::clone(inner);
            rt.spawn_blocking(move || {
                let _slot = SlotGuard(Arc::clone(&blocking_inner));
                if blocking_inner.closed.load(Ordering::SeqCst) {
                    return;
                }
                let res = resolve(&blocking_inner.target.host, blocking_inner.target.port);
                let _ = tx.send(res);
            });
            let waiter_inner = Arc::clone(inner);
            rt.spawn(async move {
                if let Ok(Ok(Ok(addrs))) = tokio::time::timeout(timeout, rx).await {
                    let current = {
                        let mut dns = waiter_inner.wake_dns.lock();
                        if dns.latest_gen == my_gen {
                            dns.active_task = None;
                            true
                        } else {
                            false
                        }
                    };
                    if current && !waiter_inner.closed.load(Ordering::SeqCst) {
                        let panes: Vec<_> = waiter_inner.panes.lock().values().cloned().collect();
                        for pane in panes {
                            if let Backend::Mosh { session, .. } = &pane.lock().backend {
                                let actual_ip = session.peer_ip();
                                if let Some(ip) =
                                    pick_wake_ip(actual_ip, &addrs).filter(|&ip| ip != actual_ip)
                                {
                                    // A newer wake (the network changed again) may have registered
                                    // since this lookup was judged current; its address wins. The
                                    // generation is rechecked and the nonblocking retarget queued
                                    // under `wake_dns`, which `wake_with` holds to register a
                                    // generation, so the two cannot interleave. Lock order: pane,
                                    // then `wake_dns`.
                                    let dns = waiter_inner.wake_dns.lock();
                                    if dns.latest_gen != my_gen
                                        || waiter_inner.closed.load(Ordering::SeqCst)
                                    {
                                        return;
                                    }
                                    session.wake_at(ip);
                                }
                            }
                        }
                    }
                } else {
                    let mut dns = waiter_inner.wake_dns.lock();
                    if dns.latest_gen == my_gen {
                        dns.active_task = None;
                    }
                }
            })
        }
        WakeAction::WgRebind { tunnel, timeout } => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let blocking_inner = Arc::clone(inner);
            rt.spawn_blocking(move || {
                let _slot = SlotGuard(Arc::clone(&blocking_inner));
                if blocking_inner.closed.load(Ordering::SeqCst) {
                    return;
                }
                let res = tunnel.rebind();
                let _ = tx.send(res);
            });
            let waiter_inner = Arc::clone(inner);
            rt.spawn(async move {
                if let Ok(Ok(Ok(()))) = tokio::time::timeout(timeout, rx).await {
                    let current = {
                        let mut dns = waiter_inner.wake_dns.lock();
                        if dns.latest_gen == my_gen {
                            dns.active_task = None;
                            true
                        } else {
                            false
                        }
                    };
                    if current && !waiter_inner.closed.load(Ordering::SeqCst) {
                        let panes: Vec<_> = waiter_inner.panes.lock().values().cloned().collect();
                        for pane in panes {
                            if let Backend::Mosh { session, .. } = &pane.lock().backend {
                                let dns = waiter_inner.wake_dns.lock();
                                if dns.latest_gen != my_gen
                                    || waiter_inner.closed.load(Ordering::SeqCst)
                                {
                                    return;
                                }
                                session.wake();
                            }
                        }
                    }
                } else {
                    let mut dns = waiter_inner.wake_dns.lock();
                    if dns.latest_gen == my_gen {
                        dns.active_task = None;
                    }
                }
            })
        }
        WakeAction::WgReconnect {
            spec,
            old_tunnel,
            timeout,
        } => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let blocking_inner = Arc::clone(inner);
            rt.spawn_blocking(move || {
                let _slot = SlotGuard(Arc::clone(&blocking_inner));
                if blocking_inner.closed.load(Ordering::SeqCst) {
                    return;
                }
                let res = spec.resolve().map_err(DirectError::Failed).and_then(|cfg| {
                    let key = spec.pool_key(&cfg);
                    if let Some(old) = old_tunnel.as_ref() {
                        thurm_remote::wireguard::WgPool::shared().invalidate_if_same(&key, old);
                    }
                    thurm_remote::wireguard::WgPool::shared()
                        .get_or_connect(&key, cfg)
                        .map_err(|e| DirectError::Failed(e.to_string()))
                });
                let _ = tx.send(res);
            });
            let waiter_inner = Arc::clone(inner);
            rt.spawn(async move {
                if let Ok(Ok(Ok(new_tunnel))) = tokio::time::timeout(timeout, rx).await {
                    let current = {
                        let mut dns = waiter_inner.wake_dns.lock();
                        if dns.latest_gen == my_gen && !waiter_inner.closed.load(Ordering::SeqCst) {
                            dns.active_task = None;
                            *waiter_inner.wg_tunnel.lock() = Some(Arc::clone(&new_tunnel));
                            true
                        } else {
                            false
                        }
                    };
                    if current {
                        let panes: Vec<_> = waiter_inner.panes.lock().values().cloned().collect();
                        for pane in panes {
                            if let Backend::Mosh { session, .. } = &pane.lock().backend {
                                let dns = waiter_inner.wake_dns.lock();
                                if dns.latest_gen != my_gen
                                    || waiter_inner.closed.load(Ordering::SeqCst)
                                {
                                    return;
                                }
                                session.wake_wg(Arc::clone(&new_tunnel));
                            }
                        }
                    }
                } else {
                    let mut dns = waiter_inner.wake_dns.lock();
                    if dns.latest_gen == my_gen {
                        dns.active_task = None;
                    }
                }
            })
        }
    };
    dns.active_task = Some(handle.abort_handle());
    Some(handle)
}

impl Direct {
    /// Cancels in-flight work, closes the internal socket, and waits up to `timeout` (shared
    /// across creating-pane settle, remote `kill`, SSH disconnect, and Mosh close flush) so
    /// teardown is bounded for callers like `@MainActor` exit paths.
    pub fn shutdown_and_wait(&self, timeout: Duration) {
        let deadline = Instant::now().checked_add(timeout).unwrap_or_else(Instant::now);
        {
            let mut dl = self.inner.shutdown_deadline.lock();
            *dl = Some(match *dl {
                Some(existing) => existing.min(deadline),
                None => deadline,
            });
        }
        self.inner.cancel();
        self.inner.created.notify_all();
        if self.inner.has_server_thread.load(Ordering::Acquire) {
            let mut done = self.inner.shutdown_done.lock();
            while !*done {
                if Instant::now() >= deadline {
                    break;
                }
                if self.inner.shutdown_cv.wait_until(&mut done, deadline).timed_out() {
                    break;
                }
            }
        } else {
            self.inner.shutdown();
        }
        if let Some(rt) = self.inner.mosh_rt.lock().take() {
            while rt.metrics().num_alive_tasks() > 0 && Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(rem.min(Duration::from_millis(20)));
            }
            rt.shutdown_background();
        }
    }

    /// Every mosh session moves to a new socket at once (the network changed, or the app came
    /// back from the background). Existing sessions wake immediately so a stalled or failing DNS
    /// lookup never delays UDP recovery; for hostnames, a deadline-bounded, generation-gated
    /// lookup runs on the background runtime so a newer network's wake supersedes a previous
    /// network's stalled lookup without waiting, while concurrency remains strictly bounded.
    /// For WireGuard connections, OS DNS for `target.host` is never performed; instead `WgTunnel`
    /// rebinds or reconnects off the 1-worker runtime and retargets mosh sessions over the tunnel.
    pub fn wake(&self) {
        let _ = self.wake_with(Arc::new(resolve_addrs), WAKE_DNS_TIMEOUT);
    }

    fn wake_with(
        &self,
        resolve: Arc<WakeResolver>,
        timeout: Duration,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if self.inner.fd_backed || self.inner.closed.load(Ordering::SeqCst) {
            return None;
        }
        if self.inner.has_wireguard() {
            let action = if self.inner.wg_explicit {
                self.inner
                    .wg_tunnel
                    .lock()
                    .clone()
                    .map(|tunnel| WakeAction::WgRebind { tunnel, timeout })
            } else {
                let old_tunnel = self.inner.wg_tunnel.lock().clone();
                self.inner
                    .target
                    .wireguard
                    .clone()
                    .map(|spec| WakeAction::WgReconnect {
                        spec,
                        old_tunnel,
                        timeout,
                    })
            };
            let my_gen = action.is_some().then(|| {
                let mut dns = self.inner.wake_dns.lock();
                dns.latest_gen = dns.latest_gen.saturating_add(1);
                dns.latest_gen
            });
            let panes: Vec<_> = self.inner.panes.lock().values().cloned().collect();
            for pane in panes {
                if let Backend::Mosh { session, .. } = &pane.lock().backend {
                    session.wake();
                }
            }
            let (my_gen, action) = (my_gen?, action?);
            let mut dns = self.inner.wake_dns.lock();
            if dns.latest_gen != my_gen || self.inner.closed.load(Ordering::SeqCst) {
                return None;
            }
            if dns.in_flight < MAX_WAKE_DNS_IN_FLIGHT {
                dns.in_flight += 1;
                dns.started_gen = my_gen;
                dns.pending_action = None;
                return spawn_wake_action_locked(&mut dns, &self.inner, my_gen, action);
            } else {
                if let Some(prev) = dns.active_task.take() {
                    prev.abort();
                }
                dns.pending_action = Some(action);
                return None;
            }
        }
        let hostname = self.inner.target.host.parse::<IpAddr>().is_err()
            && !self.inner.closed.load(Ordering::SeqCst);
        // Register this wake's generation before the immediate wakes go out, so an older
        // lookup that has not queued its retarget yet sees it is superseded and cannot point a
        // session back at the previous network's address after this wake.
        let my_gen = hostname.then(|| {
            let mut dns = self.inner.wake_dns.lock();
            dns.latest_gen = dns.latest_gen.saturating_add(1);
            dns.latest_gen
        });
        let panes: Vec<_> = self.inner.panes.lock().values().cloned().collect();
        for pane in panes {
            if let Backend::Mosh { session, .. } = &pane.lock().backend {
                session.wake();
            }
        }
        let my_gen = my_gen?;
        let mut dns = self.inner.wake_dns.lock();
        if dns.latest_gen != my_gen || self.inner.closed.load(Ordering::SeqCst) {
            // A newer wake registered meanwhile and starts (or queues) its own lookup.
            return None;
        }
        let action = WakeAction::Dns { resolve, timeout };
        if dns.in_flight < MAX_WAKE_DNS_IN_FLIGHT {
            dns.in_flight += 1;
            dns.started_gen = my_gen;
            dns.pending_action = None;
            spawn_wake_action_locked(&mut dns, &self.inner, my_gen, action)
        } else {
            if let Some(prev) = dns.active_task.take() {
                prev.abort();
            }
            dns.pending_action = Some(action);
            None
        }
    }
}

/// Probes `target`'s SSH host key during KEX without running userauth (supports Happy Eyeballs
/// and `WireGuardSpec`).
pub fn probe_host_key(
    target: &DirectTarget,
    cancel: Option<&CancelToken>,
) -> Result<HostKeyProbe, DirectError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(DirectError::AuthCancelled);
    }
    if let Some(spec) = &target.wireguard {
        let t = Target {
            host: target.host.clone(),
            port: target.port,
            user: target.user.clone(),
            host_keys: Vec::new(),
            socket: None,
            allow_tailscale_ssh: target.allow_tailscale_ssh,
            ssh_compression: target.ssh_compression,
            wireguard: Some(spec.clone()),
        };
        return Session::probe_host_key(&t, CONNECT_TIMEOUT, cancel).map_err(Into::into);
    }
    let addrs = resolve_addrs(&target.host, target.port)?;
    if addrs.is_empty() {
        return Err(DirectError::Failed(format!("{}: no address", target.host)));
    }
    if addrs.len() == 1 {
        let addr = addrs[0];
        let t = Target {
            host: addr.ip().to_string(),
            port: addr.port(),
            user: target.user.clone(),
            host_keys: Vec::new(),
            socket: None,
            allow_tailscale_ssh: target.allow_tailscale_ssh,
            ssh_compression: target.ssh_compression,
            wireguard: None,
        };
        return Session::probe_host_key_addr(addr, &t, CONNECT_TIMEOUT, cancel).map_err(Into::into);
    }
    let won = Arc::new(AtomicBool::new(false));
    let cancel_flag = Arc::new(AtomicBool::new(false));
    if let Some(tok) = cancel {
        // Poll-bridge only until dials finish; individual dials also select on CancelToken.
        if tok.is_cancelled() {
            return Err(DirectError::AuthCancelled);
        }
    }
    let gate = Arc::new(AuthGate::new_with_cancel(cancel_flag.clone()));
    let target_cloned = target.clone();
    let cancel_token = cancel.cloned();
    race_candidates_with_cancel(
        &target.host,
        &addrs,
        HAPPY_EYEBALLS_DELAY,
        won,
        gate,
        Some(cancel_flag),
        move |addr| {
            let t = Target {
                host: addr.ip().to_string(),
                port: addr.port(),
                user: target_cloned.user.clone(),
                host_keys: Vec::new(),
                socket: None,
                allow_tailscale_ssh: target_cloned.allow_tailscale_ssh,
                ssh_compression: target_cloned.ssh_compression,
                wireguard: None,
            };
            Session::probe_host_key_addr(addr, &t, CONNECT_TIMEOUT, cancel_token.as_ref())
        },
        |_| {},
    )
    .map(|(probe, _)| probe)
}

/// Connects to `target` with the device key and serves it; returns the app's end of the socket.
pub fn serve(
    target: DirectTarget,
    key: Arc<dyn DeviceKey>,
) -> Result<(UnixStream, Direct), DirectError> {
    let auth = AuthOptions {
        device_key: Some(key),
        allow_tailscale_ssh: target.allow_tailscale_ssh,
        ..Default::default()
    };
    serve_with_auth(target, auth)
}

/// Like [`serve`], with explicit [`DirectAuth`] (or [`AuthOptions`]: password,
/// `keyboard-interactive`, imported Ed25519/ECDSA key, Tailscale SSH check-URL callback,
/// cancellation token, optional device key).
pub fn serve_with_auth(
    target: DirectTarget,
    auth: impl Into<DirectAuth>,
) -> Result<(UnixStream, Direct), DirectError> {
    let mut auth = auth.into();
    if auth.base.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(DirectError::AuthCancelled);
    }
    prepare_direct_auth(&mut auth)?;
    if target.wireguard.is_some() {
        let session = connect_wg_spec_with_auth(&target, &auth, None, None)?;
        let tunnel = session.wg_tunnel().cloned();
        let ip = tunnel
            .as_ref()
            .map(|t| resolve_wg_target_ip(t, &target.host))
            .transpose()?;
        return serve_with_session(
            target,
            auth,
            session,
            ip,
            false,
            tunnel.map(|t| (t, false)),
        );
    }
    let (session, ip) = connect_with_auth(&target, &auth, None, None)?;
    serve_with_session(target, auth, session, Some(ip), false, None)
}

/// Connects to `target` strictly over an active userspace WireGuard `tunnel` and serves it.
///
/// Never dials raw OS TCP/DNS or raw OS UDP sockets: SSH runs over `WgTunnel::connect_tcp` and
/// Mosh runs over `WgTunnel::connect_udp` (falling back to SSH over `tunnel` when `Mode::Mosh`
/// receives no WG UDP response). Reconnects continue dialing through `tunnel`.
pub fn serve_wg(
    tunnel: Arc<thurm_wg::WgTunnel>,
    target: DirectTarget,
    key: Arc<dyn DeviceKey>,
) -> Result<(UnixStream, Direct), DirectError> {
    let auth = AuthOptions {
        device_key: Some(key),
        allow_tailscale_ssh: target.allow_tailscale_ssh,
        ..Default::default()
    };
    serve_wg_with_auth(tunnel, target, auth)
}

/// Like [`serve_wg`], with explicit [`DirectAuth`] (or [`AuthOptions`]).
pub fn serve_wg_with_auth(
    tunnel: Arc<thurm_wg::WgTunnel>,
    target: DirectTarget,
    auth: impl Into<DirectAuth>,
) -> Result<(UnixStream, Direct), DirectError> {
    let mut auth = auth.into();
    if auth.base.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(DirectError::AuthCancelled);
    }
    prepare_direct_auth(&mut auth)?;
    let ip = resolve_wg_target_ip(&tunnel, &target.host)?;
    let session = connect_wg_with_auth(&tunnel, &target, &auth, None)?;
    serve_with_session(
        target,
        auth,
        session,
        Some(ip),
        false,
        Some((tunnel, true)),
    )
}

/// Connects to `target` over an already-connected stream socket `fd` and serves it.
///
/// Fails closed if the stream closes rather than dialing OS TCP/DNS, rejects `Mode::MoshOnly`,
/// and routes `Mode::Mosh` directly to SSH without starting UDP mosh.
pub fn serve_fd(
    fd: OwnedFd,
    target: DirectTarget,
    key: Arc<dyn DeviceKey>,
) -> Result<(UnixStream, Direct), DirectError> {
    let auth = AuthOptions {
        device_key: Some(key),
        allow_tailscale_ssh: target.allow_tailscale_ssh,
        ..Default::default()
    };
    serve_fd_with_auth(fd, target, auth)
}

/// Like [`serve_fd`], with explicit [`DirectAuth`] (or [`AuthOptions`]).
pub fn serve_fd_with_auth(
    fd: OwnedFd,
    target: DirectTarget,
    auth: impl Into<DirectAuth>,
) -> Result<(UnixStream, Direct), DirectError> {
    let mut auth = auth.into();
    if auth.base.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(DirectError::AuthCancelled);
    }
    if target.wireguard.is_some() {
        return Err(DirectError::Failed(
            "wireguard cannot be combined with an fd connection".into(),
        ));
    }
    prepare_direct_auth(&mut auth)?;
    let ssh_target = Target {
        host: target.host.clone(),
        port: target.port,
        user: target.user.clone(),
        host_keys: target.host_keys.clone(),
        socket: None,
        allow_tailscale_ssh: target.allow_tailscale_ssh,
        ssh_compression: target.ssh_compression,
        wireguard: None,
    };
    let ssh_compression = target.ssh_compression.unwrap_or(true);
    let session = Session::connect_direct_fd_with(
        fd,
        &ssh_target,
        auth.clone(),
        CONNECT_TIMEOUT,
        ssh_compression,
    )?;
    serve_with_session(target, auth, session, None, true, None)
}

fn prepare_direct_auth(auth: &mut DirectAuth) -> Result<(), DirectError> {
    if auth.private_key.is_none()
        && let Some(pem) = auth.private_key_pem.take()
    {
        let pass = auth.key_passphrase.take();
        let pk = resolve_direct_private_key_with_cancel(
            pem.expose(),
            pass.as_ref().map(|p| p.expose().as_bytes()),
            auth.base.callback.clone(),
            auth.base.cancel.as_deref(),
            CONNECT_TIMEOUT,
        )?;
        auth.private_key = Some(pk);
    } else {
        auth.key_passphrase = None;
    }
    Ok(())
}

fn serve_with_session(
    target: DirectTarget,
    auth: DirectAuth,
    session: Session,
    ip: Option<IpAddr>,
    fd_backed: bool,
    wg: Option<(Arc<thurm_wg::WgTunnel>, bool)>,
) -> Result<(UnixStream, Direct), DirectError> {
    let (ours, theirs) = thurm_config::unix_socket_pair()
        .map_err(|e| DirectError::Failed(format!("socket pair: {e}")))?;
    let reader = theirs
        .try_clone()
        .map_err(|e| DirectError::Failed(format!("socket pair: {e}")))?;
    let (wg_tunnel, wg_explicit) = match wg {
        Some((t, explicit)) => (Some(t), explicit),
        None => (None, false),
    };
    let mosh_rt = if fd_backed {
        None
    } else {
        Some(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("thurm-mosh")
                .enable_all()
                .build()
                .map_err(|e| DirectError::Failed(format!("mosh runtime: {e}")))?,
        )
    };
    let inner = Arc::new(Inner {
        target,
        auth,
        fd_backed,
        wg_tunnel: Mutex::new(wg_tunnel),
        wg_explicit,
        session: Mutex::new(SessionSlot {
            current: Some(Arc::new(session)),
            session_id: 1,
            ip,
            connecting: false,
        }),
        next_session_id: AtomicU64::new(2),
        session_ready: Condvar::new(),
        panes: Mutex::new(HashMap::new()),
        next_pane: AtomicU64::new(1),
        pane_uid: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        creating: Mutex::new(0),
        created: Condvar::new(),
        out: Mutex::new(theirs),
        wake_dns: Mutex::new(WakeDnsState::new()),
        idempotency: DirectIdempotencyCache::new(
            DIRECT_IDEMPOTENCY_MAX_ENTRIES,
            DIRECT_IDEMPOTENCY_TTL,
        ),
        has_server_thread: AtomicBool::new(true),
        shutdown_deadline: Mutex::new(None),
        shutdown_done: Mutex::new(false),
        shutdown_cv: Condvar::new(),
        mosh_rt: Mutex::new(mosh_rt),
    });
    let server = inner.clone();
    std::thread::Builder::new()
        .name("thurm-direct".into())
        .spawn(move || server.run(reader))
        .map_err(|e| DirectError::Failed(format!("server thread: {e}")))?;
    Ok((ours, Direct { inner }))
}

/// Deduplicates resolved addresses and interleaves address families (RFC 8305 Happy Eyeballs),
/// preserving the OS's preferred family for the first entry.
fn interleave_addrs(raw: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut unique = Vec::with_capacity(raw.len());
    for a in raw {
        if !unique.contains(&a) {
            unique.push(a);
        }
    }
    let Some(&first) = unique.first() else {
        return unique;
    };
    let (mut primary, mut secondary): (Vec<SocketAddr>, Vec<SocketAddr>) = unique
        .into_iter()
        .partition(|a| a.is_ipv6() == first.is_ipv6());
    let mut out = Vec::with_capacity(primary.len() + secondary.len());
    let mut p = primary.drain(..);
    let mut s = secondary.drain(..);
    loop {
        match (p.next(), s.next()) {
            (Some(a), Some(b)) => {
                out.push(a);
                out.push(b);
            }
            (Some(a), None) => out.push(a),
            (None, Some(b)) => out.push(b),
            (None, None) => break,
        }
    }
    out
}

fn resolve_wg_target_ip(tunnel: &thurm_wg::WgTunnel, host: &str) -> Result<IpAddr, DirectError> {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let parsed = unbracketed.parse::<IpAddr>().map_err(|_| {
        DirectError::Failed(format!(
            "target host {host:?} must be an IPv4 or IPv6 literal when using WireGuard \
             (OS DNS resolution is disabled inside the tunnel to prevent DNS leaks)"
        ))
    })?;
    let ip = match parsed {
        IpAddr::V4(_) => parsed,
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(parsed),
    };
    let is_disallowed_special = match ip {
        IpAddr::V4(v4) => v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast(),
        IpAddr::V6(v6) => v6.is_unspecified() || v6.is_multicast(),
    };
    let cfg = tunnel.config();
    if is_disallowed_special || !cfg.matches_allowed_ips(ip) || !cfg.has_address_family(ip) {
        return Err(DirectError::Failed(
            thurm_wg::WgError::AddressNotAllowed(ip).to_string(),
        ));
    }
    Ok(ip)
}

fn resolve_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, DirectError> {
    let raw: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| DirectError::Failed(format!("{host}: {e}")))?
        .collect();
    Ok(interleave_addrs(raw))
}

/// Picks the best peer IP on network wake: keep `current` if still advertised, else prefer the
/// same address family (mosh-server binds the family it started on), else fall back to another
/// family (e.g. Wi-Fi IPv4 -> cellular NAT64 IPv6).
fn pick_wake_ip(current: IpAddr, addrs: &[SocketAddr]) -> Option<IpAddr> {
    if addrs.iter().any(|a| a.ip() == current) {
        return Some(current);
    }
    if let Some(same_family) = addrs.iter().find(|a| a.is_ipv4() == current.is_ipv4()) {
        return Some(same_family.ip());
    }
    addrs.first().map(SocketAddr::ip)
}

#[derive(Clone, PartialEq, Eq)]
enum AuthState {
    Idle,
    InFlight,
    Won,
    /// The local device key declined or failed to sign (e.g. user cancelled biometrics): stop
    /// sibling candidates from re-prompting and preserve the original signing error.
    SignRefused(String),
    /// No more signing in this attempt: it ended (the race returned), or the host rejected the
    /// key (another address would reject the same key, after another prompt).
    Closed,
}

/// Serializes SSH authentication across concurrent Happy Eyeballs dials from `sign()` through
/// `Session::connect_checked` completion so overlapping dials never trigger duplicate biometric
/// prompts while an earlier candidate is awaiting `USERAUTH_SUCCESS` or after signing is declined.
struct AuthGate {
    state: Mutex<AuthState>,
    cv: Condvar,
    /// Close instead of going back to Idle when the signer in flight fails.
    close_on_release: AtomicBool,
    cancel: Option<Arc<AtomicBool>>,
}

impl AuthGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(AuthState::Idle),
            cv: Condvar::new(),
            close_on_release: AtomicBool::new(false),
            cancel: None,
        }
    }

    fn new_with_cancel(cancel: Arc<AtomicBool>) -> Self {
        Self {
            state: Mutex::new(AuthState::Idle),
            cv: Condvar::new(),
            close_on_release: AtomicBool::new(false),
            cancel: Some(cancel),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::SeqCst))
    }

    /// Waits for the turn to sign. A dial whose connection was given up meanwhile (`abandoned`:
    /// its own timeout ran out) leaves instead of prompting for a connection that is gone.
    fn acquire_for_sign(&self, won: &AtomicBool, abandoned: &AtomicBool) -> Result<(), String> {
        let mut state = self.state.lock();
        loop {
            if abandoned.load(Ordering::Acquire) || self.is_cancelled() {
                return Err("cancelled".into());
            }
            match &*state {
                AuthState::Won | AuthState::Closed => return Err("cancelled".into()),
                AuthState::SignRefused(msg) => return Err(msg.clone()),
                AuthState::Idle => {
                    if won.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    *state = AuthState::InFlight;
                    return Ok(());
                }
                AuthState::InFlight => {
                    if won.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    self.cv.wait(&mut state);
                }
            }
        }
    }

    fn release_failed(&self) {
        let mut state = self.state.lock();
        if matches!(*state, AuthState::InFlight) {
            *state = if self.close_on_release.load(Ordering::Acquire) {
                AuthState::Closed
            } else {
                AuthState::Idle
            };
            // All waiters recheck: an abandoned one must not be the only one woken.
            self.cv.notify_all();
        }
    }

    /// No more signing: now if nobody signs, else once the signer in flight is done (it may
    /// still win). Waiters leave.
    fn close(&self) {
        let mut state = self.state.lock();
        self.close_on_release.store(true, Ordering::Release);
        if matches!(*state, AuthState::Idle) {
            *state = AuthState::Closed;
        }
        self.cv.notify_all();
    }

    /// Immediately closes the gate on teardown/cancellation, waking all waiting dials at once.
    fn cancel(&self) {
        let mut state = self.state.lock();
        self.close_on_release.store(true, Ordering::Release);
        if !matches!(*state, AuthState::Won) {
            *state = AuthState::Closed;
        }
        self.cv.notify_all();
    }

    /// Wakes the waiters to recheck (a dial was abandoned).
    fn nudge(&self) {
        let _state = self.state.lock();
        self.cv.notify_all();
    }

    fn signing(&self) -> bool {
        matches!(*self.state.lock(), AuthState::InFlight)
    }

    fn mark_won(&self) {
        let mut state = self.state.lock();
        *state = AuthState::Won;
        self.cv.notify_all();
    }

    fn mark_sign_refused(&self, err: String) {
        let mut state = self.state.lock();
        if matches!(*state, AuthState::Idle | AuthState::InFlight) {
            *state = AuthState::SignRefused(err);
            self.cv.notify_all();
        }
    }

    fn sign_refused(&self) -> Option<String> {
        match &*self.state.lock() {
            AuthState::SignRefused(msg) => Some(msg.clone()),
            _ => None,
        }
    }
}

/// Per-candidate dial lease over [`AuthGate`], shared by [`RacingKey`] and [`RacingCallback`]
/// so a single dial that holds the gate (e.g. after `DeviceKey` signing) never deadlocks against
/// itself when SSH authentication falls back to `on_check_url` or interactive prompts.
struct DialAuthLease {
    gate: Arc<AuthGate>,
    won: Arc<AtomicBool>,
    holding: AtomicBool,
    /// This dial's connection attempt is over: any waiting auth step must not prompt.
    abandoned: AtomicBool,
}

impl DialAuthLease {
    fn new(gate: Arc<AuthGate>, won: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            gate,
            won,
            holding: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
        })
    }

    fn acquire(&self) -> Result<(), String> {
        if self.gate.is_cancelled() {
            return Err("cancelled".into());
        }
        if !self.holding.load(Ordering::Acquire) {
            self.gate.acquire_for_sign(&self.won, &self.abandoned)?;
            self.holding.store(true, Ordering::Release);
        }
        if self.gate.is_cancelled() {
            if self.holding.swap(false, Ordering::AcqRel) {
                self.gate.release_failed();
            }
            return Err("cancelled".into());
        }
        Ok(())
    }

    fn release_sign_refused(&self, err: String) {
        if !self.abandoned.load(Ordering::Acquire) {
            self.holding.store(false, Ordering::Release);
            self.gate.mark_sign_refused(err);
        }
    }

    fn release_cancelled(&self) {
        if !self.abandoned.load(Ordering::Acquire) {
            self.holding.store(false, Ordering::Release);
            self.gate.cancel();
        }
    }

    fn finish(&self, succeeded: bool) {
        self.abandoned.store(true, Ordering::Release);
        if succeeded {
            self.holding.store(false, Ordering::Release);
            self.gate.mark_won();
        } else if self.holding.swap(false, Ordering::AcqRel) {
            self.gate.release_failed();
        } else {
            self.gate.nudge();
        }
    }
}

impl Drop for DialAuthLease {
    fn drop(&mut self) {
        if self.holding.swap(false, Ordering::AcqRel) {
            self.gate.release_failed();
        }
    }
}

/// Wraps `DeviceKey` across concurrent Happy Eyeballs dials so only one candidate authenticates
/// at a time and losing or declined dials abort before invoking `sign()`.
struct RacingKey {
    inner: Arc<dyn DeviceKey>,
    lease: Arc<DialAuthLease>,
}

impl RacingKey {
    fn new(inner: Arc<dyn DeviceKey>, lease: Arc<DialAuthLease>) -> Self {
        Self { inner, lease }
    }
}

/// Wraps `DeviceKey` for single-address connects so teardown cancels before `sign()` runs.
struct CancelKey {
    inner: Arc<dyn DeviceKey>,
    cancel: Arc<AtomicBool>,
}

impl DeviceKey for CancelKey {
    fn public_sec1(&self) -> Vec<u8> {
        self.inner.public_sec1()
    }

    fn sign(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err("cancelled".into());
        }
        self.inner.sign(data)
    }
}

impl DeviceKey for RacingKey {
    fn public_sec1(&self) -> Vec<u8> {
        self.inner.public_sec1()
    }

    fn sign(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        self.lease.acquire()?;
        match self.inner.sign(data) {
            Ok(sig) => Ok(sig),
            Err(e) => {
                // Signing refusal comes from the local device key (e.g. cancelled biometric
                // prompt), not the remote address: cancel sibling dials instead of re-prompting.
                self.lease.release_sign_refused(e.clone());
                Err(e)
            }
        }
    }
}

/// Wraps `AuthCallback` across concurrent Happy Eyeballs dials so only one candidate emits an
/// interactive check-URL notification at a time and cancelled/losing dials stay silent.
struct RacingCallback {
    inner: Arc<dyn AuthCallback>,
    lease: Arc<DialAuthLease>,
}

impl RacingCallback {
    fn new(inner: Arc<dyn AuthCallback>, lease: Arc<DialAuthLease>) -> Self {
        Self { inner, lease }
    }
}

impl AuthCallback for RacingCallback {
    fn supports_check_url(&self) -> bool {
        self.inner.supports_check_url()
    }

    fn on_check_url(&self, url: &str) {
        if !self.inner.supports_check_url() {
            return;
        }
        if self.lease.acquire().is_err() {
            return;
        }
        self.inner.on_check_url(url);
    }

    fn supports_prompt(&self) -> bool {
        self.inner.supports_prompt()
    }

    fn on_prompt(&self, request: PromptRequest) -> PromptOutcome {
        if !self.inner.supports_prompt() {
            return PromptOutcome::Unsupported;
        }
        if self.lease.acquire().is_err() {
            return PromptOutcome::Cancelled;
        }
        match self.inner.on_prompt(request) {
            PromptOutcome::Answered(answers) => PromptOutcome::Answered(answers),
            PromptOutcome::Cancelled => {
                // User cancelled the interactive prompt: stop sibling dials from re-prompting.
                self.lease.release_cancelled();
                PromptOutcome::Cancelled
            }
            PromptOutcome::Unsupported => PromptOutcome::Unsupported,
        }
    }
}

fn sign_refused_error(err: Option<SessionError>, msg: &str) -> DirectError {
    if let Some(SessionError::Ssh(s)) = err {
        let text = s.to_string();
        if text.contains(msg) {
            return DirectError::Failed(text);
        }
    }
    DirectError::Failed(format!("ssh: signing: {msg}"))
}

/// Races candidate addresses with Happy Eyeballs staggering. Prefers any winning connection. A
/// host's answer that likely holds for every address (`UnknownHostKey`, `HostKeyChanged`,
/// `KeyRejected`) gives the other dials [`FATAL_GRACE`] to win, then ends the attempt with it
/// (not after their full connect timeout); a dial signing when that runs out is waited for.
/// The local device key refusing to sign ends the attempt with the signing error. When this
/// returns, dials still running can no longer prompt.
#[allow(dead_code)]
fn race_candidates<S, F, D>(
    host: &str,
    addrs: &[SocketAddr],
    stagger: Duration,
    won: Arc<AtomicBool>,
    gate: Arc<AuthGate>,
    dial: F,
    disconnect: D,
) -> Result<(S, IpAddr), DirectError>
where
    S: Send + 'static,
    F: Fn(SocketAddr) -> Result<S, SessionError> + Send + Sync + 'static,
    D: Fn(S) + Send + Sync + 'static,
{
    race_candidates_with_cancel(host, addrs, stagger, won, gate, None, dial, disconnect)
}

#[allow(clippy::too_many_arguments)]
fn race_candidates_with_cancel<S, F, D>(
    host: &str,
    addrs: &[SocketAddr],
    stagger: Duration,
    won: Arc<AtomicBool>,
    gate: Arc<AuthGate>,
    cancel: Option<Arc<AtomicBool>>,
    dial: F,
    disconnect: D,
) -> Result<(S, IpAddr), DirectError>
where
    S: Send + 'static,
    F: Fn(SocketAddr) -> Result<S, SessionError> + Send + Sync + 'static,
    D: Fn(S) + Send + Sync + 'static,
{
    if addrs.is_empty() {
        return Err(DirectError::Failed(format!("{host}: no address")));
    }
    let is_cancelled = || cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst));
    if is_cancelled() {
        gate.cancel();
        return Err(DirectError::Failed("the connection is closing".into()));
    }
    let dial = Arc::new(dial);
    let disconnect = Arc::new(disconnect);
    let (tx, rx) = std::sync::mpsc::channel::<Result<(S, IpAddr), SessionError>>();
    let mut in_flight = 0usize;
    let mut last = DirectError::Failed(format!("{host}: no address"));
    let mut fatal: Option<DirectError> = None;
    struct CloseOnReturn<'a>(&'a AuthGate);
    impl Drop for CloseOnReturn<'_> {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let _closed = CloseOnReturn(&gate);
    // When a host-key or key-rejected answer came, plus FATAL_GRACE.
    let mut fatal_until: Option<Instant> = None;
    // A failed dial: the error to end the attempt with now (the key refused to sign), if any.
    let failed = |e: SessionError,
                  fatal: &mut Option<DirectError>,
                  fatal_until: &mut Option<Instant>,
                  last: &mut DirectError| {
        if let Some(msg) = gate.sign_refused() {
            return Some(sign_refused_error(Some(e), &msg));
        }
        match e {
            SessionError::AuthCancelled => return Some(DirectError::AuthCancelled),
            SessionError::Ssh(s) => *last = DirectError::Failed(s.to_string()),
            other => {
                if fatal.is_none() {
                    *fatal = Some(other.into());
                    *fatal_until = Some(Instant::now() + FATAL_GRACE);
                }
            }
        }
        None
    };
    // The grace after a fatal answer ran out, and nobody is signing: end with it.
    let grace_over = |fatal_until: &Option<Instant>| {
        fatal_until.is_some_and(|t| Instant::now() >= t) && !gate.signing()
    };

    let spawn_one = |addr: SocketAddr| -> bool {
        let tx = tx.clone();
        let won = won.clone();
        let dial = dial.clone();
        let disconnect = disconnect.clone();
        std::thread::Builder::new()
            .name("thurm-direct-dial".into())
            .spawn(move || match dial(addr) {
                Ok(session) => {
                    if won.swap(true, Ordering::AcqRel) {
                        disconnect(session);
                        return;
                    }
                    if let Err(std::sync::mpsc::SendError(Ok((session, _)))) =
                        tx.send(Ok((session, addr.ip())))
                    {
                        disconnect(session);
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            })
            .is_ok()
    };

    let mut idx = 0;
    while idx < addrs.len() {
        if is_cancelled() {
            gate.cancel();
            return Err(DirectError::Failed("the connection is closing".into()));
        }
        if let Some(msg) = gate.sign_refused() {
            return Err(sign_refused_error(None, &msg));
        }
        if spawn_one(addrs[idx]) {
            in_flight += 1;
        }
        idx += 1;
        if idx < addrs.len() {
            let stagger_deadline = Instant::now() + stagger;
            loop {
                if is_cancelled() {
                    gate.cancel();
                    return Err(DirectError::Failed("the connection is closing".into()));
                }
                let rem = stagger_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let step = rem.min(Duration::from_millis(50));
                match rx.recv_timeout(step) {
                    Ok(Ok(pair)) => return Ok(pair),
                    Ok(Err(e)) => {
                        in_flight = in_flight.saturating_sub(1);
                        if let Some(err) = failed(e, &mut fatal, &mut fatal_until, &mut last) {
                            return Err(err);
                        }
                        break;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            if grace_over(&fatal_until) {
                break;
            }
        }
    }
    drop(tx);
    while in_flight > 0 && !grace_over(&fatal_until) {
        if is_cancelled() {
            gate.cancel();
            return Err(DirectError::Failed("the connection is closing".into()));
        }
        let got = match (fatal_until, cancel.as_ref()) {
            (Some(t), _) => rx.recv_timeout(
                t.saturating_duration_since(Instant::now())
                    .clamp(Duration::from_millis(1), Duration::from_millis(50)),
            ),
            (None, Some(_)) => rx.recv_timeout(Duration::from_millis(50)),
            (None, None) => rx
                .recv()
                .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
        };
        match got {
            Ok(Ok(pair)) => return Ok(pair),
            Ok(Err(e)) => {
                in_flight -= 1;
                if let Some(err) = failed(e, &mut fatal, &mut fatal_until, &mut last) {
                    return Err(err);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if let Some(msg) = gate.sign_refused() {
        return Err(sign_refused_error(None, &msg));
    }
    Err(fatal.unwrap_or(last))
}

fn connect_wg_with_auth(
    tunnel: &Arc<thurm_wg::WgTunnel>,
    target: &DirectTarget,
    auth: &DirectAuth,
    cancel: Option<(Arc<AtomicBool>, Arc<CancelToken>)>,
) -> Result<Session, DirectError> {
    if auth.base.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(DirectError::AuthCancelled);
    }
    if cancel.as_ref().is_some_and(|(f, _)| f.load(Ordering::SeqCst)) {
        return Err(DirectError::Failed("the connection is closing".into()));
    }
    let ssh_compression = target.ssh_compression.unwrap_or(true);
    let t = Target {
        host: target.host.clone(),
        port: target.port,
        user: target.user.clone(),
        host_keys: target.host_keys.clone(),
        socket: None,
        allow_tailscale_ssh: target.allow_tailscale_ssh,
        ssh_compression: target.ssh_compression,
        wireguard: None,
    };
    let mut dial_auth = auth.clone();
    if let Some((c, token)) = cancel {
        if let Some(k) = dial_auth.base.device_key.take() {
            dial_auth.base.device_key = Some(Arc::new(CancelKey {
                inner: k,
                cancel: c,
            }));
        }
        dial_auth.base.cancel = Some(token);
    }
    Session::connect_direct_wg_with(
        Arc::clone(tunnel),
        &t,
        dial_auth,
        CONNECT_TIMEOUT,
        ssh_compression,
    )
    .map_err(Into::into)
}

fn connect_wg_spec_with_auth(
    target: &DirectTarget,
    auth: &DirectAuth,
    cancel: Option<Arc<AtomicBool>>,
    cancel_token: Option<Arc<CancelToken>>,
) -> Result<Session, DirectError> {
    if auth.base.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(DirectError::AuthCancelled);
    }
    if cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(DirectError::Failed("the connection is closing".into()));
    }
    let ssh_compression = target.ssh_compression.unwrap_or(true);
    let t = Target {
        host: target.host.clone(),
        port: target.port,
        user: target.user.clone(),
        host_keys: target.host_keys.clone(),
        socket: None,
        allow_tailscale_ssh: target.allow_tailscale_ssh,
        ssh_compression: target.ssh_compression,
        wireguard: target.wireguard.clone(),
    };
    let mut dial_auth = auth.clone();
    if let Some(c) = &cancel
        && let Some(k) = dial_auth.base.device_key.take()
    {
        dial_auth.base.device_key = Some(Arc::new(CancelKey {
            inner: k,
            cancel: c.clone(),
        }));
    }
    if let Some(token) = cancel_token {
        dial_auth.base.cancel = Some(token);
    }
    Session::connect_direct_with(&t, dial_auth, CONNECT_TIMEOUT, ssh_compression)
        .map_err(Into::into)
}

/// Connects over ssh by racing the host's resolved addresses (Happy Eyeballs). The winning
/// address is kept: mosh-server listens on the address the ssh connection reached (`-s`), so
/// mosh goes there.
fn connect_with_auth(
    target: &DirectTarget,
    auth: &DirectAuth,
    cancel: Option<Arc<AtomicBool>>,
    gate: Option<Arc<AuthGate>>,
) -> Result<(Session, IpAddr), DirectError> {
    if auth.base.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(DirectError::AuthCancelled);
    }
    if cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(DirectError::Failed("the connection is closing".into()));
    }
    let addrs = resolve_addrs(&target.host, target.port)?;
    connect_addrs_with_auth(target, &addrs, auth, HAPPY_EYEBALLS_DELAY, cancel, gate)
}

#[allow(dead_code)]
fn connect_with_cancel(
    target: &DirectTarget,
    key: &Arc<dyn DeviceKey>,
    cancel: Option<Arc<AtomicBool>>,
    gate: Option<Arc<AuthGate>>,
) -> Result<(Session, IpAddr), DirectError> {
    let auth = DirectAuth::from(AuthOptions {
        device_key: Some(key.clone()),
        allow_tailscale_ssh: target.allow_tailscale_ssh,
        ..Default::default()
    });
    connect_with_auth(target, &auth, cancel, gate)
}

#[allow(dead_code)]
fn connect_addrs_with_stagger(
    target: &DirectTarget,
    addrs: &[SocketAddr],
    key: &Arc<dyn DeviceKey>,
    stagger: Duration,
) -> Result<(Session, IpAddr), DirectError> {
    connect_addrs_with_cancel(target, addrs, key, stagger, None, None)
}

fn connect_addrs_with_cancel(
    target: &DirectTarget,
    addrs: &[SocketAddr],
    key: &Arc<dyn DeviceKey>,
    stagger: Duration,
    cancel: Option<Arc<AtomicBool>>,
    pre_gate: Option<Arc<AuthGate>>,
) -> Result<(Session, IpAddr), DirectError> {
    let auth = DirectAuth::from(AuthOptions {
        device_key: Some(key.clone()),
        allow_tailscale_ssh: target.allow_tailscale_ssh,
        ..Default::default()
    });
    connect_addrs_with_auth(target, addrs, &auth, stagger, cancel, pre_gate)
}

fn connect_addrs_with_auth(
    target: &DirectTarget,
    addrs: &[SocketAddr],
    auth: &DirectAuth,
    stagger: Duration,
    cancel: Option<Arc<AtomicBool>>,
    pre_gate: Option<Arc<AuthGate>>,
) -> Result<(Session, IpAddr), DirectError> {
    if addrs.is_empty() {
        return Err(DirectError::Failed(format!("{}: no address", target.host)));
    }
    if auth.base.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(DirectError::AuthCancelled);
    }
    if cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(DirectError::Failed("the connection is closing".into()));
    }
    let ssh_compression = target.ssh_compression.unwrap_or(true);
    if addrs.len() == 1 {
        let addr = addrs[0];
        let t = Target {
            host: addr.ip().to_string(),
            port: addr.port(),
            user: target.user.clone(),
            host_keys: target.host_keys.clone(),
            socket: None,
            allow_tailscale_ssh: target.allow_tailscale_ssh,
            ssh_compression: target.ssh_compression,
            wireguard: None,
        };
        let mut dial_auth = auth.clone();
        if let Some(c) = &cancel
            && let Some(k) = dial_auth.base.device_key.take()
        {
            dial_auth.base.device_key = Some(Arc::new(CancelKey {
                inner: k,
                cancel: c.clone(),
            }));
        }
        return match Session::connect_direct_with(&t, dial_auth, CONNECT_TIMEOUT, ssh_compression) {
            Ok(s) => Ok((s, addr.ip())),
            Err(e) => Err(e.into()),
        };
    }

    let won = Arc::new(AtomicBool::new(false));
    let gate = pre_gate.unwrap_or_else(|| {
        Arc::new(match &cancel {
            Some(c) => AuthGate::new_with_cancel(c.clone()),
            None => AuthGate::new(),
        })
    });
    let target = target.clone();
    let auth = auth.clone();
    let won_for_dial = won.clone();
    let gate_for_dial = gate.clone();
    race_candidates_with_cancel(
        &target.host.clone(),
        addrs,
        stagger,
        won,
        gate,
        cancel,
        move |addr| {
            let t = Target {
                host: addr.ip().to_string(),
                port: addr.port(),
                user: target.user.clone(),
                host_keys: target.host_keys.clone(),
                socket: None,
                allow_tailscale_ssh: target.allow_tailscale_ssh,
                ssh_compression: target.ssh_compression,
                wireguard: None,
            };
            let mut dial_auth = auth.clone();
            let lease = DialAuthLease::new(gate_for_dial.clone(), won_for_dial.clone());
            let racing_key = dial_auth
                .base
                .device_key
                .take()
                .map(|k| Arc::new(RacingKey::new(k, lease.clone())));
            if let Some(rk) = &racing_key {
                dial_auth.base.device_key = Some(rk.clone());
            }
            let racing_cb = dial_auth
                .base
                .callback
                .take()
                .map(|cb| Arc::new(RacingCallback::new(cb, lease.clone())));
            if let Some(rcb) = &racing_cb {
                dial_auth.base.callback = Some(rcb.clone());
            }
            let res =
                Session::connect_direct_with(&t, dial_auth, CONNECT_TIMEOUT, ssh_compression);
            // A rejected key or terminal auth answer stops further prompts before releasing gate.
            if matches!(
                res,
                Err(SessionError::KeyRejected
                    | SessionError::PasswordRejected
                    | SessionError::ImportedKeyRejected
                    | SessionError::TailscaleCheckRequired(_)
                    | SessionError::AuthCancelled
                    | SessionError::AuthFailed(_))
            ) {
                gate_for_dial.close();
            }
            lease.finish(res.is_ok());
            res
        },
        |session| session.disconnect(),
    )
}

enum Backend {
    /// Being set up: input waits for nothing (dropped).
    Starting,
    Ssh(Shell),
    Mosh {
        session: MoshSession,
        pid: Option<u32>,
        /// The SSH session instance that launched `pid`. Cleanup only sends `kill <pid>` over this
        /// exact session so a reconnect (possibly to a different host behind DNS, or after a
        /// reboot) can never kill an unrelated process that happens to share the same PID.
        origin_session_id: u64,
        /// The host state shown.
        current: u64,
        /// Acknowledged host states the server may diff from, as terminal state.
        snapshots: BTreeMap<u64, Vec<u8>>,
        status: Status,
    },
    /// The shell ended or the connection went away.
    Ended,
}

impl Backend {
    fn write(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match self {
            Backend::Ssh(shell) => shell.write(data),
            Backend::Mosh { session, .. } => session.send_keys(data),
            Backend::Starting | Backend::Ended => {}
        }
    }

    fn resize(&self, size: PaneSize) {
        match self {
            Backend::Ssh(shell) => shell.resize(size.cols, size.rows),
            Backend::Mosh { session, .. } => session.resize(size.cols, size.rows),
            Backend::Starting | Backend::Ended => {}
        }
    }

    fn program(&self) -> Option<ProgramMatch> {
        let (id, name, icon) = match self {
            Backend::Ssh(_) => ("ssh", "SSH".to_owned(), "terminal"),
            Backend::Mosh { status, .. } => (
                "mosh",
                match status {
                    Status::Connecting => "mosh (connecting)",
                    Status::Connected => "mosh",
                    Status::Reconnecting => "mosh (reconnecting)",
                    Status::Stalled => "mosh (no contact)",
                }
                .to_owned(),
                "antenna.radiowaves.left.and.right",
            ),
            Backend::Starting | Backend::Ended => return None,
        };
        Some(ProgramMatch {
            id: id.into(),
            name,
            icon: icon.into(),
            color: None,
            ink: None,
        })
    }
}

fn generate_pane_uid() -> String {
    use std::io::Read as _;
    static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(1);
    let mut bytes = [0u8; 16];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_err()
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed) as u128;
        let pid = std::process::id() as u128;
        let mixed = now ^ (seq.rotate_left(41)) ^ (pid << 96);
        bytes = mixed.to_be_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct Pane {
    id: PaneId,
    uid: String,
    term: Terminal,
    backend: Backend,
    subscribed: bool,
    alive: bool,
    exit_code: Option<i32>,
    /// Terminal replies to an ssh shell's first output, which can come before the shell is
    /// in `backend`: sent once it is.
    held_replies: Vec<u8>,
}

impl Pane {
    fn info(&self, fallback_title: &str) -> PaneInfo {
        PaneInfo {
            id: self.id,
            title: self
                .term
                .title()
                .filter(|t| !t.is_empty())
                .unwrap_or(fallback_title)
                .to_owned(),
            alive: self.alive,
            exit_code: self.exit_code,
            size: self.term.size(),
            program: self.backend.program(),
            ..Default::default()
        }
    }

    fn identity(&self, fallback_title: &str) -> PaneIdentity {
        let shell_title = self
            .term
            .title()
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        PaneIdentity::from_info(self.info(fallback_title), shell_title, self.uid.clone())
    }
}

/// Ends what a pane runs; returns its mosh-server's pid and originating SSH session ID, to end on
/// the host only if that exact SSH session is still active.
fn end_backend(backend: Backend) -> Option<(u32, u64)> {
    match backend {
        Backend::Ssh(shell) => {
            shell.close();
            None
        }
        Backend::Mosh {
            session,
            pid,
            origin_session_id,
            ..
        } => {
            session.close();
            pid.map(|p| (p, origin_session_id))
        }
        Backend::Starting | Backend::Ended => None,
    }
}

/// Ends mosh-servers on the host over `session`, when it is still connected.
fn kill(session: &Session, pids: &[u32]) {
    kill_with_timeout(session, pids, EXEC_TIMEOUT);
}

fn kill_with_timeout(session: &Session, pids: &[u32], timeout: Duration) {
    if pids.is_empty() || session.is_closed() || timeout.is_zero() {
        return;
    }
    let list: Vec<String> = pids.iter().map(u32::to_string).collect();
    let _ = session.exec(&format!("kill {}", list.join(" ")), timeout);
}

fn new_terminal(size: PaneSize) -> Terminal {
    let mut term = Terminal::new(
        size,
        EngineConfig::from_config(&thurm_config::Config::default(), true),
    );
    // A host must not get the phone's files read into its terminal (kitty graphics by path).
    term.set_reads_media(false);
    term
}

struct SessionSlot {
    current: Option<Arc<Session>>,
    session_id: u64,
    ip: Option<IpAddr>,
    connecting: bool,
}

struct WakeDnsState {
    latest_gen: u64,
    started_gen: u64,
    in_flight: usize,
    active_task: Option<tokio::task::AbortHandle>,
    pending_action: Option<WakeAction>,
    active_gate: Option<Arc<AuthGate>>,
    cancel_flag: Arc<AtomicBool>,
    wg_cancel: Arc<CancelToken>,
}

impl WakeDnsState {
    fn new() -> Self {
        Self {
            latest_gen: 0,
            started_gen: 0,
            in_flight: 0,
            active_task: None,
            pending_action: None,
            active_gate: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            wg_cancel: CancelToken::new(),
        }
    }
}

const DIRECT_IDEMPOTENCY_MAX_ENTRIES: usize = 512;
const DIRECT_IDEMPOTENCY_TTL: Duration = Duration::from_secs(120);
const DIRECT_IDEMPOTENCY_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
struct DirectCreateFingerprint {
    command: Option<Vec<String>>,
    cwd: Option<String>,
    env: Vec<(String, String)>,
    agent_preset: Option<String>,
    inherit_cwd_from: Option<PaneId>,
    hold: bool,
    fork_from: Option<PaneId>,
}

impl DirectCreateFingerprint {
    fn from_request(req: &CreatePane) -> Self {
        let mut env = req.env.clone();
        env.sort();
        Self {
            command: req.command.clone(),
            cwd: req.cwd.clone(),
            env,
            agent_preset: req.agent_preset.clone(),
            inherit_cwd_from: req.inherit_cwd_from,
            hold: req.hold,
            fork_from: req.fork_from,
        }
    }
}

struct DirectInFlightSlot {
    done: Mutex<Option<Result<PaneId, String>>>,
    cv: Condvar,
}

impl DirectInFlightSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: Mutex::new(None),
            cv: Condvar::new(),
        })
    }

    fn resolve(&self, result: Result<PaneId, String>) {
        let mut guard = self.done.lock();
        *guard = Some(result);
        self.cv.notify_all();
    }

    fn wait_timeout(&self, timeout: Duration) -> Result<PaneId, String> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.done.lock();
        while guard.is_none() {
            if self.cv.wait_until(&mut guard, deadline).timed_out() && guard.is_none() {
                return Err("timed out waiting for in-flight idempotent pane creation".into());
            }
        }
        guard
            .as_ref()
            .cloned()
            .expect("slot resolved before notify")
    }
}

enum DirectCacheEntry {
    InFlight {
        slot: Arc<DirectInFlightSlot>,
        fingerprint: DirectCreateFingerprint,
    },
    Completed {
        pane: PaneId,
        fingerprint: DirectCreateFingerprint,
        expires_at: Instant,
        last_used_seq: u64,
    },
}

struct DirectCacheInner {
    entries: HashMap<String, DirectCacheEntry>,
    next_seq: u64,
}

impl DirectCacheInner {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            next_seq: 1,
        }
    }

    fn sweep_expired(&mut self, now: Instant) {
        self.entries.retain(|_, entry| match entry {
            DirectCacheEntry::InFlight { .. } => true,
            DirectCacheEntry::Completed { expires_at, .. } => *expires_at > now,
        });
    }

    fn bump_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        seq
    }

    fn evict_one_completed(&mut self) -> bool {
        let oldest = self
            .entries
            .iter()
            .filter_map(|(k, v)| match v {
                DirectCacheEntry::Completed { last_used_seq, .. } => Some((*last_used_seq, k.clone())),
                DirectCacheEntry::InFlight { .. } => None,
            })
            .min_by_key(|(seq, _)| *seq)
            .map(|(_, k)| k);
        if let Some(k) = oldest {
            self.entries.remove(&k);
            true
        } else {
            false
        }
    }
}

enum DirectAcquireOutcome {
    Cached(PaneId),
    Waiter(Arc<DirectInFlightSlot>),
    Leader(Arc<DirectInFlightSlot>),
}

struct DirectInFlightGuard<'a> {
    cache: &'a DirectIdempotencyCache,
    key: String,
    fingerprint: DirectCreateFingerprint,
    slot: Arc<DirectInFlightSlot>,
    armed: bool,
}

impl DirectInFlightGuard<'_> {
    fn complete(mut self, result: Result<PaneId, String>, now: Instant) -> Result<PaneId, String> {
        match &result {
            Ok(pane) => {
                self.cache
                    .complete_success(&self.key, &self.slot, &self.fingerprint, *pane, now);
            }
            Err(_) => {
                self.cache.clear_inflight(&self.key, &self.slot);
            }
        }
        self.slot.resolve(result.clone());
        self.armed = false;
        result
    }
}

impl Drop for DirectInFlightGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.cache.clear_inflight(&self.key, &self.slot);
            self.slot
                .resolve(Err("direct host hit an internal error".into()));
        }
    }
}

struct DirectIdempotencyCache {
    inner: Mutex<DirectCacheInner>,
    max_entries: usize,
    ttl: Duration,
    wait_timeout: Duration,
}

impl DirectIdempotencyCache {
    fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(DirectCacheInner::new()),
            max_entries: max_entries.max(1),
            ttl,
            wait_timeout: DIRECT_IDEMPOTENCY_WAIT_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn execute<F>(
        &self,
        key: String,
        fingerprint: DirectCreateFingerprint,
        create: F,
    ) -> Result<PaneId, String>
    where
        F: FnOnce() -> Result<PaneId, String>,
    {
        self.execute_live(key, fingerprint, |_| true, create)
    }

    fn execute_live<F, L>(
        &self,
        key: String,
        fingerprint: DirectCreateFingerprint,
        is_live: L,
        create: F,
    ) -> Result<PaneId, String>
    where
        L: Fn(PaneId) -> bool,
        F: FnOnce() -> Result<PaneId, String>,
    {
        self.execute_live_at(key, fingerprint, Instant::now, is_live, create)
    }

    #[cfg(test)]
    fn execute_at<C, F>(
        &self,
        key: String,
        fingerprint: DirectCreateFingerprint,
        now_fn: C,
        create: F,
    ) -> Result<PaneId, String>
    where
        C: Fn() -> Instant,
        F: FnOnce() -> Result<PaneId, String>,
    {
        self.execute_live_at(key, fingerprint, now_fn, |_| true, create)
    }

    fn execute_live_at<C, F, L>(
        &self,
        key: String,
        fingerprint: DirectCreateFingerprint,
        now_fn: C,
        is_live: L,
        create: F,
    ) -> Result<PaneId, String>
    where
        C: Fn() -> Instant,
        L: Fn(PaneId) -> bool,
        F: FnOnce() -> Result<PaneId, String>,
    {
        loop {
            match self.acquire_at(&key, &fingerprint, now_fn())? {
                DirectAcquireOutcome::Cached(pane) => {
                    if is_live(pane) {
                        return Ok(pane);
                    }
                    self.invalidate_if_pane(&key, pane);
                }
                DirectAcquireOutcome::Waiter(slot) => return slot.wait_timeout(self.wait_timeout),
                DirectAcquireOutcome::Leader(slot) => {
                    let guard = DirectInFlightGuard {
                        cache: self,
                        key,
                        fingerprint,
                        slot,
                        armed: true,
                    };
                    let result = create();
                    return guard.complete(result, now_fn());
                }
            }
        }
    }

    fn invalidate_pane(&self, pane: PaneId) {
        let mut inner = self.inner.lock();
        inner.entries.retain(|_, entry| {
            !matches!(entry, DirectCacheEntry::Completed { pane: p, .. } if *p == pane)
        });
    }

    fn invalidate_if_pane(&self, key: &str, pane: PaneId) {
        let mut inner = self.inner.lock();
        let matches = matches!(
            inner.entries.get(key),
            Some(DirectCacheEntry::Completed { pane: p, .. }) if *p == pane
        );
        if matches {
            inner.entries.remove(key);
        }
    }

    fn acquire_at(
        &self,
        key: &str,
        fingerprint: &DirectCreateFingerprint,
        now: Instant,
    ) -> Result<DirectAcquireOutcome, String> {
        let mut inner = self.inner.lock();
        inner.sweep_expired(now);
        let hit_seq = inner.bump_seq();
        if let Some(entry) = inner.entries.get_mut(key) {
            return match entry {
                DirectCacheEntry::Completed {
                    pane,
                    fingerprint: existing_fp,
                    last_used_seq,
                    ..
                } => {
                    if existing_fp != fingerprint {
                        return Err(
                            "idempotency_key was already used with different CreatePane parameters"
                                .into(),
                        );
                    }
                    *last_used_seq = hit_seq;
                    Ok(DirectAcquireOutcome::Cached(*pane))
                }
                DirectCacheEntry::InFlight {
                    slot,
                    fingerprint: existing_fp,
                } => {
                    if existing_fp != fingerprint {
                        return Err(
                            "idempotency_key was already used with different CreatePane parameters"
                                .into(),
                        );
                    }
                    Ok(DirectAcquireOutcome::Waiter(Arc::clone(slot)))
                }
            };
        }
        while inner.entries.len() >= self.max_entries {
            if !inner.evict_one_completed() {
                return Err("too many concurrent idempotent pane creations in flight".into());
            }
        }
        let slot = DirectInFlightSlot::new();
        inner.entries.insert(
            key.to_owned(),
            DirectCacheEntry::InFlight {
                slot: Arc::clone(&slot),
                fingerprint: fingerprint.clone(),
            },
        );
        Ok(DirectAcquireOutcome::Leader(slot))
    }

    fn complete_success(
        &self,
        key: &str,
        slot: &Arc<DirectInFlightSlot>,
        fingerprint: &DirectCreateFingerprint,
        pane: PaneId,
        now: Instant,
    ) {
        let mut inner = self.inner.lock();
        let still_ours = matches!(
            inner.entries.get(key),
            Some(DirectCacheEntry::InFlight { slot: current, .. }) if Arc::ptr_eq(current, slot)
        );
        if !still_ours {
            return;
        }
        inner.sweep_expired(now);
        let seq = inner.bump_seq();
        if let Some(expires_at) = now.checked_add(self.ttl) {
            inner.entries.insert(
                key.to_owned(),
                DirectCacheEntry::Completed {
                    pane,
                    fingerprint: fingerprint.clone(),
                    expires_at,
                    last_used_seq: seq,
                },
            );
        } else {
            inner.entries.remove(key);
        }
    }

    fn clear_inflight(&self, key: &str, slot: &Arc<DirectInFlightSlot>) {
        let mut inner = self.inner.lock();
        let is_ours = matches!(
            inner.entries.get(key),
            Some(DirectCacheEntry::InFlight { slot: current, .. }) if Arc::ptr_eq(current, slot)
        );
        if is_ours {
            inner.entries.remove(key);
        }
    }
}

struct Inner {
    target: DirectTarget,
    auth: DirectAuth,
    fd_backed: bool,
    wg_tunnel: Mutex<Option<Arc<thurm_wg::WgTunnel>>>,
    wg_explicit: bool,
    session: Mutex<SessionSlot>,
    next_session_id: AtomicU64,
    session_ready: Condvar,
    panes: Mutex<HashMap<PaneId, Arc<Mutex<Pane>>>>,
    next_pane: AtomicU64,
    /// Client opted into [`CAP_PANE_UID`] in `Hello` and expects `PaneIdentity` snapshots.
    pane_uid: AtomicBool,
    /// The app closed its end: shells that finish starting now end at once.
    closed: AtomicBool,
    /// Shells being started (`CreatePane` workers), and their end, signalled.
    creating: Mutex<usize>,
    created: Condvar,
    out: Mutex<UnixStream>,
    /// Generation-gated, bounded-concurrency state for hostname DNS lookups on `Direct::wake`.
    wake_dns: Mutex<WakeDnsState>,
    idempotency: DirectIdempotencyCache,
    has_server_thread: AtomicBool,
    shutdown_deadline: Mutex<Option<Instant>>,
    shutdown_done: Mutex<bool>,
    shutdown_cv: Condvar,
    /// Always set (unless `fd_backed` or WireGuard); taken on drop or bounded shutdown.
    mosh_rt: Mutex<Option<tokio::runtime::Runtime>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // The last reference may be a mosh callback's, on the runtime itself: dropping it
        // there would block (and panic).
        if let Some(rt) = self.mosh_rt.lock().take() {
            // Closed mosh sessions are still asking their hosts to end (`CLOSE_WAIT` at most):
            // with the ssh session gone (or a newer one that never started them), that is the
            // only way their shells end. Let the runtime finish them off this thread.
            let (tx, rx) = std::sync::mpsc::channel::<tokio::runtime::Runtime>();
            let spawned = std::thread::Builder::new()
                .name("thurm-mosh-close".into())
                .spawn(move || {
                    let Ok(rt) = rx.recv() else { return };
                    let deadline = Instant::now() + thurm_mosh::session::CLOSE_WAIT * 2;
                    while rt.metrics().num_alive_tasks() > 0 && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    rt.shutdown_background();
                });
            match spawned {
                Ok(_) => {
                    if let Err(std::sync::mpsc::SendError(rt)) = tx.send(rt) {
                        rt.shutdown_background();
                    }
                }
                Err(e) => {
                    log::debug!("mosh: no thread to finish closing sessions: {e}");
                    rt.shutdown_background();
                }
            }
        }
    }
}

impl Inner {
    fn has_wireguard(&self) -> bool {
        self.wg_explicit || self.target.wireguard.is_some() || self.wg_tunnel.lock().is_some()
    }

    fn title(&self) -> String {
        format!("{}@{}", self.target.user, self.target.host)
    }

    fn send(&self, msg: &ServerMessage) {
        match codec::encode(msg) {
            Ok(bytes) => {
                let _ = self.out.lock().write_all(&bytes);
            }
            Err(e) => log::warn!("direct: cannot encode: {e}"),
        }
    }

    fn event(&self, ev: Event) {
        self.send(&ServerMessage::Event(ev));
    }

    fn pane_info_event(&self, p: &Pane) -> Event {
        let title = self.title();
        if self.pane_uid.load(Ordering::Relaxed) {
            Event::PaneIdentity(p.identity(&title))
        } else {
            Event::PaneInfo(p.info(&title))
        }
    }

    fn emit_pane_info(&self, p: &Pane) {
        self.event(self.pane_info_event(p));
    }

    fn pane(&self, id: PaneId) -> Option<Arc<Mutex<Pane>>> {
        self.panes.lock().get(&id).cloned()
    }

    /// The ssh session, its monotonic session ID, and its current IP, reconnecting (with fresh DNS
    /// resolution and Happy Eyeballs) when it has gone away. Never holds `self.session` across the
    /// network dial, so `close()` and `shutdown()` never stall on a 20s reconnect.
    ///
    /// Stream-backed sessions (`self.fd_backed`) fail closed instead of dialing raw OS TCP/DNS.
    fn session(&self) -> Result<(Arc<Session>, u64, Option<IpAddr>), String> {
        let mut slot = self.session.lock();
        loop {
            if let Some(session) = slot.current.as_ref().filter(|s| !s.is_closed()) {
                return Ok((session.clone(), slot.session_id, slot.ip));
            }
            if self.closed.load(Ordering::SeqCst) {
                return Err("the connection is closing".into());
            }
            if self.fd_backed {
                return Err("stream connection closed; reconnect required".into());
            }
            if slot.connecting {
                self.session_ready.wait(&mut slot);
                continue;
            }
            slot.connecting = true;
            drop(slot);
            struct ConnectingGuard<'a> {
                inner: &'a Inner,
                armed: bool,
            }
            impl Drop for ConnectingGuard<'_> {
                fn drop(&mut self) {
                    if self.armed {
                        let mut slot = self.inner.session.lock();
                        slot.connecting = false;
                        self.inner.session_ready.notify_all();
                    }
                }
            }
            let mut guard = ConnectingGuard {
                inner: self,
                armed: true,
            };
            let (cancel_flag, wg_cancel, gate) = {
                let mut dns = self.wake_dns.lock();
                if self.closed.load(Ordering::SeqCst) || dns.cancel_flag.load(Ordering::SeqCst) {
                    return Err("the connection is closing".into());
                }
                let cancel_flag = dns.cancel_flag.clone();
                let wg_cancel = dns.wg_cancel.clone();
                let gate = Arc::new(AuthGate::new_with_cancel(cancel_flag.clone()));
                dns.active_gate = Some(gate.clone());
                (cancel_flag, wg_cancel, gate)
            };
            struct ActiveGateGuard<'a>(&'a Inner);
            impl Drop for ActiveGateGuard<'_> {
                fn drop(&mut self) {
                    self.0.wake_dns.lock().active_gate = None;
                }
            }
            let _gate_guard = ActiveGateGuard(self);
            let res: Result<(Session, Option<IpAddr>), DirectError> = if self.wg_explicit {
                let maybe_tunnel = self.wg_tunnel.lock().clone();
                match maybe_tunnel {
                    Some(tunnel) if tunnel.is_alive() => connect_wg_with_auth(
                        &tunnel,
                        &self.target,
                        &self.auth,
                        Some((cancel_flag, wg_cancel)),
                    )
                    .and_then(|s| {
                        let wg_ip = resolve_wg_target_ip(&tunnel, &self.target.host)?;
                        Ok((s, Some(wg_ip)))
                    }),
                    _ => Err(DirectError::Failed(
                        "wireguard tunnel closed; reconnect required".into(),
                    )),
                }
            } else if self.target.wireguard.is_some() {
                connect_wg_spec_with_auth(
                    &self.target,
                    &self.auth,
                    Some(cancel_flag),
                    Some(wg_cancel),
                )
                .and_then(|s| {
                    let ip = s
                        .wg_tunnel()
                        .map(|t| resolve_wg_target_ip(t, &self.target.host))
                        .transpose()?;
                    Ok((s, ip))
                })
            } else {
                connect_with_auth(&self.target, &self.auth, Some(cancel_flag), Some(gate))
                    .map(|(s, ip)| (s, Some(ip)))
            };
            drop(_gate_guard);
            #[cfg(test)]
            {
                let delay = RECONNECT_DELAY_MS.load(Ordering::Relaxed);
                if delay > 0 {
                    std::thread::sleep(Duration::from_millis(delay));
                }
            }
            let mut slot = self.session.lock();
            slot.connecting = false;
            guard.armed = false;
            match res {
                Ok((s, ip)) => {
                    if self.closed.load(Ordering::SeqCst) {
                        self.session_ready.notify_all();
                        drop(slot);
                        s.disconnect();
                        return Err("the connection is closing".into());
                    }
                    if !self.wg_explicit && self.target.wireguard.is_some() {
                        *self.wg_tunnel.lock() = s.wg_tunnel().cloned();
                    }
                    let s = Arc::new(s);
                    let id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
                    slot.current = Some(s.clone());
                    slot.session_id = id;
                    slot.ip = ip;
                    self.session_ready.notify_all();
                    return Ok((s, id, ip));
                }
                Err(e) => {
                    self.session_ready.notify_all();
                    return Err(e.to_string());
                }
            }
        }
    }

    fn spawn_create_pane(
        self: &Arc<Self>,
        req_id: u64,
        req: CreatePane,
        idempotency_key: Option<String>,
    ) {
        if let Some(key) = &idempotency_key
            && let Err(msg) = validate_idempotency_key(key)
        {
            self.send(&ServerMessage::Response {
                id: req_id,
                result: Err(msg.into()),
            });
            return;
        }
        // Starting mosh takes a few round trips: other requests go on meanwhile.
        *self.creating.lock() += 1;
        let server = self.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("thurm-direct-create".into())
            .spawn(move || {
                let result = server.create_with_idempotency(req, idempotency_key);
                server.send(&ServerMessage::Response { id: req_id, result });
                *server.creating.lock() -= 1;
                server.created.notify_all();
            })
        {
            *self.creating.lock() -= 1;
            self.created.notify_all();
            self.send(&ServerMessage::Response {
                id: req_id,
                result: Err(format!("cannot spawn pane creation worker: {e}")),
            });
        }
    }

    fn run(self: Arc<Self>, mut reader: UnixStream) {
        while let Ok(Some(frame)) = codec::read_frame(&mut reader) {
            let env: Envelope = match codec::decode(&frame) {
                Ok(e) => e,
                Err(e) => {
                    log::warn!("direct: bad request: {e}");
                    continue;
                }
            };
            match env.request {
                Request::CreatePane(req) => {
                    self.spawn_create_pane(env.id, req, None);
                    continue;
                }
                Request::CreatePaneIdempotent {
                    pane,
                    idempotency_key,
                } => {
                    self.spawn_create_pane(env.id, pane, idempotency_key);
                    continue;
                }
                other => {
                    let result = self.handle(other);
                    self.send(&ServerMessage::Response { id: env.id, result });
                }
            }
        }
        self.shutdown();
    }

    /// Cancels in-flight reconnects and DNS lookups, wakes waiting callers, and shuts down
    /// the server socket so [`Inner::run`] proceeds to [`Inner::shutdown`] when [`Direct`] drops.
    fn cancel(&self) {
        {
            let _slot = self.session.lock();
            self.closed.store(true, Ordering::SeqCst);
        }
        let (gate, wg_cancel) = {
            let mut dns = self.wake_dns.lock();
            dns.cancel_flag.store(true, Ordering::SeqCst);
            if let Some(task) = dns.active_task.take() {
                task.abort();
            }
            dns.pending_action = None;
            (dns.active_gate.clone(), dns.wg_cancel.clone())
        };
        wg_cancel.cancel();
        if let Some(gate) = gate {
            gate.cancel();
        }
        self.session_ready.notify_all();
        let _ = self.out.lock().shutdown(std::net::Shutdown::Both);
    }

    /// The app is gone, and with it the only holder of the mosh keys: end the host's shells,
    /// those still starting included (they end themselves once started, seeing `closed`).
    fn shutdown(&self) {
        self.shutdown_with(CREATING_TIMEOUT, kill_with_timeout);
    }

    fn shutdown_with(
        &self,
        default_creating_timeout: Duration,
        kill_fn: impl FnOnce(&Session, &[u32], Duration),
    ) {
        {
            // Sequence setting `closed` with `session` so any reconnect finishing concurrently
            // either sees `closed == true` before storing or is taken and disconnected below.
            let _slot = self.session.lock();
            self.closed.store(true, Ordering::SeqCst);
        }
        let (gate, wg_cancel) = {
            let mut dns = self.wake_dns.lock();
            dns.cancel_flag.store(true, Ordering::SeqCst);
            if let Some(task) = dns.active_task.take() {
                task.abort();
            }
            dns.pending_action = None;
            (dns.active_gate.clone(), dns.wg_cancel.clone())
        };
        wg_cancel.cancel();
        if let Some(gate) = gate {
            gate.cancel();
        }
        self.session_ready.notify_all();
        let shutdown_deadline = *self.shutdown_deadline.lock();
        let creating_deadline = shutdown_deadline.unwrap_or_else(|| {
            Instant::now()
                .checked_add(default_creating_timeout)
                .unwrap_or_else(Instant::now)
        });
        {
            let mut creating = self.creating.lock();
            while *creating > 0 {
                if Instant::now() >= creating_deadline {
                    break;
                }
                if self
                    .created
                    .wait_until(&mut creating, creating_deadline)
                    .timed_out()
                {
                    break;
                }
            }
        }
        let panes: Vec<_> = self.panes.lock().drain().map(|(_, p)| p).collect();
        let pids: Vec<(u32, u64)> = panes
            .iter()
            .filter_map(|p| end_backend(std::mem::replace(&mut p.lock().backend, Backend::Ended)))
            .collect();
        drop(panes);
        let (session, session_id) = {
            let mut slot = self.session.lock();
            (slot.current.take(), slot.session_id)
        };
        if let Some(session) = session {
            let matching: Vec<u32> = pids
                .into_iter()
                .filter_map(|(pid, origin_id)| (origin_id == session_id).then_some(pid))
                .collect();
            let kill_timeout = match shutdown_deadline {
                Some(dl) => dl.saturating_duration_since(Instant::now()).min(EXEC_TIMEOUT),
                None => EXEC_TIMEOUT,
            };
            kill_fn(&session, &matching, kill_timeout);
            let disc_timeout = match shutdown_deadline {
                Some(dl) => dl
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(250)),
                None => Duration::from_millis(250),
            };
            session.disconnect_timeout(disc_timeout);
        }
        *self.wg_tunnel.lock() = None;
        *self.shutdown_done.lock() = true;
        self.shutdown_cv.notify_all();
    }

    fn handle(self: &Arc<Self>, req: Request) -> Result<Response, String> {
        let pane_of = |id: PaneId| self.pane(id).ok_or_else(|| format!("no pane {id}"));
        match req {
            Request::Hello { capabilities, .. } => {
                if capabilities.iter().any(|c| c == CAP_PANE_UID) {
                    self.pane_uid.store(true, Ordering::Relaxed);
                }
                Ok(Response::Hello {
                    version: thurm_proto::PROTOCOL_VERSION,
                    daemon_pid: std::process::id(),
                    restored: false,
                    build: thurm_proto::BUILD.into(),
                    capabilities: vec![
                        "hello-capabilities".into(),
                        CAP_ACTIVE_SIZE.into(),
                        CAP_IDEMPOTENCY.into(),
                        CAP_PANE_UID.into(),
                    ],
                })
            }
            Request::Ping => Ok(Response::Ok),
            Request::ListPanes => {
                let title = self.title();
                if self.pane_uid.load(Ordering::Relaxed) {
                    let mut panes: Vec<PaneIdentity> = self
                        .panes
                        .lock()
                        .values()
                        .map(|p| p.lock().identity(&title))
                        .collect();
                    panes.sort_by_key(|p| p.info.id);
                    Ok(Response::PanesWithIdentity(panes))
                } else {
                    let mut panes: Vec<PaneInfo> = self
                        .panes
                        .lock()
                        .values()
                        .map(|p| p.lock().info(&title))
                        .collect();
                    panes.sort_by_key(|p| p.id);
                    Ok(Response::Panes(panes))
                }
            }
            Request::PaneInfo { pane } => {
                let p = pane_of(pane)?;
                let title = self.title();
                if self.pane_uid.load(Ordering::Relaxed) {
                    Ok(Response::PaneIdentity(p.lock().identity(&title)))
                } else {
                    Ok(Response::PaneInfo(p.lock().info(&title)))
                }
            }
            Request::ClosePane { pane } => {
                self.close(pane);
                Ok(Response::Ok)
            }
            Request::Subscribe { pane } => {
                let pane = pane_of(pane)?;
                let mut p = pane.lock();
                p.subscribed = true;
                let state = p.term.serialize_state();
                self.event(Event::Attach {
                    pane: p.id,
                    size: p.term.size(),
                    state,
                });
                Ok(Response::Ok)
            }
            Request::Unsubscribe { pane } => {
                if let Some(p) = self.pane(pane) {
                    p.lock().subscribed = false;
                }
                Ok(Response::Ok)
            }
            Request::Input { pane, data } => {
                pane_of(pane)?.lock().backend.write(&data);
                Ok(Response::Ok)
            }
            Request::Paste { pane, text } => {
                let pane = pane_of(pane)?;
                let mut p = pane.lock();
                let bytes = p.term.paste(&text);
                p.backend.write(&bytes);
                Ok(Response::Ok)
            }
            Request::Key { pane, key } => {
                let pane = pane_of(pane)?;
                let mut p = pane.lock();
                let bytes = p.term.key(&key);
                p.backend.write(&bytes);
                Ok(Response::Ok)
            }
            Request::Mouse { pane, event } => {
                let pane = pane_of(pane)?;
                let mut p = pane.lock();
                let (_, bytes) = p.term.mouse(&event);
                p.backend.write(&bytes);
                Ok(Response::Ok)
            }
            Request::Wheel {
                pane,
                lines,
                col,
                row,
                mods,
            } => {
                let pane = pane_of(pane)?;
                let mut p = pane.lock();
                let bytes = p.term.wheel(lines, col, row, mods);
                p.backend.write(&bytes);
                Ok(Response::Ok)
            }
            Request::Focus { pane, focused } => {
                let pane = pane_of(pane)?;
                let mut p = pane.lock();
                if let Some(bytes) = p.term.focus(focused) {
                    p.backend.write(&bytes);
                }
                Ok(Response::Ok)
            }
            Request::Resize { pane, size } => {
                let pane = pane_of(pane)?;
                let mut p = pane.lock();
                let now = p.term.size();
                if (now.cols, now.rows) != (size.cols, size.rows) {
                    p.term.resize(size);
                    p.backend.resize(size);
                    if p.subscribed {
                        self.event(Event::Resized { pane: p.id, size });
                    }
                }
                Ok(Response::Ok)
            }
            Request::ClipboardReply { pane, text } => {
                let pane = pane_of(pane)?;
                let mut p = pane.lock();
                p.term.clipboard_reply(&text);
                self.drain(&mut p);
                Ok(Response::Ok)
            }
            Request::GetLayout => Ok(Response::Layout(None)),
            // No window here: new panes stay loose panes.
            Request::CheckUi | Request::Ui(_) => Err(LAYOUT_NO_WINDOW.into()),
            // Notices come from a host's daemon; this host has none.
            Request::RegisterPushDevice { .. }
            | Request::UnregisterPushDevice { .. }
            | Request::FollowAgent { .. }
            | Request::UnfollowAgent { .. }
            | Request::SetPushRules { .. } => Ok(Response::Ok),
            // The app is the only client: every pane has its size already.
            Request::OwnPanes { .. } | Request::DisownPanes { .. } => Ok(Response::Ok),
            _ => Err("not available on a host without Thurm".into()),
        }
    }

    fn close(&self, id: PaneId) {
        let Some(pane) = self.panes.lock().remove(&id) else {
            return;
        };
        self.idempotency.invalidate_pane(id);
        // Still starting: its worker sees the pane gone and ends what it started.
        let backend = std::mem::replace(&mut pane.lock().backend, Backend::Ended);
        if let Some((pid, origin_id)) = end_backend(backend) {
            // Only kill over the exact SSH session that launched this mosh-server: if SSH dropped
            // and reconnected (possibly to a different host behind DNS, or after a reboot),
            // sending `kill <pid>` could hit an unrelated process; the server exits on its own
            // after its timeout.
            let session = {
                let slot = self.session.lock();
                if slot.session_id == origin_id {
                    slot.current.clone().filter(|s| !s.is_closed())
                } else {
                    None
                }
            };
            if let Some(s) = session {
                std::thread::spawn(move || kill(&s, &[pid]));
            }
        }
        self.event(Event::PaneClosed { pane: id });
    }

    fn create_with_idempotency(
        self: &Arc<Self>,
        req: CreatePane,
        idempotency_key: Option<String>,
    ) -> Result<Response, String> {
        let Some(key) = idempotency_key else {
            return self.create(req).map(|pane| Response::PaneCreated { pane });
        };
        if let Err(msg) = validate_idempotency_key(&key) {
            return Err(msg.into());
        }
        let fingerprint = DirectCreateFingerprint::from_request(&req);
        self.idempotency
            .execute_live(
                key,
                fingerprint,
                |pane| self.pane(pane).is_some(),
                || self.create(req),
            )
            .map(|pane| Response::PaneCreated { pane })
    }

    fn create(self: &Arc<Self>, req: CreatePane) -> Result<PaneId, String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("the connection is closing".into());
        }
        let id = self.next_pane.fetch_add(1, Ordering::Relaxed);
        let size = req.size;
        let (session, session_id, ip) = self.session()?;
        let pane = Arc::new(Mutex::new(Pane {
            id,
            uid: generate_pane_uid(),
            term: new_terminal(size),
            backend: Backend::Starting,
            subscribed: false,
            alive: true,
            exit_code: None,
            held_replies: Vec::new(),
        }));
        self.panes.lock().insert(id, pane.clone());
        let started = match (self.target.mode, ip) {
            (Mode::Ssh, _) => self.start_ssh(&session, &pane, size),
            (Mode::MoshOnly, None) => {
                Err("mosh is not available over a stream connection".into())
            }
            (Mode::MoshOnly, Some(ip)) => self
                .start_mosh(&session, session_id, ip, &pane, size)
                .map_err(|e| e.to_string()),
            (Mode::Mosh, None) => {
                let note = "\x1b[2m[mosh: unavailable over stream connection; using ssh]\x1b[0m\r\n";
                pane.lock().term.advance(note.as_bytes());
                self.start_ssh(&session, &pane, size)
                    .map_err(|s| format!("ssh: {s}"))
            }
            (Mode::Mosh, Some(ip)) => match self.start_mosh(&session, session_id, ip, &pane, size) {
                Ok(()) => Ok(()),
                Err(e) => {
                    let note = format!("\x1b[2m[mosh: {e}; using ssh]\x1b[0m\r\n");
                    pane.lock().term.advance(note.as_bytes());
                    self.start_ssh(&session, &pane, size)
                        .map_err(|s| format!("mosh: {e}; then ssh: {s}"))
                }
            },
        };
        if let Err(e) = started {
            self.panes.lock().remove(&id);
            return Err(e);
        }
        // Closed while it started (the pane, or the whole connection): end what it started.
        // A close from here on finds the backend in the pane and ends it itself.
        if self.closed.load(Ordering::SeqCst) || !self.panes.lock().contains_key(&id) {
            self.panes.lock().remove(&id);
            let backend = std::mem::replace(&mut pane.lock().backend, Backend::Ended);
            if let Some((pid, origin_id)) = end_backend(backend)
                && origin_id == session_id
            {
                kill(&session, &[pid]);
            }
            return Err("the pane was closed while it started".into());
        }
        let ev = {
            let p = pane.lock();
            self.pane_info_event(&p)
        };
        self.event(ev);
        Ok(id)
    }

    fn start_ssh(
        self: &Arc<Self>,
        session: &Session,
        pane: &Arc<Mutex<Pane>>,
        size: PaneSize,
    ) -> Result<(), String> {
        let id = pane.lock().id;
        let me = Arc::downgrade(self);
        let env = vec![
            ("LANG".to_owned(), "en_US.UTF-8".to_owned()),
            ("TERM_PROGRAM".to_owned(), "thurm".to_owned()),
        ];
        let shell = session
            .open_shell((size.cols, size.rows), "xterm-256color", &env, move |ev| {
                if let Some(me) = me.upgrade() {
                    me.on_shell(id, ev);
                }
            })
            .map_err(|e| e.to_string())?;
        #[cfg(test)]
        std::thread::sleep(Duration::from_millis(
            SSH_START_DELAY_MS.load(Ordering::Relaxed),
        ));
        let mut p = pane.lock();
        if matches!(p.backend, Backend::Ended) {
            // It ended already, and the pane says so (on_shell): nothing to install.
            shell.close();
            return Ok(());
        }
        let held = std::mem::take(&mut p.held_replies);
        if !held.is_empty() {
            shell.write(&held);
        }
        p.backend = Backend::Ssh(shell);
        Ok(())
    }

    fn start_mosh(
        self: &Arc<Self>,
        session: &Session,
        session_id: u64,
        ip: IpAddr,
        pane: &Arc<Mutex<Pane>>,
        size: PaneSize,
    ) -> Result<(), BootstrapError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(BootstrapError::Failed("the connection is closing".into()));
        }
        let is_wg = self.has_wireguard();
        if is_wg && self.wg_tunnel.lock().is_none() {
            return Err(BootstrapError::Failed("wireguard tunnel closed".into()));
        }
        let opts = bootstrap::Options {
            server: self.target.mosh_server.clone(),
            ports: self.target.mosh_ports.clone(),
        };
        let exec = |line: &str| session.exec(line, EXEC_TIMEOUT).map_err(|e| e.to_string());
        let connect = bootstrap::start(&exec, &opts)?;
        let rt_handle = {
            if self.closed.load(Ordering::SeqCst) {
                None
            } else {
                self.mosh_rt.lock().as_ref().map(|rt| rt.handle().clone())
            }
        };
        let Some(rt_handle) = rt_handle else {
            if let Some(pid) = connect.pid {
                kill_with_timeout(session, &[pid], Duration::from_secs(2));
            }
            return Err(BootstrapError::Failed("the connection is closing".into()));
        };
        let wg_tunnel = if is_wg {
            let Some(tunnel) = self.wg_tunnel.lock().clone() else {
                if let Some(pid) = connect.pid {
                    kill_with_timeout(session, &[pid], Duration::from_secs(2));
                }
                return Err(BootstrapError::Failed("wireguard tunnel closed".into()));
            };
            Some(tunnel)
        } else {
            None
        };
        let id = pane.lock().id;
        let me = Arc::downgrade(self);
        let (answered, answer) = std::sync::mpsc::sync_channel(1);
        let mut p = pane.lock();
        let initial = p.term.serialize_state();
        let peer_addr = SocketAddr::new(ip, connect.port);
        let on_event = move |ev| {
            if ev == MoshEvent::Status(Status::Connected) {
                let _ = answered.try_send(());
            }
            if let Some(me) = me.upgrade() {
                me.on_mosh(id, ev);
            }
        };
        let started = match wg_tunnel {
            Some(tunnel) => MoshSession::start_wg(
                &rt_handle,
                tunnel,
                peer_addr,
                connect.key,
                (size.cols, size.rows),
                on_event,
            ),
            None => MoshSession::start(
                &rt_handle,
                peer_addr,
                connect.key,
                (size.cols, size.rows),
                on_event,
            ),
        };
        let mosh = match started {
            Ok(m) => m,
            Err(e) => {
                // The server started, detached, and would never hear from us.
                drop(p);
                kill(session, &connect.pid.into_iter().collect::<Vec<_>>());
                return Err(BootstrapError::Failed(format!("udp: {e}")));
            }
        };
        if self.closed.load(Ordering::SeqCst) {
            drop(p);
            mosh.close();
            if let Some(pid) = connect.pid {
                kill_with_timeout(session, &[pid], Duration::from_secs(2));
            }
            return Err(BootstrapError::Failed("the connection is closing".into()));
        }
        p.backend = Backend::Mosh {
            session: mosh,
            pid: connect.pid,
            origin_session_id: session_id,
            current: 0,
            snapshots: BTreeMap::from([(0, initial)]),
            status: Status::Connecting,
        };
        // The session's events need the pane while this waits.
        drop(p);
        if answer.recv_timeout(MOSH_ANSWER).is_ok() {
            return Ok(());
        }
        let backend = std::mem::replace(&mut pane.lock().backend, Backend::Starting);
        if let Some((pid, origin_id)) = end_backend(backend)
            && origin_id == session_id
        {
            kill(session, &[pid]);
        }
        Err(BootstrapError::Failed(format!(
            "no answer from mosh-server over UDP (port {}) within {} s; a firewall may block it",
            connect.port,
            MOSH_ANSWER.as_secs()
        )))
    }

    /// Takes care of what the pane's terminal wants done: its replies to the host (ssh only:
    /// mosh-server answers terminal queries itself), title, bell, clipboard and notifications.
    fn drain(&self, p: &mut Pane) {
        let mut info = false;
        for ev in p.term.drain_events() {
            match ev {
                TermEvent::PtyWrite(bytes) => match &p.backend {
                    Backend::Ssh(shell) => shell.write(&bytes),
                    Backend::Starting => p.held_replies.extend(bytes),
                    // mosh-server answers terminal queries itself.
                    Backend::Mosh { .. } | Backend::Ended => {}
                },
                TermEvent::Title(_) => info = true,
                TermEvent::Bell => self.event(Event::Bell { pane: p.id }),
                TermEvent::ClipboardStore(text) => {
                    self.event(Event::ClipboardStore { pane: p.id, text })
                }
                TermEvent::ClipboardLoad => self.event(Event::ClipboardRequest { pane: p.id }),
                TermEvent::Notify { title, body } => self.event(Event::Notify {
                    pane: p.id,
                    title,
                    body,
                    permission: None,
                    sound: None,
                }),
                _ => {}
            }
        }
        if info {
            self.emit_pane_info(p);
        }
    }

    fn on_shell(&self, id: PaneId, ev: ShellEvent) {
        let Some(pane) = self.pane(id) else {
            return;
        };
        match ev {
            ShellEvent::Data(data) => {
                let mut p = pane.lock();
                p.term.advance(&data);
                if p.subscribed {
                    self.event(Event::Output { pane: id, data });
                }
                self.drain(&mut p);
            }
            ShellEvent::Exit(Some(code)) => {
                {
                    let mut p = pane.lock();
                    p.alive = false;
                    p.exit_code = Some(code as i32);
                    p.backend = Backend::Ended;
                }
                self.event(Event::PaneExited {
                    pane: id,
                    code: Some(code as i32),
                });
                self.panes.lock().remove(&id);
                self.idempotency.invalidate_pane(id);
                self.event(Event::PaneClosed { pane: id });
            }
            ShellEvent::Exit(None) => {
                // The connection went away (the app slept): keep the pane, say so.
                let mut p = pane.lock();
                if matches!(p.backend, Backend::Ended) {
                    return;
                }
                p.alive = false;
                p.backend = Backend::Ended;
                let note = b"\r\n\x1b[2m[connection lost]\x1b[0m\r\n".to_vec();
                p.term.advance(&note);
                if p.subscribed {
                    self.event(Event::Output {
                        pane: id,
                        data: note,
                    });
                }
                self.event(Event::PaneExited {
                    pane: id,
                    code: None,
                });
                self.emit_pane_info(&p);
            }
        }
    }

    fn on_mosh(&self, id: PaneId, ev: MoshEvent) {
        let Some(pane) = self.pane(id) else {
            return;
        };
        let mut guard = pane.lock();
        let p = &mut *guard;
        let Backend::Mosh {
            current,
            snapshots,
            status,
            ..
        } = &mut p.backend
        else {
            return;
        };
        match ev {
            MoshEvent::Screen {
                old_num,
                new_num,
                oldest,
                bytes,
            } => {
                if old_num == *current {
                    p.term.advance(&bytes);
                    if p.subscribed {
                        self.event(Event::Output {
                            pane: id,
                            data: bytes,
                        });
                    }
                } else if let Some(snapshot) = snapshots.get(&old_num) {
                    // From an older screen than shown: rebuild, and send the app the result.
                    let mut term = new_terminal(p.term.size());
                    term.replay(snapshot);
                    term.advance(&bytes);
                    p.term = term;
                    if p.subscribed {
                        let state = p.term.serialize_state();
                        self.event(Event::Attach {
                            pane: id,
                            size: p.term.size(),
                            state,
                        });
                    }
                } else {
                    log::warn!("mosh: no screen {old_num} to apply a diff to");
                    return;
                }
                *current = new_num;
                snapshots.retain(|&n, _| n >= oldest);
                self.drain(p);
            }
            MoshEvent::Snapshot { num } => {
                if num == *current {
                    let state = p.term.serialize_state();
                    snapshots.insert(num, state);
                }
            }
            MoshEvent::Ended => {
                // The shell exited (mosh says no more): like an ssh shell's exit.
                p.alive = false;
                p.backend = Backend::Ended;
                drop(guard);
                self.event(Event::PaneExited {
                    pane: id,
                    code: None,
                });
                self.panes.lock().remove(&id);
                self.idempotency.invalidate_pane(id);
                self.event(Event::PaneClosed { pane: id });
            }
            MoshEvent::Status(s) => {
                if *status != s {
                    *status = s;
                    self.emit_pane_info(p);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod unit_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct CountingKey {
        public: Vec<u8>,
        signs: Arc<AtomicUsize>,
    }

    impl DeviceKey for CountingKey {
        fn public_sec1(&self) -> Vec<u8> {
            self.public.clone()
        }

        fn sign(&self, _data: &[u8]) -> Result<Vec<u8>, String> {
            self.signs.fetch_add(1, Ordering::SeqCst);
            Err("unexpected sign after cancel".into())
        }
    }

    #[test]
    fn dropping_direct_cancels_inflight_dial_race_and_blocks_subsequent_signs() {
        let signs = Arc::new(AtomicUsize::new(0));
        let real_key = thurm_ssh::testing::TestKey::new(9);
        let key: Arc<dyn DeviceKey> = Arc::new(CountingKey {
            public: real_key.public_sec1(),
            signs: signs.clone(),
        });

        let addrs: Vec<SocketAddr> = vec![
            "127.0.0.1:1".parse().unwrap(),
            "127.0.0.1:2".parse().unwrap(),
            "127.0.0.1:3".parse().unwrap(),
        ];
        let target = DirectTarget {
            host: "127.0.0.1".into(),
            port: 22,
            user: "me".into(),
            host_keys: vec![],
            mode: Mode::Ssh,
            mosh_server: None,
            mosh_ports: None,
            allow_tailscale_ssh: false,
            ssh_compression: None,
            wireguard: None,
        };
        let (ours, theirs) = UnixStream::pair().unwrap();
        let inner = Arc::new(Inner {
            target: target.clone(),
            auth: DirectAuth::from(AuthOptions {
                device_key: Some(key.clone()),
                ..Default::default()
            }),
            fd_backed: false,
            wg_tunnel: Mutex::new(None),
            wg_explicit: false,
            session: Mutex::new(SessionSlot {
                current: None,
                session_id: 1,
                ip: Some("127.0.0.1".parse().unwrap()),
                connecting: false,
            }),
            next_session_id: AtomicU64::new(2),
            session_ready: Condvar::new(),
            panes: Mutex::new(HashMap::new()),
            next_pane: AtomicU64::new(1),
            pane_uid: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            creating: Mutex::new(0),
            created: Condvar::new(),
            out: Mutex::new(theirs),
            wake_dns: Mutex::new(WakeDnsState::new()),
            idempotency: DirectIdempotencyCache::new(
                DIRECT_IDEMPOTENCY_MAX_ENTRIES,
                DIRECT_IDEMPOTENCY_TTL,
            ),
            has_server_thread: AtomicBool::new(false),
            shutdown_deadline: Mutex::new(None),
            shutdown_done: Mutex::new(false),
            shutdown_cv: Condvar::new(),
            mosh_rt: Mutex::new(None),
        });
        let _keep_ours = ours;
        let direct = Direct {
            inner: inner.clone(),
        };

        let cancel_flag = inner.wake_dns.lock().cancel_flag.clone();
        let gate = Arc::new(AuthGate::new_with_cancel(cancel_flag.clone()));
        inner.wake_dns.lock().active_gate = Some(gate.clone());

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let won = Arc::new(AtomicBool::new(false));
        let gate_for_dial = gate.clone();
        let won_for_dial = won.clone();
        let key_for_dial = key.clone();
        let release_for_dial = release_rx.clone();

        let race = std::thread::spawn(move || {
            race_candidates_with_cancel(
                "dual.example",
                &addrs,
                Duration::from_secs(5),
                won,
                gate,
                Some(cancel_flag),
                move |addr| {
                    let lease = DialAuthLease::new(gate_for_dial.clone(), won_for_dial.clone());
                    let racing = Arc::new(RacingKey::new(key_for_dial.clone(), lease));
                    if addr.port() == 1 {
                        let _ = started_tx.send(());
                        let _ = release_for_dial.lock().recv();
                    }
                    // Subsequent candidate attempts must bail out before invoking inner.sign().
                    let _ = racing.sign(b"payload");
                    Err::<(), _>(SessionError::Ssh(thurm_remote::SshError::Transient(
                        "aborted".into(),
                    )))
                },
                |_| {},
            )
        });

        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first dial never started");
        let start_drop = Instant::now();
        drop(direct);
        assert!(inner.closed.load(Ordering::SeqCst));

        // race_candidates_with_cancel must exit promptly without waiting for the 5s stagger.
        let res = race.join().unwrap();
        assert!(start_drop.elapsed() < Duration::from_secs(1));
        assert!(res.is_err());

        // Even after releasing the first blocked candidate, `sign` must never reach `CountingKey`.
        let _ = release_tx.send(());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(signs.load(Ordering::SeqCst), 0);

        // Single-address CancelKey must also reject signing after cancellation.
        let single_cancel = CancelKey {
            inner: key,
            cancel: Arc::new(AtomicBool::new(true)),
        };
        assert!(single_cancel.sign(b"after-drop").is_err());
        assert_eq!(signs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn direct_idempotency_dedup_fingerprint_error_ttl_and_concurrent_waiters() {
        let cache = DirectIdempotencyCache::new(2, Duration::from_secs(10));
        let req = CreatePane {
            command: Some(vec!["sh".into()]),
            size: PaneSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            ..Default::default()
        };
        let fp = DirectCreateFingerprint::from_request(&req);
        let calls = Arc::new(AtomicU64::new(0));
        let now = Mutex::new(Instant::now());

        let c = calls.clone();
        let p1 = cache
            .execute_at("k1".into(), fp.clone(), || *now.lock(), move || {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(101)
            })
            .unwrap();
        assert_eq!(p1, 101);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Size-only change on retry still hits cache.
        let mut rotated = req.clone();
        rotated.size = PaneSize {
            cols: 40,
            rows: 50,
            cell_width: 8,
            cell_height: 16,
        };
        let c = calls.clone();
        let p1_dup = cache
            .execute_at(
                "k1".into(),
                DirectCreateFingerprint::from_request(&rotated),
                || *now.lock(),
                move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(999)
                },
            )
            .unwrap();
        assert_eq!(p1_dup, 101);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Different semantic parameters must fail explicitly.
        let mut changed = req.clone();
        changed.cwd = Some("/tmp".into());
        let err = cache
            .execute_at(
                "k1".into(),
                DirectCreateFingerprint::from_request(&changed),
                || *now.lock(),
                || Ok(202),
            )
            .unwrap_err();
        assert!(err.contains("different CreatePane parameters"), "{err}");

        // Errors are never cached so retry succeeds.
        let err = cache
            .execute_at("retry".into(), fp.clone(), || *now.lock(), || {
                Err("transient ssh error".into())
            })
            .unwrap_err();
        assert_eq!(err, "transient ssh error");
        let ok = cache
            .execute_at("retry".into(), fp.clone(), || *now.lock(), || Ok(102))
            .unwrap();
        assert_eq!(ok, 102);

        // LRU eviction at max_entries=2: k1 is still cached and touched -> retry is oldest and evicted by k3.
        let k1_cached = cache
            .execute_at("k1".into(), fp.clone(), || *now.lock(), || {
                panic!("k1 must still be cached at capacity")
            })
            .unwrap();
        assert_eq!(k1_cached, 101);
        let p3 = cache
            .execute_at("k3".into(), fp.clone(), || *now.lock(), || Ok(103))
            .unwrap();
        assert_eq!(p3, 103);
        let k1_still_cached = cache
            .execute_at("k1".into(), fp.clone(), || *now.lock(), || {
                panic!("k1 must survive k3 eviction after being touched")
            })
            .unwrap();
        assert_eq!(k1_still_cached, 101);
        let retry_new = cache
            .execute_at("retry".into(), fp.clone(), || *now.lock(), || Ok(104))
            .unwrap();
        assert_eq!(retry_new, 104);

        // TTL expiry allows clean recreation.
        *now.lock() += Duration::from_secs(11);
        let p3_after_ttl = cache
            .execute_at("k3".into(), fp.clone(), || *now.lock(), || Ok(105))
            .unwrap();
        assert_eq!(p3_after_ttl, 105);

        // Concurrent duplicate acquires Waiter synchronously before spawning.
        let t = *now.lock();
        let DirectAcquireOutcome::Leader(slot) = cache.acquire_at("conc", &fp, t).unwrap() else {
            panic!("expected Leader");
        };
        let guard = DirectInFlightGuard {
            cache: &cache,
            key: "conc".into(),
            fingerprint: fp.clone(),
            slot: slot.clone(),
            armed: true,
        };
        let DirectAcquireOutcome::Waiter(waiter_slot) = cache.acquire_at("conc", &fp, t).unwrap()
        else {
            panic!("expected Waiter");
        };
        let waiter = std::thread::spawn(move || waiter_slot.wait_timeout(Duration::from_secs(5)));
        assert_eq!(guard.complete(Ok(106), t).unwrap(), 106);
        assert_eq!(waiter.join().unwrap().unwrap(), 106);

        // Invalidation and defense-in-depth liveness check prevent closed-pane replay.
        let k_live = cache
            .execute("live-k".into(), fp.clone(), || Ok(201))
            .unwrap();
        assert_eq!(k_live, 201);
        cache.invalidate_pane(201);
        let k_recreated = cache
            .execute("live-k".into(), fp.clone(), || Ok(202))
            .unwrap();
        assert_eq!(k_recreated, 202);
        let k_stale_liveness = cache
            .execute_live("live-k".into(), fp, |id| id != 202, || Ok(203))
            .unwrap();
        assert_eq!(k_stale_liveness, 203);
    }

    #[test]
    fn direct_serve_supports_create_pane_idempotent_over_wire() {
        let key = thurm_ssh::testing::TestKey::new(10);
        let server = thurm_ssh::testing::serve(&key);
        let t = thurm_ssh::testing::target(&server);
        let direct_target = DirectTarget {
            host: t.host,
            port: t.port,
            user: t.user,
            host_keys: t.host_keys,
            mode: Mode::Ssh,
            mosh_server: None,
            mosh_ports: None,
            allow_tailscale_ssh: false,
            ssh_compression: None,
            wireguard: None,
        };
        let (stream, _direct) = crate::serve(direct_target, key).unwrap();
        let client = thurm_client::Client::from_stream(
            stream,
            "ios-direct-test",
            false,
            &[thurm_proto::CAP_MOBILE, thurm_proto::CAP_IDEMPOTENCY],
            |_| {},
            || {},
        )
        .unwrap();
        assert!(client.has_capability(CAP_IDEMPOTENCY));

        let pane_req = CreatePane {
            size: PaneSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            ..Default::default()
        };

        // Invalid key rejected immediately.
        let err = client
            .request(Request::CreatePaneIdempotent {
                pane: pane_req.clone(),
                idempotency_key: Some("   ".into()),
            })
            .unwrap_err();
        assert!(err.to_string().contains("idempotency_key"), "{err}");

        // Valid idempotency_key creates once and replays the exact PaneId.
        let Response::PaneCreated { pane: p1 } = client
            .request(Request::CreatePaneIdempotent {
                pane: pane_req.clone(),
                idempotency_key: Some("direct-key-1".into()),
            })
            .unwrap()
        else {
            panic!("expected PaneCreated");
        };
        let Response::PaneCreated { pane: p1_dup } = client
            .request(Request::CreatePaneIdempotent {
                pane: pane_req.clone(),
                idempotency_key: Some("direct-key-1".into()),
            })
            .unwrap()
        else {
            panic!("expected PaneCreated");
        };
        assert_eq!(p1, p1_dup);

        // Reuse with different command fails explicitly.
        let mut diff = pane_req.clone();
        diff.cwd = Some("/tmp".into());
        let err = client
            .request(Request::CreatePaneIdempotent {
                pane: diff,
                idempotency_key: Some("direct-key-1".into()),
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("different CreatePane parameters"),
            "{err}"
        );

        let Response::Panes(panes) = client.request(Request::ListPanes).unwrap() else {
            panic!("expected Panes");
        };
        assert_eq!(panes.len(), 1);

        // Closing the pane invalidates its idempotency entry so a retry creates a fresh pane.
        let _ = client.request(Request::ClosePane { pane: p1 }).unwrap();
        let Response::PaneCreated { pane: p2 } = client
            .request(Request::CreatePaneIdempotent {
                pane: pane_req,
                idempotency_key: Some("direct-key-1".into()),
            })
            .unwrap()
        else {
            panic!("expected PaneCreated");
        };
        assert_ne!(p2, p1);
        let Response::Panes(panes_after) = client.request(Request::ListPanes).unwrap() else {
            panic!("expected Panes");
        };
        assert_eq!(panes_after.len(), 1);
        assert_eq!(panes_after[0].id, p2);
    }

    #[test]
    fn direct_pane_uid_differs_across_successive_sessions_reusing_pane_id() {
        let key = thurm_ssh::testing::TestKey::new(11);
        let server = thurm_ssh::testing::serve(&key);
        let make_target = || {
            let t = thurm_ssh::testing::target(&server);
            DirectTarget {
                host: t.host,
                port: t.port,
                user: t.user,
                host_keys: t.host_keys,
                mode: Mode::Ssh,
                mosh_server: None,
                mosh_ports: None,
                allow_tailscale_ssh: false,
                ssh_compression: None,
                wireguard: None,
            }
        };
        let pane_req = CreatePane {
            size: PaneSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            ..Default::default()
        };

        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        let (stream1, _direct1) = crate::serve(make_target(), key.clone()).unwrap();
        let client1 = thurm_client::Client::from_stream(
            stream1,
            "direct-uid-1",
            false,
            &[CAP_PANE_UID],
            move |ev| {
                let _ = ev_tx.send(ev);
            },
            || {},
        )
        .unwrap();
        assert!(client1.has_capability(CAP_PANE_UID));
        let Response::PaneCreated { pane: p1 } =
            client1.request(Request::CreatePane(pane_req.clone())).unwrap()
        else {
            panic!("expected PaneCreated");
        };
        assert_eq!(p1, 1);
        let Response::PaneIdentity(ident1) =
            client1.request(Request::PaneInfo { pane: p1 }).unwrap()
        else {
            panic!("expected Response::PaneIdentity");
        };
        assert!(thurm_proto::is_valid_pane_uid(&ident1.uid));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_creation_identity = false;
        while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
            match ev_rx.recv_timeout(rem) {
                Ok(Event::PaneIdentity(ev_ident)) if ev_ident.info.id == p1 => {
                    assert_eq!(
                        ev_ident.uid, ident1.uid,
                        "direct creation PaneIdentity event must carry the same UID as PaneInfo reply"
                    );
                    saw_creation_identity = true;
                    break;
                }
                Ok(Event::PaneInfo(ev_info)) if ev_info.id == p1 => {
                    panic!(
                        "opted-in direct client must receive Event::PaneIdentity instead of legacy Event::PaneInfo"
                    );
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert!(
            saw_creation_identity,
            "expected Event::PaneIdentity for created direct pane {p1}"
        );

        // Second successive direct SSH client also allocates pane ID 1, with a distinct UID.
        let (stream2, _direct2) = crate::serve(make_target(), key).unwrap();
        let client2 = thurm_client::Client::from_stream(
            stream2,
            "direct-uid-2",
            false,
            &[CAP_PANE_UID],
            |_| {},
            || {},
        )
        .unwrap();
        let Response::PaneCreated { pane: p2 } =
            client2.request(Request::CreatePane(pane_req)).unwrap()
        else {
            panic!("expected PaneCreated");
        };
        assert_eq!(p2, 1);
        let Response::PanesWithIdentity(list2) = client2.request(Request::ListPanes).unwrap()
        else {
            panic!("expected Response::PanesWithIdentity");
        };
        assert_eq!(list2.len(), 1);
        assert_eq!(list2[0].info.id, 1);
        assert!(thurm_proto::is_valid_pane_uid(&list2[0].uid));
        assert_ne!(
            list2[0].uid, ident1.uid,
            "successive direct sessions reusing pane ID 1 must mint distinct UIDs"
        );
    }

    #[test]
    fn direct_pane_identity_preserves_osc_shell_title_distinct_from_fallback() {
        let mut pane = Pane {
            id: 1,
            uid: "0123456789abcdef0123456789abcdef".into(),
            term: new_terminal(PaneSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            }),
            backend: Backend::Starting,
            subscribed: false,
            alive: true,
            exit_code: None,
            held_replies: Vec::new(),
        };
        let fallback = pane.identity("user@host");
        assert_eq!(fallback.info.title, "user@host");
        assert_eq!(fallback.shell_title, None);

        pane.term.advance(b"\x1b]2;vim Cargo.toml\x07");
        let titled = pane.identity("user@host");
        assert_eq!(titled.info.title, "vim Cargo.toml");
        assert_eq!(titled.shell_title.as_deref(), Some("vim Cargo.toml"));
        assert_eq!(titled.uid, "0123456789abcdef0123456789abcdef");
    }
}
