//! In-process Iroh peer-to-peer QUIC ingress listener managed by [`crate::daemon::Daemon`].
//!
//! Runs a `thurm_iroh::IrohServerHandle` that authenticates peers by Ed25519 `EndpointId` in
//! `EndpointHooks::after_handshake` before streams reach the daemon, merges static
//! `[iroh.listen.peers]` with daemon-owned paired peers in `<data_dir>/iroh-peers.json`, and
//! hands accepted [`thurm_iroh::IrohStream`]s to [`crate::server::handle_iroh_client`] under the
//! shared [`ClientSlot`] connection cap.

use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use crossbeam_channel::RecvTimeoutError;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use thurm_config::{IROH_MAX_LISTEN_PEERS, IrohListenConfig};
use thurm_iroh::{
    IrohAcceptStream, IrohServerConfig, IrohServerHandle, PeerId, PeerMeta, PeerSource, SecretKey,
};
use thurm_proto::{IrohPeerInfo, IrohStatus, Principal, PrincipalKind};
use zeroize::Zeroizing;

use crate::daemon::Daemon;
use crate::iroh_helper::{
    HelperConfigureError, HelperPeer, HelperSupervisor, HelperWant, IrohHandoff, OwnedIrohHandoff,
    encode_secret_key_hex,
};
use crate::server::{ClientSlot, MAX_ACTIVE_CLIENTS};

const MAX_KEY_FILE_BYTES: usize = 4096;
const MAX_PEERS_FILE_BYTES: usize = 64 * 1024;
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(250);
const DEFAULT_KEY_FILE: &str = "iroh.key";
const PEERS_FILE: &str = "iroh-peers.json";
const PEERS_LOCK_FILE: &str = ".iroh-peers.lock";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct StoredPeer {
    name: String,
    endpoint_id: String,
}

struct ActiveIroh {
    fingerprint: [u8; 32],
    handle: Arc<IrohServerHandle>,
    configured_relay_url: Option<String>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct IrohState {
    enabled: bool,
    active: Option<ActiveIroh>,
    helper_fingerprint: Option<[u8; 32]>,
    helper_configured_relay_url: Option<String>,
    min_accepted_generation: u64,
    config_peers: Vec<PeerMeta>,
    paired_peers: Vec<PeerMeta>,
    paired_loaded: bool,
    last_error: Option<String>,
    disable_relay: bool,
    suspended_for_upgrade: bool,
}

/// Result of revoking paired Iroh peers by name.
pub struct IrohRevokeResult {
    pub status: IrohStatus,
    /// Number of paired entries removed from `iroh-peers.json`.
    pub removed_paired_count: usize,
    /// Revoked `PeerId`s that are no longer allowed by static `[iroh.listen.peers]` either
    /// (and therefore must have active daemon sessions disconnected).
    pub disconnected_ids: Vec<PeerId>,
    /// `PeerId`s whose pairing was removed, but that remain allowlisted by static
    /// `[[iroh.listen.peers]]`.
    pub still_statically_allowed: Vec<PeerId>,
    /// Set when `renameat` published the updated `iroh-peers.json` on disk (so live state was
    /// reconciled), but directory `fsync` failed and crash durability is unconfirmed.
    pub durability_error: Option<String>,
}

enum DisconnectPolicy {
    AllIroh,
    RetiredIroh { before_gen: u64 },
    NotIn(HashSet<String>),
}

/// Manages the lifecycle of `[iroh.listen]` and daemon-owned paired peers inside `thurmd`.
///
/// In production (`new_isolated`), runs the QUIC/TLS/Tokio endpoint inside an isolated child
/// process (`thurmd --iroh-helper`) communicating over private inherited sockets with `SCM_RIGHTS`
/// stream handoff. Unit tests can use [`Self::new_in_dir`] for deterministic in-process execution.
pub struct IrohServer {
    daemon: Arc<OnceLock<Weak<Daemon>>>,
    active_clients: Arc<AtomicUsize>,
    data_dir: PathBuf,
    next_generation: AtomicU64,
    lifecycle: Arc<Mutex<IrohState>>,
    helper_ops: Mutex<()>,
    helper: Option<Arc<HelperSupervisor>>,
    /// Set in production when locating the `thurmd` helper executable fails; ensures we fail
    /// closed instead of silently starting an in-process QUIC listener in the PTY-owning daemon.
    helper_unavailable_error: Option<String>,
}

impl IrohServer {
    /// Creates an in-process [`IrohServer`] storing its default key and paired-peer registry under
    /// [`thurm_config::config_dir`] (`~/.config/thurm`).
    #[allow(dead_code)]
    pub fn new(active_clients: Arc<AtomicUsize>) -> Self {
        Self::new_in_dir(active_clients, thurm_config::config_dir())
    }

    /// Creates an in-process [`IrohServer`] rooted at `data_dir` (for isolated tests or custom
    /// config dirs).
    pub fn new_in_dir(active_clients: Arc<AtomicUsize>, data_dir: PathBuf) -> Self {
        Self {
            daemon: Arc::new(OnceLock::new()),
            active_clients,
            data_dir,
            next_generation: AtomicU64::new(1),
            lifecycle: Arc::new(Mutex::new(IrohState::default())),
            helper_ops: Mutex::new(()),
            helper: None,
            helper_unavailable_error: None,
        }
    }

    /// Creates an isolated [`IrohServer`] in a fail-closed state when the helper binary could not
    /// be resolved, reporting `lookup_error` via [`Self::configure`] and [`Self::status`] without
    /// binding an in-process QUIC listener.
    #[allow(dead_code)]
    pub fn new_isolated_unavailable(
        active_clients: Arc<AtomicUsize>,
        data_dir: PathBuf,
        lookup_error: String,
    ) -> Self {
        Self {
            daemon: Arc::new(OnceLock::new()),
            active_clients,
            data_dir,
            next_generation: AtomicU64::new(1),
            lifecycle: Arc::new(Mutex::new(IrohState::default())),
            helper_ops: Mutex::new(()),
            helper: None,
            helper_unavailable_error: Some(lookup_error),
        }
    }

    /// Creates an [`IrohServer`] backed by an isolated `thurmd --iroh-helper` child process.
    #[allow(dead_code)]
    pub fn new_isolated(
        active_clients: Arc<AtomicUsize>,
        data_dir: PathBuf,
        helper_exe: PathBuf,
    ) -> Self {
        Self::new_isolated_with_backoff(
            active_clients,
            data_dir,
            helper_exe,
            Duration::from_secs(1),
        )
    }

    /// Creates an isolated [`IrohServer`] with a custom initial crash-restart backoff (used by
    /// integration tests to verify fast auto-recovery after `SIGKILL`).
    #[allow(dead_code)]
    pub fn new_isolated_with_backoff(
        active_clients: Arc<AtomicUsize>,
        data_dir: PathBuf,
        helper_exe: PathBuf,
        initial_backoff: Duration,
    ) -> Self {
        let daemon_slot = Arc::new(OnceLock::<Weak<Daemon>>::new());
        let lifecycle = Arc::new(Mutex::new(IrohState::default()));
        let cb_daemon = Arc::clone(&daemon_slot);
        let cb_clients = Arc::clone(&active_clients);
        let cb_lifecycle = Arc::clone(&lifecycle);
        let supervisor = HelperSupervisor::with_backoff(
            helper_exe,
            initial_backoff,
            move |stream, generation| {
                let allowed = {
                    let state = cb_lifecycle.lock();
                    state.enabled
                        && !state.suspended_for_upgrade
                        && generation >= state.min_accepted_generation
                        && is_peer_allowed(&state, &stream.peer_id())
                };
                if !allowed {
                    log::warn!(
                        "rejecting stale or unauthorized iroh helper stream from {}",
                        stream.peer_id()
                    );
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    return;
                }
                let Some(weak) = cb_daemon.get() else {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    return;
                };
                let _ = dispatch_accepted_stream(weak, &cb_clients, stream, generation);
            },
        );
        Self {
            daemon: daemon_slot,
            active_clients,
            data_dir,
            next_generation: AtomicU64::new(1),
            lifecycle,
            helper_ops: Mutex::new(()),
            helper: Some(supervisor),
            helper_unavailable_error: None,
        }
    }

    pub fn bind_daemon(&self, daemon: &Arc<Daemon>) {
        let _ = self.daemon.set(Arc::downgrade(daemon));
    }

    #[allow(dead_code)]
    pub fn is_isolated(&self) -> bool {
        self.helper.is_some() || self.helper_unavailable_error.is_some()
    }

    /// Pauses stream reception & crash restarts, quiesces any already-committed stream dispatch,
    /// and returns owned `FD_CLOEXEC` duplicates of the helper sockets for an in-place `SIGUSR2`
    /// upgrade (when `carry_helper` is `true` and an isolated helper is running).
    pub fn begin_upgrade_handoff(&self, carry_helper: bool) -> Option<OwnedIrohHandoff> {
        if let Some(sup) = self.helper.as_ref() {
            // Pause and quiesce committed stream dispatches BEFORE setting
            // `suspended_for_upgrade` (and without holding `self.lifecycle` during the wait) so
            // any already-dequeued stream finishes dispatching cleanly and any later stream stays
            // queued in the kernel socket buffer for the adopted image.
            let handoff = if carry_helper {
                sup.prepare_upgrade_handoff()
            } else {
                sup.pause_stream_rx_for_upgrade();
                None
            };
            self.lifecycle.lock().suspended_for_upgrade = true;
            return handoff;
        }
        None
    }

    /// Adopts an isolated helper process handed over across a `SIGUSR2` in-place upgrade.
    pub fn adopt(&self, handoff: IrohHandoff) {
        if let Some(sup) = self.helper.as_ref() {
            sup.adopt(handoff);
        } else {
            crate::iroh_helper::close_handoff_fds(handoff);
        }
    }

    #[cfg(test)]
    pub fn is_running(&self) -> bool {
        if let Some(sup) = self.helper.as_ref() {
            return sup.is_running();
        }
        self.lifecycle.lock().active.is_some()
    }

    #[cfg(test)]
    pub fn local_addr(&self) -> Option<thurm_iroh::EndpointAddr> {
        if let Some(sup) = self.helper.as_ref() {
            let st = sup.status();
            let ep_id = st.endpoint_id.as_deref()?;
            let peer_id = PeerId::from_str(ep_id).ok()?;
            let mut addrs: Vec<thurm_iroh::TransportAddr> = st
                .local_addrs
                .iter()
                .filter_map(|s| s.parse::<std::net::SocketAddr>().ok())
                .map(thurm_iroh::TransportAddr::Ip)
                .collect();
            if let Some(ref relay) = st.relay_url
                && let Ok(url) = relay.parse()
            {
                addrs.push(thurm_iroh::TransportAddr::Relay(url));
            }
            return Some(thurm_iroh::EndpointAddr::from_parts(peer_id.into(), addrs));
        }
        self.lifecycle
            .lock()
            .active
            .as_ref()
            .map(|a| a.handle.addr())
    }

    /// Configures `[iroh.listen]`.
    ///
    /// Fails closed: any validation, key-file, peers-file, bind, or thread-spawn error stops any
    /// previously active listener and records the error in [`Self::status`].
    ///
    /// When the endpoint settings (secret key, relay URL, discovery mode) are unchanged and the
    /// listener is already running, updates the live [`PeerGate`] allowlist in place without
    /// restarting the QUIC endpoint.
    pub fn configure(&self, cfg: &IrohListenConfig) -> Result<(), String> {
        let disable_relay = self.lifecycle.lock().disable_relay;
        if let Some(err) = self.helper_unavailable_error.as_ref() {
            let mut state = self.lifecycle.lock();
            state.enabled = cfg.enabled;
            state.config_peers = parse_config_peers_best_effort(&cfg.peers);
            if cfg.enabled {
                state.last_error = Some(err.clone());
                return Err(err.clone());
            }
            state.last_error = None;
            return Ok(());
        }
        if let Some(sup) = self.helper.as_ref() {
            let (res, disconnect) = self.configure_isolated(sup, cfg, disable_relay);
            self.apply_disconnect_policy(disconnect);
            return res;
        }
        let (res, disconnect) = {
            let mut state = self.lifecycle.lock();
            self.configure_locked(&mut state, cfg, disable_relay)
        };
        self.apply_disconnect_policy(disconnect);
        res
    }

    /// Test-only helper that configures the listener with `disable_relay = true` so integration
    /// tests run deterministically offline over loopback without touching external relays.
    #[cfg(test)]
    pub fn configure_offline(&self, cfg: &IrohListenConfig) -> Result<(), String> {
        self.lifecycle.lock().disable_relay = true;
        if let Some(err) = self.helper_unavailable_error.as_ref() {
            let mut state = self.lifecycle.lock();
            state.enabled = cfg.enabled;
            state.config_peers = parse_config_peers_best_effort(&cfg.peers);
            if cfg.enabled {
                state.last_error = Some(err.clone());
                return Err(err.clone());
            }
            state.last_error = None;
            return Ok(());
        }
        if let Some(sup) = self.helper.as_ref() {
            let (res, disconnect) = self.configure_isolated(sup, cfg, true);
            self.apply_disconnect_policy(disconnect);
            return res;
        }
        let (res, disconnect) = {
            let mut state = self.lifecycle.lock();
            self.configure_locked(&mut state, cfg, true)
        };
        self.apply_disconnect_policy(disconnect);
        res
    }

    /// Prepares the Iroh listener for an in-place upgrade handoff.
    ///
    /// In isolated helper mode, keeps the helper process alive (paused via
    /// [`Self::begin_upgrade_handoff`]). In in-process mode, stops the local listener and
    /// disconnects active Iroh clients.
    pub fn suspend_for_upgrade(&self) {
        if let Some(sup) = self.helper.as_ref() {
            sup.pause_stream_rx_for_upgrade();
            self.lifecycle.lock().suspended_for_upgrade = true;
            return;
        }
        if self.helper_unavailable_error.is_some() {
            self.lifecycle.lock().suspended_for_upgrade = true;
            return;
        }
        {
            let mut state = self.lifecycle.lock();
            state.suspended_for_upgrade = true;
            stop_active(&mut state.active);
        }
        self.apply_disconnect_policy(DisconnectPolicy::AllIroh);
    }

    /// Clears the upgrade-suspension flag after an aborted upgrade and re-applies `cfg`.
    pub fn resume_after_upgrade_abort(&self, cfg: &IrohListenConfig) -> Result<(), String> {
        let disable_relay = {
            let mut state = self.lifecycle.lock();
            state.suspended_for_upgrade = false;
            state.disable_relay
        };
        if self.helper_unavailable_error.is_some() {
            return self.configure(cfg);
        }
        if let Some(sup) = self.helper.as_ref() {
            sup.resume_after_upgrade_abort();
            let (res, disconnect) = self.configure_isolated(sup, cfg, disable_relay);
            self.apply_disconnect_policy(disconnect);
            return res;
        }
        let (res, disconnect) = {
            let mut state = self.lifecycle.lock();
            self.configure_locked(&mut state, cfg, disable_relay)
        };
        self.apply_disconnect_policy(disconnect);
        res
    }

    fn configure_isolated(
        &self,
        sup: &Arc<HelperSupervisor>,
        cfg: &IrohListenConfig,
        disable_relay: bool,
    ) -> (Result<(), String>, DisconnectPolicy) {
        let _ops = self.helper_ops.lock();
        {
            let mut state = self.lifecycle.lock();
            state.enabled = cfg.enabled;
            if state.suspended_for_upgrade {
                return (Ok(()), DisconnectPolicy::NotIn(HashSet::new()));
            }
            if !cfg.enabled {
                state.helper_fingerprint = None;
                state.helper_configured_relay_url = None;
                state.config_peers = parse_config_peers_best_effort(&cfg.peers);
                state.last_error = None;
            }
        }
        if !cfg.enabled {
            sup.stop();
            return (Ok(()), DisconnectPolicy::AllIroh);
        }

        let prepared = match self.prepare_enabled_inputs(cfg, disable_relay) {
            Ok(p) => p,
            Err(e) => {
                sup.stop();
                let mut state = self.lifecycle.lock();
                state.helper_fingerprint = None;
                state.helper_configured_relay_url = None;
                state.config_peers = parse_config_peers_best_effort(&cfg.peers);
                state.last_error = Some(e.clone());
                return (Err(e), DisconnectPolicy::AllIroh);
            }
        };

        let helper_peers: Vec<HelperPeer> =
            prepared.merged.iter().map(HelperPeer::from_meta).collect();
        let same_running = {
            let state = self.lifecycle.lock();
            state.helper_fingerprint == Some(prepared.fingerprint) && sup.is_running()
        };
        if same_running {
            match sup.set_peers(helper_peers.clone()) {
                Ok(()) => {
                    let mut state = self.lifecycle.lock();
                    state.config_peers = prepared.config_peers;
                    state.paired_peers = prepared.paired_peers;
                    state.paired_loaded = true;
                    state.last_error = None;
                    return (Ok(()), DisconnectPolicy::NotIn(prepared.allowed_nodes));
                }
                Err(e) => {
                    log::warn!("iroh helper set_peers failed, reconfiguring helper: {e}");
                }
            }
        }

        let generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
        let want = HelperWant {
            secret_key_hex: encode_secret_key_hex(&prepared.secret_key),
            relay_url: prepared.relay_url.clone(),
            discovery: cfg.discovery,
            disable_relay,
            peers: helper_peers,
            generation,
        };
        // Publish allowlist & generation before helper starts accepting so immediate dials pass.
        {
            let mut state = self.lifecycle.lock();
            state.config_peers = prepared.config_peers;
            state.paired_peers = prepared.paired_peers;
            state.paired_loaded = true;
            state.min_accepted_generation = generation;
            state.helper_configured_relay_url = prepared.relay_url;
        }
        match sup.configure(want) {
            Ok(outcome) => {
                log::info!(
                    "iroh helper active (endpoint_id={}, reused={})",
                    outcome.status.endpoint_id.as_deref().unwrap_or("unknown"),
                    outcome.in_place_reused
                );
                {
                    let mut state = self.lifecycle.lock();
                    if outcome.in_place_reused
                        && let Some(prev_gen) = outcome.previous_generation
                    {
                        // Admit streams that were queued during an in-place SIGUSR2 handoff on the
                        // reused endpoint; parent allowlist is already installed above.
                        state.min_accepted_generation = prev_gen.min(generation);
                    }
                    state.helper_fingerprint = Some(prepared.fingerprint);
                    state.last_error = None;
                }
                sup.resume_stream_rx();
                let disconnect = if outcome.in_place_reused {
                    DisconnectPolicy::NotIn(prepared.allowed_nodes)
                } else {
                    DisconnectPolicy::RetiredIroh {
                        before_gen: generation,
                    }
                };
                (Ok(()), disconnect)
            }
            Err(HelperConfigureError::ConfigRejected(e)) => {
                sup.stop();
                let mut state = self.lifecycle.lock();
                state.helper_fingerprint = None;
                state.last_error = Some(e.clone());
                (Err(e), DisconnectPolicy::AllIroh)
            }
            Err(HelperConfigureError::TransportOrExit(e)) => {
                // Keep crash recovery armed (scheduled inside `HelperSupervisor::configure`)
                // instead of calling `sup.stop()`, which would clear `want`.
                // Transient transport/spawn errors are recorded in `HelperSupervisor`'s status so
                // `status().error` clears automatically once supervised recovery succeeds.
                let mut state = self.lifecycle.lock();
                state.helper_fingerprint = None;
                state.last_error = None;
                (
                    Err(e),
                    DisconnectPolicy::RetiredIroh {
                        before_gen: generation,
                    },
                )
            }
        }
    }

    fn prepare_enabled_inputs(
        &self,
        cfg: &IrohListenConfig,
        disable_relay: bool,
    ) -> Result<PreparedEnabledInputs, String> {
        thurm_config::validate_iroh_listen(cfg)?;

        let secret_key = match cfg.secret_key_file.as_deref() {
            Some(path) => read_secret_key_path(path)?,
            None => load_or_create_default_key(&self.data_dir)?,
        };

        let relay_url = match cfg.relay_url.as_deref() {
            Some(raw) => Some(thurm_config::validate_iroh_relay_url(raw)?),
            None => None,
        };

        let mut config_peers = Vec::with_capacity(cfg.peers.len());
        for (idx, peer) in cfg.peers.iter().enumerate() {
            let id = PeerId::from_str(peer.endpoint_id.trim())
                .map_err(|e| format!("iroh.listen.peers[{idx}].endpoint_id: {e}"))?;
            let name = peer
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            config_peers.push(PeerMeta {
                id,
                name,
                source: PeerSource::Config,
            });
        }

        let paired_peers = read_paired_peers(&self.data_dir)?;
        let merged = merge_peers(&config_peers, &paired_peers);
        let allowed_nodes: HashSet<String> = merged.iter().map(|p| p.id.to_string()).collect();
        let fingerprint = fingerprint_endpoint(
            &secret_key,
            relay_url.as_deref(),
            cfg.discovery,
            disable_relay,
        );

        Ok(PreparedEnabledInputs {
            secret_key,
            relay_url,
            config_peers,
            paired_peers,
            merged,
            allowed_nodes,
            fingerprint,
        })
    }

    fn apply_disconnect_policy(&self, policy: DisconnectPolicy) {
        let Some(daemon) = self.daemon.get().and_then(Weak::upgrade) else {
            return;
        };
        let clients: Vec<_> = daemon.clients.lock().values().cloned().collect();
        for c in clients {
            let should_drop = c.principal.lock().as_ref().is_some_and(|p| {
                if p.kind != PrincipalKind::Iroh {
                    return false;
                }
                match &policy {
                    DisconnectPolicy::AllIroh => true,
                    DisconnectPolicy::RetiredIroh { before_gen } => {
                        c.iroh_generation.load(Ordering::Acquire) < *before_gen
                    }
                    DisconnectPolicy::NotIn(allowed) => {
                        !p.node.as_deref().is_some_and(|n| allowed.contains(n))
                    }
                }
            });
            if should_drop {
                c.revoked.store(true, Ordering::SeqCst);
                c.shutdown_remote();
            }
        }
    }

    fn configure_locked(
        &self,
        state: &mut IrohState,
        cfg: &IrohListenConfig,
        disable_relay: bool,
    ) -> (Result<(), String>, DisconnectPolicy) {
        state.enabled = cfg.enabled;
        if state.suspended_for_upgrade {
            stop_active(&mut state.active);
            return (Ok(()), DisconnectPolicy::AllIroh);
        }
        if !cfg.enabled {
            stop_active(&mut state.active);
            // Preserve valid static peer metadata even while the listener is stopped so
            // `revoke_peer_named` still reports endpoints that remain allowed in
            // `[[iroh.listen.peers]]` once the listener is re-enabled.
            state.config_peers = parse_config_peers_best_effort(&cfg.peers);
            state.last_error = None;
            return (Ok(()), DisconnectPolicy::AllIroh);
        }

        match self.try_configure_enabled(state, cfg, disable_relay) {
            Ok(disconnect) => {
                state.last_error = None;
                (Ok(()), disconnect)
            }
            Err(e) => {
                stop_active(&mut state.active);
                state.config_peers = parse_config_peers_best_effort(&cfg.peers);
                state.last_error = Some(e.clone());
                (Err(e), DisconnectPolicy::AllIroh)
            }
        }
    }

    fn try_configure_enabled(
        &self,
        state: &mut IrohState,
        cfg: &IrohListenConfig,
        disable_relay: bool,
    ) -> Result<DisconnectPolicy, String> {
        let PreparedEnabledInputs {
            secret_key,
            relay_url,
            config_peers,
            paired_peers,
            merged,
            allowed_nodes,
            fingerprint,
        } = self.prepare_enabled_inputs(cfg, disable_relay)?;

        if let Some(active) = state.active.as_ref()
            && active.fingerprint == fingerprint
        {
            active.handle.set_peers(merged);
            state.config_peers = config_peers;
            state.paired_peers = paired_peers;
            state.paired_loaded = true;
            return Ok(DisconnectPolicy::NotIn(allowed_nodes));
        }

        stop_active(&mut state.active);

        let server_cfg = IrohServerConfig {
            secret_key,
            relay_url: relay_url.clone(),
            discovery: cfg.discovery,
            disable_relay,
            initial_peers: merged,
        };

        // Bind under `SPAWN_LOCK` to avoid leaking newly created UDP sockets across a concurrent
        // child `fork`/`exec` on macOS before `FIOCLEX` takes effect.
        let started = {
            let _spawning = crate::pty::SPAWN_LOCK.lock();
            IrohServerHandle::start(server_cfg)
        };
        let (handle, accept_stream) = started.map_err(|e| format!("start iroh listener: {e}"))?;
        let handle = Arc::new(handle);

        let generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
        let stop = Arc::new(AtomicBool::new(false));
        let daemon = self.daemon.get().cloned().unwrap_or_default();
        let active_clients = Arc::clone(&self.active_clients);
        let thread_stop = Arc::clone(&stop);
        let accept_thread = match std::thread::Builder::new()
            .name("iroh-accept".into())
            .spawn(move || {
                accept_loop(
                    daemon,
                    active_clients,
                    accept_stream,
                    thread_stop,
                    generation,
                );
            }) {
            Ok(t) => t,
            Err(e) => {
                stop.store(true, Ordering::Release);
                handle.shutdown();
                return Err(format!("spawn iroh accept thread: {e}"));
            }
        };

        log::info!(
            "iroh listener active (endpoint_id={})",
            handle.endpoint_id()
        );
        state.config_peers = config_peers;
        state.paired_peers = paired_peers;
        state.paired_loaded = true;
        state.active = Some(ActiveIroh {
            fingerprint,
            handle,
            configured_relay_url: relay_url,
            stop,
            accept_thread: Some(accept_thread),
        });
        Ok(DisconnectPolicy::RetiredIroh {
            before_gen: generation,
        })
    }

    /// Returns a live snapshot of the Iroh listener status and allowlisted peers.
    ///
    /// In isolated helper mode, queries the running helper with a bounded timeout so home relay
    /// updates after `Configure` are reported accurately.
    pub fn status(&self) -> IrohStatus {
        let helper_status = self.helper.as_ref().map(|h| h.refresh_status());
        self.status_with_helper_snapshot(helper_status.as_ref())
    }

    fn status_cached(&self) -> IrohStatus {
        let helper_status = self.helper.as_ref().map(|h| h.status());
        self.status_with_helper_snapshot(helper_status.as_ref())
    }

    fn status_with_helper_snapshot(
        &self,
        helper_status: Option<&crate::iroh_helper::HelperStatus>,
    ) -> IrohStatus {
        let mut state = self.lifecycle.lock();
        let mut paired_read_err = None;
        if !state.paired_loaded {
            match read_paired_peers(&self.data_dir) {
                Ok(paired) => {
                    state.paired_peers = paired;
                    state.paired_loaded = true;
                }
                Err(e) => {
                    paired_read_err = Some(e);
                }
            }
        }
        let mut status = status_from_state(&state, helper_status);
        if status.error.is_none() && paired_read_err.is_some() {
            status.error = paired_read_err;
        }
        status
    }

    /// Authorizes a paired peer (`name`, `endpoint_id`), persisting atomically to
    /// `<data_dir>/iroh-peers.json` and updating the live `PeerGate` immediately.
    pub fn authorize_peer(&self, name: &str, endpoint_id: &str) -> Result<IrohStatus, String> {
        let trimmed_name = name.trim();
        thurm_remote::pairing::validate_device_name(trimmed_name)?;
        let peer_id = PeerId::from_str(endpoint_id.trim()).map_err(|e| e.to_string())?;
        let canonical_id = peer_id.to_string();

        let _ops = self.helper_ops.lock();
        let (merged, durability_error, helper_peers) = {
            let mut state = self.lifecycle.lock();
            let (paired_peers, durability_error) =
                upsert_paired_peer(&self.data_dir, trimmed_name, &canonical_id)?;
            state.paired_peers = paired_peers;
            state.paired_loaded = true;
            let merged = merge_peers(&state.config_peers, &state.paired_peers);
            let helper_peers = if self.helper.is_some() {
                Some(merged.iter().map(HelperPeer::from_meta).collect::<Vec<_>>())
            } else {
                if let Some(active) = state.active.as_ref() {
                    active.handle.set_peers(merged.clone());
                }
                None
            };
            (merged, durability_error, helper_peers)
        };
        let _ = merged;
        let mut helper_apply_err = None;
        if let (Some(sup), Some(peers)) = (self.helper.as_ref(), helper_peers)
            && let Err(e) = sup.set_peers(peers)
        {
            log::warn!("iroh helper set_peers during authorize_peer: {e}");
            if sup.has_want() {
                helper_apply_err = Some(format!(
                    "saved peer to iroh-peers.json, but live iroh helper update was not confirmed (recovery scheduled): {e}"
                ));
            }
        }
        if let Some(err) = durability_error {
            return Err(err);
        }
        if let Some(err) = helper_apply_err {
            return Err(err);
        }
        Ok(self.status_cached())
    }

    /// Revokes every paired peer matching `name` from `<data_dir>/iroh-peers.json`, recomputes
    /// the merged allowlist (keeping statically configured `[iroh.listen.peers]` live), and
    /// immediately closes active QUIC connections for endpoints no longer allowlisted.
    pub fn revoke_peer_named(&self, name: &str) -> Result<IrohRevokeResult, String> {
        let target = normalize_device_name(name.trim());
        let _ops = self.helper_ops.lock();
        if target.is_empty() {
            return Ok(IrohRevokeResult {
                status: self.status_cached(),
                removed_paired_count: 0,
                disconnected_ids: Vec::new(),
                still_statically_allowed: Vec::new(),
                durability_error: None,
            });
        }
        let (
            removed_paired_count,
            disconnected_ids,
            still_statically_allowed,
            durability_error,
            helper_peers,
        ) = {
            let mut state = self.lifecycle.lock();
            let removed = remove_paired_peers_named(&self.data_dir, &target)?;
            state.paired_peers = removed.paired_peers;
            state.paired_loaded = true;

            let merged = merge_peers(&state.config_peers, &state.paired_peers);
            let still_allowed: HashSet<PeerId> = merged.iter().map(|p| p.id).collect();
            let mut seen_removed = HashSet::new();
            let mut disconnected_ids = Vec::new();
            let mut still_statically_allowed = Vec::new();
            for id in removed.removed_ids {
                if !seen_removed.insert(id) {
                    continue;
                }
                if still_allowed.contains(&id) {
                    still_statically_allowed.push(id);
                } else {
                    disconnected_ids.push(id);
                }
            }

            let helper_peers = if self.helper.is_some() {
                Some(merged.iter().map(HelperPeer::from_meta).collect::<Vec<_>>())
            } else {
                if let Some(active) = state.active.as_ref() {
                    active.handle.set_peers(merged);
                    for id in &disconnected_ids {
                        let _ = active.handle.revoke_peer(id);
                    }
                }
                None
            };
            (
                removed.removed_count,
                disconnected_ids,
                still_statically_allowed,
                removed.durability_error,
                helper_peers,
            )
        };

        // `PeerGate::set_peers` already closes active QUIC connections for every removed peer, so
        // a single `SetPeers` RPC suffices without O(N) per-peer round trips. If the helper is
        // unresponsive, `set_peers` retires it and arms recovery while we still return
        // `disconnected_ids` so daemon dispatch disconnects matching client handles immediately.
        if let (Some(sup), Some(peers)) = (self.helper.as_ref(), helper_peers)
            && let Err(e) = sup.set_peers(peers)
        {
            log::warn!(
                "iroh helper set_peers during revoke_peer_named (helper retired for recovery): {e}"
            );
        }
        Ok(IrohRevokeResult {
            status: self.status_cached(),
            removed_paired_count,
            disconnected_ids,
            still_statically_allowed,
            durability_error,
        })
    }

    /// Revokes every paired peer matching `name`, returning the number of removed paired entries.
    #[allow(dead_code)]
    pub fn revoke_named(&self, name: &str) -> Result<usize, String> {
        let res = self.revoke_peer_named(name)?;
        if let Some(err) = res.durability_error {
            return Err(err);
        }
        Ok(res.removed_paired_count)
    }

    /// Same as [`Self::revoke_peer_named`], returning the [`PeerId`]s that were actually removed
    /// from the merged allowlist (excluding statically allowed endpoints) so callers can shut
    /// down matching daemon client handles.
    #[allow(dead_code)]
    pub fn revoke_named_ids(&self, name: &str) -> Result<Vec<PeerId>, String> {
        let res = self.revoke_peer_named(name)?;
        if let Some(err) = res.durability_error {
            return Err(err);
        }
        Ok(res.disconnected_ids)
    }

    /// Stops the active Iroh listener (or isolated helper), if any, and waits for it to exit.
    pub fn stop(&self) {
        if let Some(sup) = self.helper.as_ref() {
            let _ops = self.helper_ops.lock();
            {
                let mut state = self.lifecycle.lock();
                state.helper_fingerprint = None;
            }
            sup.stop();
            return;
        }
        let mut state = self.lifecycle.lock();
        stop_active(&mut state.active);
    }
}

struct PreparedEnabledInputs {
    secret_key: SecretKey,
    relay_url: Option<String>,
    config_peers: Vec<PeerMeta>,
    paired_peers: Vec<PeerMeta>,
    merged: Vec<PeerMeta>,
    allowed_nodes: HashSet<String>,
    fingerprint: [u8; 32],
}

fn is_peer_allowed(state: &IrohState, peer_id: &PeerId) -> bool {
    state.config_peers.iter().any(|p| p.id == *peer_id)
        || state.paired_peers.iter().any(|p| p.id == *peer_id)
}

impl Drop for IrohServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn normalize_device_name(name: &str) -> String {
    name.replace(' ', "-")
}

fn status_from_state(
    state: &IrohState,
    helper_status: Option<&crate::iroh_helper::HelperStatus>,
) -> IrohStatus {
    let merged = merge_peers(&state.config_peers, &state.paired_peers);
    let paired_peers = merged
        .into_iter()
        .map(|p| IrohPeerInfo {
            name: p.name,
            endpoint_id: p.id.to_string(),
            source: p.source.as_str().to_owned(),
        })
        .collect();
    let (running, endpoint_id, relay_url, error) = if let Some(hs) = helper_status {
        (
            hs.running,
            hs.endpoint_id.clone(),
            hs.relay_url
                .clone()
                .or_else(|| state.helper_configured_relay_url.clone()),
            state.last_error.clone().or_else(|| hs.error.clone()),
        )
    } else {
        match state.active.as_ref() {
            Some(active) => (
                true,
                Some(active.handle.endpoint_id().to_string()),
                active
                    .handle
                    .relay_url()
                    .or_else(|| active.configured_relay_url.clone()),
                state.last_error.clone(),
            ),
            None => (false, None, None, state.last_error.clone()),
        }
    };
    IrohStatus {
        enabled: state.enabled,
        running,
        endpoint_id,
        relay_url,
        paired_peers,
        error,
    }
}

fn parse_config_peers_best_effort(peers: &[thurm_config::IrohListenPeerConfig]) -> Vec<PeerMeta> {
    let mut out = Vec::with_capacity(peers.len());
    for peer in peers {
        let Ok(id) = PeerId::from_str(peer.endpoint_id.trim()) else {
            continue;
        };
        let name = peer
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.push(PeerMeta {
            id,
            name,
            source: PeerSource::Config,
        });
    }
    out
}

/// Merges static config peers and paired peers. Config peers take precedence and are never
/// overwritten by paired peers sharing the same `EndpointId`.
fn merge_peers(config_peers: &[PeerMeta], paired_peers: &[PeerMeta]) -> Vec<PeerMeta> {
    let mut seen = HashSet::with_capacity(config_peers.len() + paired_peers.len());
    let mut out = Vec::with_capacity(config_peers.len() + paired_peers.len());
    for peer in config_peers {
        if seen.insert(peer.id) {
            out.push(peer.clone());
        }
    }
    for peer in paired_peers {
        if seen.insert(peer.id) {
            out.push(peer.clone());
        }
    }
    out
}

fn stop_active(active: &mut Option<ActiveIroh>) {
    let Some(mut running) = active.take() else {
        return;
    };
    running.stop.store(true, Ordering::Release);
    running.handle.shutdown();
    if let Some(t) = running.accept_thread.take() {
        let _ = t.join();
    }
}

fn dispatch_accepted_stream(
    daemon: &Weak<Daemon>,
    active_clients: &Arc<AtomicUsize>,
    stream: thurm_iroh::IrohStream,
    generation: u64,
) -> bool {
    let Some(daemon) = daemon.upgrade() else {
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return false;
    };
    if daemon.shutdown.load(Ordering::Relaxed) {
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return false;
    }
    let peer_id_str = stream.peer_id().to_string();
    if peer_id_str.is_empty() {
        log::warn!("rejecting iroh connection with empty peer id");
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return true;
    }
    let Some(slot) = ClientSlot::try_acquire(active_clients, MAX_ACTIVE_CLIENTS) else {
        log::warn!("refusing iroh connection: active client limit ({MAX_ACTIVE_CLIENTS}) reached");
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return true;
    };
    let display = stream
        .peer_name()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| peer_id_str.clone());
    let principal = Principal {
        kind: PrincipalKind::Iroh,
        display,
        uid: None,
        user_id: None,
        login_name: None,
        node: Some(peer_id_str),
        tags: Vec::new(),
        remote_addr: None,
        via: Some("iroh".into()),
    };
    if let Err(e) = std::thread::Builder::new()
        .name("iroh-client".into())
        .spawn(move || {
            let _slot = slot;
            crate::server::handle_iroh_client_with_generation(
                daemon, stream, principal, generation,
            );
        })
    {
        log::warn!("failed to spawn iroh-client thread: {e}");
    }
    true
}

fn accept_loop(
    daemon: Weak<Daemon>,
    active_clients: Arc<AtomicUsize>,
    accept_stream: IrohAcceptStream,
    stop: Arc<AtomicBool>,
    generation: u64,
) {
    while !stop.load(Ordering::Acquire) {
        match accept_stream.accept_timeout(ACCEPT_POLL_INTERVAL) {
            Ok(stream) => {
                if !dispatch_accepted_stream(&daemon, &active_clients, stream, generation) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn fingerprint_endpoint(
    secret_key: &SecretKey,
    relay_url: Option<&str>,
    discovery: bool,
    disable_relay: bool,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"thurm-iroh-listen-v1");
    let raw = Zeroizing::new(secret_key.to_bytes());
    hasher.update(raw.as_slice());
    match relay_url {
        Some(url) => {
            hasher.update([1u8]);
            hasher.update((url.len() as u64).to_le_bytes());
            hasher.update(url.as_bytes());
        }
        None => hasher.update([0u8]),
    }
    hasher.update([u8::from(discovery), u8::from(disable_relay)]);
    hasher.finalize().into()
}

fn read_secret_key_path(path: &str) -> Result<SecretKey, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("invalid iroh.listen.secret_key_file path".into());
    }
    let expanded = thurm_config::expand_home(trimmed);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&expanded)
        .map_err(|e| {
            format!(
                "open iroh.listen.secret_key_file {}: {e}",
                expanded.display()
            )
        })?;
    read_secret_key_from_file(file, &expanded)
}

fn read_secret_key_from_file(file: File, display_path: &Path) -> Result<SecretKey, String> {
    let meta = file
        .metadata()
        .map_err(|e| format!("stat iroh secret key {}: {e}", display_path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "iroh secret key {} must be a regular file",
            display_path.display()
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!(
            "iroh secret key {} must be owned by uid {euid} (found uid {})",
            display_path.display(),
            meta.uid()
        ));
    }
    let mode = meta.mode();
    if (mode & 0o077) != 0 {
        return Err(format!(
            "iroh secret key {} permissions {:04o} are too open (must not allow group/other access)",
            display_path.display(),
            mode & 0o7777
        ));
    }
    if meta.len() > MAX_KEY_FILE_BYTES as u64 {
        return Err(format!(
            "iroh secret key {} exceeds {MAX_KEY_FILE_BYTES} bytes",
            display_path.display()
        ));
    }

    let mut raw = Zeroizing::new(Vec::new());
    file.take(MAX_KEY_FILE_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("read iroh secret key {}: {e}", display_path.display()))?;
    if raw.len() > MAX_KEY_FILE_BYTES {
        return Err(format!(
            "iroh secret key {} exceeds {MAX_KEY_FILE_BYTES} bytes",
            display_path.display()
        ));
    }
    let bytes = std::mem::take(&mut *raw);
    let text = Zeroizing::new(String::from_utf8(bytes).map_err(|e| {
        format!(
            "invalid UTF-8 in iroh secret key {}: {e}",
            display_path.display()
        )
    })?);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "iroh secret key {} is empty",
            display_path.display()
        ));
    }
    thurm_iroh::parse_secret_key_hex(trimmed)
        .or_else(|_| thurm_iroh::parse_secret_key_base64(trimmed))
        .map_err(|e| format!("invalid iroh secret key in {}: {e}", display_path.display()))
}

fn load_or_create_default_key(data_dir: &Path) -> Result<SecretKey, String> {
    let key_path = data_dir.join(DEFAULT_KEY_FILE);
    ensure_data_dir(data_dir).map_err(|e| format!("prepare {}: {e}", data_dir.display()))?;
    let dir_fd =
        open_dir_nofollow(data_dir).map_err(|e| format!("open {}: {e}", data_dir.display()))?;

    let c_key = CString::new(DEFAULT_KEY_FILE).expect("static key filename");
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_key.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd >= 0 {
        let file = unsafe { File::from_raw_fd(fd) };
        return read_secret_key_from_file(file, &key_path);
    }
    let err = io::Error::last_os_error();
    if err.kind() != io::ErrorKind::NotFound {
        return Err(format!(
            "open iroh secret key {}: {err}",
            key_path.display()
        ));
    }

    // Auto-generate default secret key in a 0o600 temp file, fsync it, and publish atomically
    // via linkat without overwriting any key created concurrently.
    let generated = thurm_iroh::generate_secret_key();
    let hex = thurm_iroh::encode_secret_key_hex(&generated);
    let mut payload = Zeroizing::new(String::with_capacity(hex.len() + 1));
    payload.push_str(&hex);
    payload.push('\n');

    static KEY_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let (tmp_fd, c_tmp) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = KEY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(".{DEFAULT_KEY_FILE}.tmp.{}-{seq}", std::process::id());
            let c_tmp = CString::new(tmp_name.as_bytes()).expect("valid tmp filename");
            let fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                created = Some((unsafe { OwnedFd::from_raw_fd(fd) }, c_tmp));
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(format!(
                "create temp iroh secret key in {}: {err}",
                data_dir.display()
            ));
        }
        created.ok_or_else(|| format!("exhausted temp filenames in {}", data_dir.display()))?
    };

    let mut file = File::from(tmp_fd);
    let write_res = (|| -> io::Result<()> {
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(io::Error::last_os_error());
        }
        file.write_all(payload.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        unsafe {
            libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        return Err(format!("write iroh secret key {}: {e}", key_path.display()));
    }

    let linked = unsafe {
        libc::linkat(
            dir_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            dir_fd.as_raw_fd(),
            c_key.as_ptr(),
            0,
        )
    };
    let link_err = if linked != 0 {
        Some(io::Error::last_os_error())
    } else {
        None
    };
    unsafe {
        libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
    }

    if let Some(err) = link_err {
        if err.kind() == io::ErrorKind::AlreadyExists {
            let rfd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_key.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if rfd < 0 {
                return Err(format!(
                    "open iroh secret key {}: {}",
                    key_path.display(),
                    io::Error::last_os_error()
                ));
            }
            let file = unsafe { File::from_raw_fd(rfd) };
            return read_secret_key_from_file(file, &key_path);
        }
        return Err(format!(
            "publish iroh secret key {}: {err}",
            key_path.display()
        ));
    }

    if let Err(e) = fsync_dir_fd(&dir_fd) {
        return Err(format!("sync directory {}: {e}", data_dir.display()));
    }
    Ok(generated)
}

#[cfg(test)]
static FAIL_NEXT_DIR_FSYNC: AtomicBool = AtomicBool::new(false);

fn fsync_dir_fd(dir_fd: &OwnedFd) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_NEXT_DIR_FSYNC.swap(false, Ordering::SeqCst) {
        return Err(io::Error::other(
            "injected post-rename directory fsync failure",
        ));
    }
    loop {
        if unsafe { libc::fsync(dir_fd.as_raw_fd()) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

fn ensure_data_dir(dir: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to use symlinked directory {}", dir.display()),
                ));
            }
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a directory", dir.display()),
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir),
        Err(e) => Err(e),
    }
}

fn open_dir_nofollow(dir: &Path) -> io::Result<OwnedFd> {
    let c_path = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a directory",
        ));
    }
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not owned by current user", dir.display()),
        ));
    }
    if (st.st_mode & 0o022) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} permissions {:04o} are too open (must not be writable by group/other)",
                dir.display(),
                st.st_mode & 0o7777
            ),
        ));
    }
    Ok(owned)
}

fn lock_peers_dir(dir_fd: &OwnedFd) -> io::Result<OwnedFd> {
    let c_lock = CString::new(PEERS_LOCK_FILE).expect("static lock name");
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_lock.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "iroh peers lock file is not a regular file",
        ));
    }
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "iroh peers lock file is not owned by current user",
        ));
    }
    if (st.st_mode & 0o077) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "iroh peers lock file permissions {:04o} are too open",
                st.st_mode & 0o7777
            ),
        ));
    }
    loop {
        if unsafe { libc::flock(owned.as_raw_fd(), libc::LOCK_EX) } == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
    Ok(owned)
}

fn read_stored_peers_locked(dir_fd: &OwnedFd) -> Result<Vec<StoredPeer>, String> {
    let c_name = CString::new(PEERS_FILE).expect("static peers filename");
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(Vec::new());
        }
        return Err(format!("open {PEERS_FILE}: {err}"));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
        return Err(format!("stat {PEERS_FILE}: {}", io::Error::last_os_error()));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(format!("{PEERS_FILE} is not a regular file"));
    }
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(format!("{PEERS_FILE} is not owned by current user"));
    }
    if (st.st_mode & 0o077) != 0 {
        return Err(format!(
            "{PEERS_FILE} permissions {:04o} are too open (must not allow group/other access)",
            st.st_mode & 0o7777
        ));
    }
    let mut buf = Vec::new();
    file.take(MAX_PEERS_FILE_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {PEERS_FILE}: {e}"))?;
    if buf.len() > MAX_PEERS_FILE_BYTES {
        return Err(format!("{PEERS_FILE} exceeds {MAX_PEERS_FILE_BYTES} bytes"));
    }
    if buf.is_empty() {
        return Ok(Vec::new());
    }
    let entries: Vec<StoredPeer> =
        serde_json::from_slice(&buf).map_err(|e| format!("parse {PEERS_FILE}: {e}"))?;
    if entries.len() > IROH_MAX_LISTEN_PEERS {
        return Err(format!(
            "{PEERS_FILE} exceeds maximum of {IROH_MAX_LISTEN_PEERS} peers"
        ));
    }
    Ok(entries)
}

enum PersistError {
    /// Failed before `renameat`; the on-disk registry was not modified.
    BeforePublish(String),
    /// `renameat` succeeded (new registry is published on disk), but directory `fsync` failed.
    PostPublishSync(String),
}

fn write_stored_peers_locked(dir_fd: &OwnedFd, entries: &[StoredPeer]) -> Result<(), PersistError> {
    let data = serde_json::to_vec_pretty(entries)
        .map_err(|e| PersistError::BeforePublish(format!("encode {PEERS_FILE}: {e}")))?;
    let c_dst = CString::new(PEERS_FILE).expect("static peers filename");
    let mut dst_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            c_dst.as_ptr(),
            &mut dst_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        if (dst_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(PersistError::BeforePublish(format!(
                "refusing to replace symlinked or non-regular {PEERS_FILE}"
            )));
        }
        if dst_st.st_uid != unsafe { libc::geteuid() } {
            return Err(PersistError::BeforePublish(format!(
                "refusing to replace {PEERS_FILE} owned by another user"
            )));
        }
    } else {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::NotFound {
            return Err(PersistError::BeforePublish(format!(
                "stat {PEERS_FILE}: {err}"
            )));
        }
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let (tmp_fd, c_tmp) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(".{PEERS_FILE}.tmp.{}-{seq}", std::process::id());
            let c_tmp = CString::new(tmp_name.as_bytes()).expect("valid tmp name");
            let fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                created = Some((unsafe { OwnedFd::from_raw_fd(fd) }, c_tmp));
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(PersistError::BeforePublish(format!(
                "create temp {PEERS_FILE}: {err}"
            )));
        }
        created.ok_or_else(|| {
            PersistError::BeforePublish(format!("exhausted temp filenames for {PEERS_FILE}"))
        })?
    };

    let mut file = File::from(tmp_fd);
    let publish_res = (|| -> io::Result<()> {
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(io::Error::last_os_error());
        }
        file.write_all(&data)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        if unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                c_tmp.as_ptr(),
                dir_fd.as_raw_fd(),
                c_dst.as_ptr(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if let Err(e) = publish_res {
        unsafe {
            libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        return Err(PersistError::BeforePublish(format!(
            "write {PEERS_FILE}: {e}"
        )));
    }
    if let Err(e) = fsync_dir_fd(dir_fd) {
        return Err(PersistError::PostPublishSync(format!(
            "updated {PEERS_FILE} on disk, but directory sync failed (crash durability unconfirmed): {e}"
        )));
    }
    Ok(())
}

fn stored_to_peer_metas(entries: &[StoredPeer]) -> Result<Vec<PeerMeta>, String> {
    let mut out = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let id = PeerId::from_str(entry.endpoint_id.trim())
            .map_err(|e| format!("{PEERS_FILE}[{idx}].endpoint_id: {e}"))?;
        let name = Some(entry.name.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.push(PeerMeta {
            id,
            name,
            source: PeerSource::Paired,
        });
    }
    Ok(out)
}

fn read_paired_peers(data_dir: &Path) -> Result<Vec<PeerMeta>, String> {
    let dir_fd = match open_dir_nofollow(data_dir) {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("open {}: {e}", data_dir.display())),
    };
    // Do not require a writable directory (for creating `.iroh-peers.lock`) just to read
    // when `iroh-peers.json` does not exist yet.
    let c_peers = CString::new(PEERS_FILE).expect("static peers filename");
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            c_peers.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(Vec::new());
        }
        return Err(format!("stat {PEERS_FILE}: {err}"));
    }
    let _lock = match lock_peers_dir(&dir_fd) {
        Ok(lock) => Some(lock),
        Err(e)
            if e.kind() == io::ErrorKind::PermissionDenied
                || e.raw_os_error() == Some(libc::EROFS) =>
        {
            // Read-only config directory: atomic rename guarantees readers observe complete
            // versions of `iroh-peers.json` even without creating a lock file.
            None
        }
        Err(e) => return Err(format!("lock {PEERS_FILE}: {e}")),
    };
    let stored = read_stored_peers_locked(&dir_fd)?;
    stored_to_peer_metas(&stored)
}

fn upsert_paired_peer(
    data_dir: &Path,
    name: &str,
    canonical_endpoint_id: &str,
) -> Result<(Vec<PeerMeta>, Option<String>), String> {
    ensure_data_dir(data_dir).map_err(|e| format!("prepare {}: {e}", data_dir.display()))?;
    let dir_fd =
        open_dir_nofollow(data_dir).map_err(|e| format!("open {}: {e}", data_dir.display()))?;
    let _lock = lock_peers_dir(&dir_fd).map_err(|e| format!("lock {PEERS_FILE}: {e}"))?;
    let mut entries = read_stored_peers_locked(&dir_fd)?;
    if let Some(existing) = entries
        .iter_mut()
        .find(|e| e.endpoint_id == canonical_endpoint_id)
    {
        existing.name = name.to_owned();
    } else {
        if entries.len() >= IROH_MAX_LISTEN_PEERS {
            return Err(format!(
                "paired iroh peers limit ({IROH_MAX_LISTEN_PEERS}) reached"
            ));
        }
        entries.push(StoredPeer {
            name: name.to_owned(),
            endpoint_id: canonical_endpoint_id.to_owned(),
        });
    }
    // Validate the full resulting registry before writing it back to disk.
    let metas = stored_to_peer_metas(&entries)?;
    match write_stored_peers_locked(&dir_fd, &entries) {
        Ok(()) => Ok((metas, None)),
        Err(PersistError::PostPublishSync(err)) => Ok((metas, Some(err))),
        Err(PersistError::BeforePublish(err)) => Err(err),
    }
}

struct RemoveOutcome {
    paired_peers: Vec<PeerMeta>,
    removed_ids: Vec<PeerId>,
    removed_count: usize,
    durability_error: Option<String>,
}

fn remove_paired_peers_named(
    data_dir: &Path,
    normalized_name: &str,
) -> Result<RemoveOutcome, String> {
    let dir_fd = match open_dir_nofollow(data_dir) {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(RemoveOutcome {
                paired_peers: Vec::new(),
                removed_ids: Vec::new(),
                removed_count: 0,
                durability_error: None,
            });
        }
        Err(e) => return Err(format!("open {}: {e}", data_dir.display())),
    };
    let c_peers = CString::new(PEERS_FILE).expect("static peers filename");
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            c_peers.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(RemoveOutcome {
                paired_peers: Vec::new(),
                removed_ids: Vec::new(),
                removed_count: 0,
                durability_error: None,
            });
        }
        return Err(format!("stat {PEERS_FILE}: {err}"));
    }
    let _lock = lock_peers_dir(&dir_fd).map_err(|e| format!("lock {PEERS_FILE}: {e}"))?;
    let mut entries = read_stored_peers_locked(&dir_fd)?;
    let mut removed_ids = Vec::new();
    let before = entries.len();
    entries.retain(|entry| {
        if normalize_device_name(entry.name.trim()) == normalized_name {
            if let Ok(id) = PeerId::from_str(entry.endpoint_id.trim()) {
                removed_ids.push(id);
            }
            false
        } else {
            true
        }
    });
    let removed_count = before.saturating_sub(entries.len());
    // Validate remaining entries before rewriting the registry.
    let metas = stored_to_peer_metas(&entries)?;
    let durability_error = if removed_count > 0 {
        match write_stored_peers_locked(&dir_fd, &entries) {
            Ok(()) => None,
            Err(PersistError::PostPublishSync(err)) => Some(err),
            Err(PersistError::BeforePublish(err)) => return Err(err),
        }
    } else {
        None
    };
    Ok(RemoveOutcome {
        paired_peers: metas,
        removed_ids,
        removed_count,
        durability_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use thurm_config::{Config, IrohListenPeerConfig};
    use thurm_iroh::{IrohClient, IrohClientConfig, IrohTarget};
    use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "thurm-iroh-unit-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        dir
    }

    fn offline_client(sk: SecretKey) -> IrohClient {
        IrohClient::start_with_config(IrohClientConfig {
            secret_key: sk,
            relay_url: None,
            discovery: false,
            disable_relay: true,
        })
        .expect("start offline iroh client")
    }

    #[test]
    fn configure_rejects_open_key_file_permissions_and_fails_closed_on_reload_error() {
        let dir = temp_dir("fail-closed");
        let server_sk = thurm_iroh::generate_secret_key();
        let peer_sk = thurm_iroh::generate_secret_key();
        let key_path = dir.join("server.key");
        let hex = thurm_iroh::encode_secret_key_hex(&server_sk);
        std::fs::write(&key_path, format!("{}\n", *hex)).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let srv = IrohServer::new_in_dir(Arc::new(AtomicUsize::new(0)), dir.clone());
        let cfg = IrohListenConfig {
            enabled: true,
            secret_key_file: Some(key_path.display().to_string()),
            relay_url: None,
            discovery: false,
            peers: vec![IrohListenPeerConfig {
                name: Some("laptop".into()),
                endpoint_id: peer_sk.public().to_string(),
            }],
        };

        srv.configure_offline(&cfg)
            .expect("initial 0o600 config succeeds");
        assert!(srv.is_running());
        let status = srv.status();
        assert!(status.enabled && status.running);
        assert_eq!(
            status.endpoint_id.as_deref(),
            Some(server_sk.public().to_string().as_str())
        );
        assert_eq!(status.paired_peers.len(), 1);
        assert_eq!(status.paired_peers[0].source, "config");

        // Loosen permissions to 0o644: reload must fail closed AND stop the running listener.
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = srv
            .configure_offline(&cfg)
            .expect_err("0o644 secret_key_file must be rejected");
        assert!(err.contains("0644") || err.contains("too open"), "{err}");
        assert!(
            !srv.is_running(),
            "failed reload must stop previous listener (fail closed)"
        );
        assert!(srv.status().error.is_some());

        // Oversized key file is rejected too.
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&key_path, "a".repeat(MAX_KEY_FILE_BYTES + 1)).unwrap();
        let err = srv
            .configure_offline(&cfg)
            .expect_err("oversized key file rejected");
        assert!(err.contains("exceeds"), "{err}");
        assert!(!srv.is_running());

        // Explicit missing secret_key_file must fail closed (never auto-created).
        let missing_cfg = IrohListenConfig {
            enabled: true,
            secret_key_file: Some(dir.join("does-not-exist.key").display().to_string()),
            relay_url: None,
            discovery: false,
            peers: Vec::new(),
        };
        assert!(srv.configure_offline(&missing_cfg).is_err());
        assert!(!dir.join("does-not-exist.key").exists());

        srv.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unauthorized_peer_is_rejected_before_reaching_daemon() {
        let dir = temp_dir("unauth-peer");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let cfg = IrohListenConfig {
            enabled: true,
            secret_key_file: None,
            relay_url: None,
            discovery: false,
            peers: Vec::new(),
        };
        daemon.iroh.configure_offline(&cfg).expect("start iroh");
        let addr = daemon.iroh.local_addr().expect("local addr");
        let target = IrohTarget::from_endpoint_addr(&addr).expect("target");

        let unauth_client = offline_client(thurm_iroh::generate_secret_key());
        if let Ok(mut s) = unauth_client.open_stream(&target, Duration::from_secs(3)) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = codec::write_message(
                &mut s,
                &Envelope {
                    id: 1,
                    request: Request::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        client: "rogue".into(),
                        ui: false,
                        capabilities: Vec::new(),
                    },
                },
            );
            let reply: Result<Option<ServerMessage>, _> = codec::read_message(&mut s);
            assert!(
                matches!(reply, Ok(None) | Err(_)),
                "unauthorized peer must not receive a Hello reply: {reply:?}"
            );
        }
        assert_eq!(daemon.active_clients.load(Ordering::Acquire), 0);

        unauth_client.shutdown();
        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn authorize_connect_whoami_and_revoke_phone_end_to_end() {
        let dir = temp_dir("e2e-revoke");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let cfg = IrohListenConfig {
            enabled: true,
            secret_key_file: None,
            relay_url: None,
            discovery: false,
            peers: Vec::new(),
        };
        daemon.iroh.configure_offline(&cfg).expect("start iroh");
        let addr = daemon.iroh.local_addr().expect("local addr");
        let target = IrohTarget::from_endpoint_addr(&addr).expect("target");

        let phone_sk = thurm_iroh::generate_secret_key();
        let phone_id = phone_sk.public().to_string();
        let client = offline_client(phone_sk);

        // Local peer authorizes the phone via Request::IrohAuthorizePeer.
        let (local, rx_local) = daemon.add_client();
        *local.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        });
        daemon.handle(
            &local,
            1,
            Request::IrohAuthorizePeer {
                name: "iphone".into(),
                endpoint_id: phone_id.clone(),
            },
        );
        let auth_reply = rx_local.recv_timeout(Duration::from_secs(2)).unwrap();
        match auth_reply {
            ServerMessage::Response {
                id: 1,
                result: Ok(Response::IrohStatus(s)),
            } => {
                assert!(s.running);
                assert_eq!(s.paired_peers.len(), 1);
                assert_eq!(s.paired_peers[0].name.as_deref(), Some("iphone"));
                assert_eq!(s.paired_peers[0].endpoint_id, phone_id);
                assert_eq!(s.paired_peers[0].source, "paired");
            }
            other => panic!("unexpected authorize reply: {other:?}"),
        }

        // Verify iroh-peers.json was written with 0o600 permissions.
        let peers_path = dir.join("state/iroh/iroh-peers.json");
        let peers_mode = std::fs::metadata(&peers_path).unwrap().mode() & 0o777;
        assert_eq!(peers_mode, 0o600);

        // Authorized phone connects over loopback QUIC and runs Hello + Whoami.
        let mut stream = client
            .open_stream(&target, Duration::from_secs(5))
            .expect("authorized peer connects");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        codec::write_message(
            &mut stream,
            &Envelope {
                id: 10,
                request: Request::Hello {
                    version: thurm_proto::PROTOCOL_VERSION,
                    client: "iphone-test".into(),
                    ui: false,
                    capabilities: vec![thurm_proto::CAP_MOBILE.into()],
                },
            },
        )
        .unwrap();
        let hello_msg: ServerMessage = codec::read_message(&mut stream).unwrap().unwrap();
        assert!(matches!(
            hello_msg,
            ServerMessage::Response {
                id: 10,
                result: Ok(Response::Hello { .. })
            }
        ));

        codec::write_message(
            &mut stream,
            &Envelope {
                id: 11,
                request: Request::Whoami,
            },
        )
        .unwrap();
        let whoami_msg: ServerMessage = codec::read_message(&mut stream).unwrap().unwrap();
        match whoami_msg {
            ServerMessage::Response {
                id: 11,
                result: Ok(Response::Whoami(p)),
            } => {
                assert_eq!(p.kind, PrincipalKind::Iroh);
                assert_eq!(p.display, "iphone");
                assert_eq!(p.node.as_deref(), Some(phone_id.as_str()));
                assert_eq!(p.via.as_deref(), Some("iroh"));
            }
            other => panic!("unexpected whoami reply: {other:?}"),
        }

        // RevokePhone closes the active stream, removes peer from iroh-peers.json, and blocks reconnect.
        daemon.handle(
            &local,
            2,
            Request::RevokePhone {
                name: "iphone".into(),
            },
        );
        assert!(matches!(
            rx_local.recv_timeout(Duration::from_secs(2)),
            Ok(ServerMessage::Response {
                id: 2,
                result: Ok(Response::Ok)
            })
        ));

        // Active stream must see EOF / error promptly.
        let mut buf = [0u8; 16];
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        match stream.read(&mut buf) {
            Ok(0) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) => {}
            other => panic!("expected revoked iroh stream to close, got {other:?}"),
        }

        // Persisted iroh-peers.json must no longer contain the revoked peer.
        let persisted = std::fs::read_to_string(&peers_path).unwrap();
        assert!(!persisted.contains(&phone_id), "{persisted}");

        // Reconnect must fail to complete Hello because the peer is no longer in PeerGate.
        client.disconnect_peer(&target.endpoint_id());
        if let Ok(mut s2) = client.open_stream(&target, Duration::from_secs(3)) {
            let _ = s2.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = s2.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = codec::write_message(
                &mut s2,
                &Envelope {
                    id: 12,
                    request: Request::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        client: "iphone-revoked".into(),
                        ui: false,
                        capabilities: Vec::new(),
                    },
                },
            );
            let reply: Result<Option<ServerMessage>, _> = codec::read_message(&mut s2);
            assert!(
                matches!(reply, Ok(None) | Err(_)),
                "revoked peer must not complete Hello on reconnect: {reply:?}"
            );
        }

        client.shutdown();
        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrade_abort_guard_stops_and_restarts_iroh_listener() {
        let dir = temp_dir("upgrade-guard");
        let config = Config {
            iroh_listen: IrohListenConfig {
                enabled: true,
                secret_key_file: None,
                relay_url: None,
                discovery: false,
                peers: Vec::new(),
            },
            ..Default::default()
        };

        let daemon = Daemon::new(
            config.clone(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        daemon
            .iroh
            .configure_offline(&config.iroh_listen)
            .expect("start iroh listener");
        assert!(daemon.iroh.is_running());

        {
            let _guard = crate::upgrade::stop_iroh_with_abort_guard(&daemon);
            assert!(
                !daemon.iroh.is_running(),
                "iroh listener must be stopped before exec"
            );
            // Concurrent config reloads while the upgrade guard is held must keep Iroh stopped.
            daemon
                .iroh
                .configure_offline(&config.iroh_listen)
                .expect("configure while suspended succeeds as no-op");
            assert!(
                !daemon.iroh.is_running(),
                "concurrent configure must not restart iroh during upgrade handoff"
            );
        }
        assert!(
            daemon.iroh.is_running(),
            "dropping abort guard must restart iroh listener"
        );

        daemon.notify_shutdown();
        assert!(!daemon.iroh.is_running());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_reload_removing_peer_closes_active_daemon_stream() {
        let dir = temp_dir("reload-close");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let peer_sk = thurm_iroh::generate_secret_key();
        let peer_id = peer_sk.public().to_string();
        let cfg_with_peer = IrohListenConfig {
            enabled: true,
            secret_key_file: None,
            relay_url: None,
            discovery: false,
            peers: vec![IrohListenPeerConfig {
                name: Some("laptop".into()),
                endpoint_id: peer_id.clone(),
            }],
        };
        daemon
            .iroh
            .configure_offline(&cfg_with_peer)
            .expect("start iroh");
        let addr = daemon.iroh.local_addr().expect("local addr");
        let target = IrohTarget::from_endpoint_addr(&addr).expect("target");
        let client = offline_client(peer_sk);

        let mut stream = client
            .open_stream(&target, Duration::from_secs(5))
            .expect("connect allowed peer");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        codec::write_message(
            &mut stream,
            &Envelope {
                id: 1,
                request: Request::Hello {
                    version: thurm_proto::PROTOCOL_VERSION,
                    client: "laptop".into(),
                    ui: false,
                    capabilities: Vec::new(),
                },
            },
        )
        .unwrap();
        let hello: ServerMessage = codec::read_message(&mut stream).unwrap().unwrap();
        assert!(matches!(
            hello,
            ServerMessage::Response {
                id: 1,
                result: Ok(Response::Hello { .. })
            }
        ));

        // Reload config removing the peer in-place (same endpoint fingerprint).
        let cfg_without_peer = IrohListenConfig {
            peers: Vec::new(),
            ..cfg_with_peer
        };
        daemon
            .iroh
            .configure_offline(&cfg_without_peer)
            .expect("reload without peer");

        // Active stream must see EOF/close promptly (not read timeout).
        let mut buf = [0u8; 16];
        match stream.read(&mut buf) {
            Ok(0) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) => {}
            other => panic!("config reload removing peer must close stream, got {other:?}"),
        }

        client.shutdown();
        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn iroh_revoke_peer_keeps_statically_allowed_endpoint_live_and_preserves_other_sessions() {
        let dir = temp_dir("revoke-static-live");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let peer_sk = thurm_iroh::generate_secret_key();
        let peer_id = peer_sk.public().to_string();
        let cfg = IrohListenConfig {
            enabled: true,
            secret_key_file: None,
            relay_url: None,
            discovery: false,
            peers: vec![IrohListenPeerConfig {
                name: Some("static-laptop".into()),
                endpoint_id: peer_id.clone(),
            }],
        };
        daemon.iroh.configure_offline(&cfg).expect("start iroh");
        let addr = daemon.iroh.local_addr().expect("local addr");
        let target = IrohTarget::from_endpoint_addr(&addr).expect("target");
        let client = offline_client(peer_sk);

        let (local, rx_local) = daemon.add_client();
        *local.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        });

        // Unrelated mobile SSH/Tailscale session that must NOT be dropped by IrohRevokePeer.
        let (other_mobile, _rx_other) = daemon.add_client();
        other_mobile.mobile.store(true, Ordering::Relaxed);
        *other_mobile.principal.lock() = Some(Principal {
            kind: PrincipalKind::Tailscale,
            display: "other-phone".into(),
            ..Default::default()
        });

        // Pair the same endpoint_id under paired name "dual-peer" as well.
        daemon.handle(
            &local,
            1,
            Request::IrohAuthorizePeer {
                name: "dual-peer".into(),
                endpoint_id: peer_id.clone(),
            },
        );
        assert!(matches!(
            rx_local.recv_timeout(Duration::from_secs(2)),
            Ok(ServerMessage::Response {
                id: 1,
                result: Ok(Response::IrohStatus(_))
            })
        ));

        // Connect with the dual-allowed peer.
        let mut stream = client
            .open_stream(&target, Duration::from_secs(5))
            .expect("connect dual-allowed peer");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        codec::write_message(
            &mut stream,
            &Envelope {
                id: 10,
                request: Request::Hello {
                    version: thurm_proto::PROTOCOL_VERSION,
                    client: "dual".into(),
                    ui: false,
                    capabilities: Vec::new(),
                },
            },
        )
        .unwrap();
        let _: ServerMessage = codec::read_message(&mut stream).unwrap().unwrap();

        // Revoking a non-existent paired name must return an error.
        daemon.handle(
            &local,
            2,
            Request::IrohRevokePeer {
                name: "does-not-exist".into(),
            },
        );
        assert!(matches!(
            rx_local.recv_timeout(Duration::from_secs(2)),
            Ok(ServerMessage::Response {
                id: 2,
                result: Err(e)
            }) if e.contains("no paired iroh peer")
        ));

        // Revoking the paired entry removes it from iroh-peers.json, leaves the unrelated mobile
        // session untouched, AND keeps the statically allowed endpoint's live connection working!
        daemon.handle(
            &local,
            3,
            Request::IrohRevokePeer {
                name: "dual-peer".into(),
            },
        );
        assert!(matches!(
            rx_local.recv_timeout(Duration::from_secs(2)),
            Ok(ServerMessage::Response {
                id: 3,
                result: Ok(Response::IrohRevokeOutcome(ref o))
            }) if o.removed_paired == 1
                && o.revoked_endpoint_ids.is_empty()
                && o.still_statically_allowed == vec![peer_id.clone()]
                && o.status.paired_peers.len() == 1
                && o.status.paired_peers[0].source == "config"
        ));
        assert!(
            !other_mobile.revoked.load(Ordering::SeqCst),
            "IrohRevokePeer must not revoke unrelated mobile sessions"
        );

        // Existing stream MUST still answer Ping because the endpoint is statically allowed.
        codec::write_message(
            &mut stream,
            &Envelope {
                id: 11,
                request: Request::Ping,
            },
        )
        .unwrap();
        let pong: ServerMessage = codec::read_message(&mut stream).unwrap().unwrap();
        assert!(
            matches!(
                pong,
                ServerMessage::Response {
                    id: 11,
                    result: Ok(Response::Ok)
                }
            ),
            "statically allowed endpoint must stay live after unpairing: {pong:?}"
        );

        client.shutdown();
        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn storage_rejects_writable_dir_and_open_peers_file_and_supports_readonly_dir() {
        let dir = temp_dir("storage-perms");
        let srv = IrohServer::new_in_dir(Arc::new(AtomicUsize::new(0)), dir.clone());
        let peer_sk = thurm_iroh::generate_secret_key();
        let peer_id = peer_sk.public().to_string();

        // 1. Writable by group/other dir (0o775) fails closed.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        let err = srv
            .authorize_peer("phone", &peer_id)
            .expect_err("0o775 data dir must be rejected");
        assert!(
            err.contains("too open") || err.contains("writable"),
            "{err}"
        );

        // Restore 0o700 and authorize cleanly.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        srv.authorize_peer("phone", &peer_id)
            .expect("authorize in 0o700 dir");

        // 2. Group/other-accessible iroh-peers.json (0o644) fails closed AND surfaces in status().error.
        let peers_path = dir.join(PEERS_FILE);
        std::fs::set_permissions(&peers_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let srv2 = IrohServer::new_in_dir(Arc::new(AtomicUsize::new(0)), dir.clone());
        let st = srv2.status();
        assert!(
            st.error
                .as_deref()
                .is_some_and(|e| e.contains("0644") || e.contains("too open")),
            "status() must surface pairing registry read error: {st:?}"
        );

        // 3. Read-only directory (0o500) with no iroh-peers.json still reads cleanly for static config.
        let ro_dir = temp_dir("ro-static");
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let peers = read_paired_peers(&ro_dir).expect("read-only dir with no peers file succeeds");
        assert!(peers.is_empty());
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&ro_dir);
    }

    #[test]
    fn revoke_phone_does_not_skip_iroh_when_push_storage_fails() {
        let dir = temp_dir("revoke-independent");
        let state_dir = dir.join("state");
        let mut cfg = Config::default();
        cfg.push.relay = "http://127.0.0.1:9999".into();
        let daemon = Daemon::new(
            cfg,
            dir.join("d.sock"),
            state_dir.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        daemon.push.set_enabled(true);
        daemon.push.set_configured_relay("http://127.0.0.1:9999");
        let peer_sk = thurm_iroh::generate_secret_key();
        let peer_id = peer_sk.public().to_string();
        daemon
            .iroh
            .authorize_peer("phone", &peer_id)
            .expect("authorize iroh peer");

        // Register a push device, then replace push-devices.json parent/path with a directory so
        // push.revoke_named fails when saving, and verify RevokePhone STILL revokes the Iroh peer!
        let (local, rx_local) = daemon.add_client();
        *local.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        });
        daemon
            .push
            .register_with_policy(
                crate::push::Device {
                    device: "dev-1".into(),
                    relay: "http://127.0.0.1:9999".into(),
                    secret: "00".repeat(32),
                    host: "h".into(),
                    name: "phone".into(),
                    rules: thurm_proto::PushRules::default(),
                    push_start_gen: 0,
                },
                true,
            )
            .expect("register push device");
        // Make push-devices.json unwritable by replacing it with a directory so save_json fails.
        let push_file = state_dir.join("push-devices.json");
        let _ = std::fs::remove_file(&push_file);
        std::fs::create_dir_all(&push_file).unwrap();

        daemon.handle(
            &local,
            9,
            Request::RevokePhone {
                name: "phone".into(),
            },
        );
        let reply = rx_local.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            matches!(
                reply,
                ServerMessage::Response {
                    id: 9,
                    result: Err(ref e)
                } if e.contains("push revocation failed")
            ),
            "expected push failure to be surfaced: {reply:?}"
        );
        // Even though push storage failed, the Iroh peer MUST have been revoked!
        assert!(
            daemon.iroh.status().paired_peers.is_empty(),
            "iroh peer must still be revoked when push storage fails"
        );

        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn early_upgrade_abort_replays_deferred_iroh_disable() {
        let dir = temp_dir("early-upgrade-abort");
        let enabled_cfg = Config {
            iroh_listen: IrohListenConfig {
                enabled: true,
                secret_key_file: None,
                relay_url: None,
                discovery: false,
                peers: Vec::new(),
            },
            ..Default::default()
        };
        let daemon = Daemon::new(
            enabled_cfg.clone(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        daemon
            .iroh
            .configure_offline(&enabled_cfg.iroh_listen)
            .expect("start iroh listener");
        assert!(daemon.iroh.is_running());

        {
            // Simulate `upgrade::perform` failing after `set_handing_over(true)` and before
            // `stop_iroh_with_abort_guard` is installed.
            let _resume = crate::upgrade::begin_handoff_abort_guard(&daemon);
            daemon.set_handing_over(true);

            let mut disabled_cfg = enabled_cfg.clone();
            disabled_cfg.iroh_listen.enabled = false;
            daemon.apply_config(disabled_cfg);
            assert!(
                daemon.iroh.is_running(),
                "reload during handing_over must defer listener reconfiguration"
            );
        }

        // Dropping `_resume` clears `handing_over` and replays the deferred listener disable.
        assert!(
            !daemon.iroh.is_running(),
            "early upgrade abort must replay deferred iroh disable"
        );
        assert!(!daemon.iroh.status().enabled);

        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retired_iroh_disconnect_policy_preserves_replacement_listener_clients() {
        let dir = temp_dir("gen-sweep");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let peer_id = thurm_iroh::generate_secret_key().public().to_string();

        let (old_client, _rx_old) = daemon.add_client();
        old_client.iroh_generation.store(1, Ordering::Release);
        *old_client.principal.lock() = Some(Principal {
            kind: PrincipalKind::Iroh,
            display: "old".into(),
            node: Some(peer_id.clone()),
            via: Some("iroh".into()),
            ..Default::default()
        });

        let (new_client, _rx_new) = daemon.add_client();
        new_client.iroh_generation.store(2, Ordering::Release);
        *new_client.principal.lock() = Some(Principal {
            kind: PrincipalKind::Iroh,
            display: "new".into(),
            node: Some(peer_id),
            via: Some("iroh".into()),
            ..Default::default()
        });

        daemon
            .iroh
            .apply_disconnect_policy(DisconnectPolicy::RetiredIroh { before_gen: 2 });

        assert!(
            old_client.revoked.load(Ordering::SeqCst),
            "retired listener client (gen 1) must be disconnected"
        );
        assert!(
            !new_client.revoked.load(Ordering::SeqCst),
            "replacement listener client (gen 2) must NOT be disconnected"
        );

        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_rename_dir_sync_failure_still_reconciles_gate_and_disconnects_revoked_peer() {
        let dir = temp_dir("post-rename-fsync");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let cfg = IrohListenConfig {
            enabled: true,
            secret_key_file: None,
            relay_url: None,
            discovery: false,
            peers: Vec::new(),
        };
        daemon.iroh.configure_offline(&cfg).expect("start iroh");
        let addr = daemon.iroh.local_addr().expect("local addr");
        let target = IrohTarget::from_endpoint_addr(&addr).expect("target");

        let peer_sk = thurm_iroh::generate_secret_key();
        let peer_id = peer_sk.public().to_string();
        let client = offline_client(peer_sk);

        daemon
            .iroh
            .authorize_peer("laptop", &peer_id)
            .expect("authorize peer");

        let mut stream = client
            .open_stream(&target, Duration::from_secs(5))
            .expect("connect authorized peer");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        codec::write_message(
            &mut stream,
            &Envelope {
                id: 1,
                request: Request::Hello {
                    version: thurm_proto::PROTOCOL_VERSION,
                    client: "laptop".into(),
                    ui: false,
                    capabilities: Vec::new(),
                },
            },
        )
        .unwrap();
        let _: ServerMessage = codec::read_message(&mut stream).unwrap().unwrap();

        let (local, rx_local) = daemon.add_client();
        *local.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        });

        // Inject a directory fsync failure AFTER renameat publishes the updated iroh-peers.json.
        FAIL_NEXT_DIR_FSYNC.store(true, Ordering::SeqCst);
        daemon.handle(
            &local,
            42,
            Request::IrohRevokePeer {
                name: "laptop".into(),
            },
        );
        let reply = rx_local.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            matches!(
                reply,
                ServerMessage::Response {
                    id: 42,
                    result: Err(ref e)
                } if e.contains("directory sync failed")
            ),
            "expected post-rename durability error to be reported: {reply:?}"
        );

        // Even though dir fsync failed, the live gate and active stream MUST be reconciled with
        // the published on-disk registry (peer removed & stream closed).
        assert!(
            daemon.iroh.status().paired_peers.is_empty(),
            "live status must reflect published removal after post-rename fsync failure"
        );
        let mut buf = [0u8; 16];
        match stream.read(&mut buf) {
            Ok(0) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) => {}
            other => panic!(
                "revoked stream must close despite post-rename dir fsync failure, got {other:?}"
            ),
        }

        // Reconnect must also be rejected because PeerGate was updated.
        client.disconnect_peer(&target.endpoint_id());
        if let Ok(mut s2) = client.open_stream(&target, Duration::from_secs(3)) {
            let _ = s2.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = s2.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = codec::write_message(
                &mut s2,
                &Envelope {
                    id: 2,
                    request: Request::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        client: "laptop-after-fsync-fail".into(),
                        ui: false,
                        capabilities: Vec::new(),
                    },
                },
            );
            let reply: Result<Option<ServerMessage>, _> = codec::read_message(&mut s2);
            assert!(
                matches!(reply, Ok(None) | Err(_)),
                "peer must not reconnect after post-rename fsync failure: {reply:?}"
            );
        }

        client.shutdown();
        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revoke_peer_reports_static_config_peer_even_when_listener_is_disabled() {
        let dir = temp_dir("disabled-static-revoke");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let peer_sk = thurm_iroh::generate_secret_key();
        let peer_id = PeerId::from_inner(peer_sk.public());
        let peer_id_str = peer_id.to_string();

        let disabled_cfg = IrohListenConfig {
            enabled: false,
            secret_key_file: None,
            relay_url: None,
            discovery: false,
            peers: vec![thurm_config::IrohListenPeerConfig {
                endpoint_id: peer_id_str.clone(),
                name: Some("static-laptop".into()),
            }],
        };
        daemon
            .iroh
            .configure_offline(&disabled_cfg)
            .expect("configure disabled with static peer");
        assert!(!daemon.iroh.is_running());

        daemon
            .iroh
            .authorize_peer("laptop", &peer_id_str)
            .expect("authorize overlapping paired peer");

        let outcome = daemon
            .iroh
            .revoke_peer_named("laptop")
            .expect("revoke paired peer while listener disabled");
        assert_eq!(outcome.removed_paired_count, 1);
        assert!(
            outcome.disconnected_ids.is_empty(),
            "statically allowed peer must not be classified as fully revoked"
        );
        assert_eq!(
            outcome.still_statically_allowed,
            vec![peer_id],
            "still_statically_allowed must report static config peer even while listener is disabled"
        );

        let enabled_cfg = IrohListenConfig {
            enabled: true,
            ..disabled_cfg
        };
        daemon
            .iroh
            .configure_offline(&enabled_cfg)
            .expect("re-enable iroh listener");
        let addr = daemon.iroh.local_addr().expect("local addr");
        let target = IrohTarget::from_endpoint_addr(&addr).expect("target");
        let client = offline_client(peer_sk);
        let mut stream = client
            .open_stream(&target, Duration::from_secs(5))
            .expect("static peer should still connect after re-enabling listener");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        codec::write_message(
            &mut stream,
            &Envelope {
                id: 1,
                request: Request::Hello {
                    version: thurm_proto::PROTOCOL_VERSION,
                    client: "static-laptop".into(),
                    ui: false,
                    capabilities: Vec::new(),
                },
            },
        )
        .unwrap();
        let reply: ServerMessage = codec::read_message(&mut stream).unwrap().unwrap();
        assert!(matches!(
            reply,
            ServerMessage::Response {
                id: 1,
                result: Ok(Response::Hello { .. })
            }
        ));

        client.shutdown();
        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrade_abort_replay_cannot_overwrite_newer_disabling_reload() {
        let dir = temp_dir("abort-replay-order");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let mut cfg_enabled = Config::default();
        cfg_enabled.iroh_listen.enabled = true;
        cfg_enabled.iroh_listen.discovery = false;
        let cfg_disabled = Config::default();

        // Case 1: newer disabling apply_config runs AFTER handing_over is cleared and BEFORE
        // reapply_deferred_listener_configs acquires listener_config_lock.
        daemon.set_handing_over(true);
        daemon.apply_config(cfg_enabled.clone());
        assert!(!daemon.iroh.is_running());

        daemon.set_handing_over(false);
        daemon.apply_config(cfg_disabled.clone());
        daemon.reapply_deferred_listener_configs();
        assert!(
            !daemon.iroh.status().enabled && !daemon.iroh.is_running(),
            "stale deferred replay must not re-enable listener after newer disabling apply_config"
        );

        // Case 2: concurrent abort replay and newer disabling apply_config racing on the lock
        // must always converge to the newer disabled config.
        for _ in 0..3 {
            daemon.set_handing_over(true);
            daemon.apply_config(cfg_enabled.clone());
            let gate = std::sync::Arc::new(std::sync::Barrier::new(3));
            let d1 = Arc::clone(&daemon);
            let g1 = Arc::clone(&gate);
            let t_replay = std::thread::spawn(move || {
                g1.wait();
                d1.set_handing_over(false);
                d1.reapply_deferred_listener_configs();
            });
            let d2 = Arc::clone(&daemon);
            let g2 = Arc::clone(&gate);
            let c2 = cfg_disabled.clone();
            let t_disable = std::thread::spawn(move || {
                g2.wait();
                // Wait until handing_over is cleared so this represents the post-abort disable.
                while d2.handing_over.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                d2.apply_config(c2);
            });
            gate.wait();
            t_replay.join().unwrap();
            t_disable.join().unwrap();
            assert!(
                !daemon.iroh.status().enabled && !daemon.iroh.is_running(),
                "concurrent abort replay and disabling apply_config must leave listener disabled"
            );
        }

        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn isolated_unavailable_fails_closed_without_binding_in_process() {
        let dir = temp_dir("isolated-unavailable");
        let srv = IrohServer::new_isolated_unavailable(
            Arc::new(AtomicUsize::new(0)),
            dir.clone(),
            "helper binary missing".into(),
        );
        assert!(srv.is_isolated());

        let enabled = IrohListenConfig {
            enabled: true,
            discovery: false,
            ..Default::default()
        };
        let err = srv.configure(&enabled).unwrap_err();
        assert!(err.contains("helper binary missing"), "{err}");
        assert!(!srv.is_running());
        let st = srv.status();
        assert!(st.enabled);
        assert!(!st.running);
        assert!(st.error.as_deref().unwrap_or("").contains("helper binary missing"));

        let disabled = IrohListenConfig::default();
        srv.configure(&disabled).expect("disable clears error");
        let st2 = srv.status();
        assert!(!st2.enabled);
        assert!(!st2.running);
        assert!(st2.error.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn isolated_status_refreshes_live_relay_and_authorize_surfaces_set_peers_failure() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = temp_dir("isolated-live-status");
        let stub_exe = dir.join("relay-changing-helper.sh");
        let ep_id = PeerId::from(thurm_iroh::generate_secret_key().public()).to_string();
        // Configure returns no relay yet; subsequent Status returns a home relay URL;
        // SetPeers returns ok=false to verify authorize_peer surfaces live apply failure.
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line <&3; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"cmd":"configure"'*)
      printf '{{"id":%s,"ok":true,"running":true,"endpoint_id":"{ep}","relay_url":null}}\n' "$id" >&3
      ;;
    *'"cmd":"status"'*)
      printf '{{"id":%s,"ok":true,"running":true,"endpoint_id":"{ep}","relay_url":"https://relay-live.example.com"}}\n' "$id" >&3
      ;;
    *'"cmd":"set_peers"'*)
      printf '{{"id":%s,"ok":false,"running":true,"endpoint_id":"{ep}","error":"simulated peer update failure"}}\n' "$id" >&3
      ;;
    *)
      printf '{{"id":%s,"ok":true,"running":true,"endpoint_id":"{ep}"}}\n' "$id" >&3
      ;;
  esac
done
"#,
            ep = ep_id
        );
        std::fs::write(&stub_exe, script).unwrap();
        std::fs::set_permissions(&stub_exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let srv = IrohServer::new_isolated_with_backoff(
            Arc::new(AtomicUsize::new(0)),
            dir.clone(),
            stub_exe,
            Duration::from_secs(60),
        );
        let peer_id = PeerId::from(thurm_iroh::generate_secret_key().public()).to_string();

        // While disabled, authorize_peer succeeds cleanly.
        srv.authorize_peer("offline-phone", &peer_id)
            .expect("pairing while disabled must succeed");

        let cfg = IrohListenConfig {
            enabled: true,
            discovery: false,
            ..Default::default()
        };
        srv.configure_offline(&cfg).expect("configure stub helper");

        // status() must issue a live Status RPC and see the newly connected relay URL.
        let st = srv.status();
        assert!(st.running);
        assert_eq!(
            st.relay_url.as_deref(),
            Some("https://relay-live.example.com"),
            "status() must report live helper relay_url: {st:?}"
        );

        // When SetPeers fails on a live helper, authorize_peer must return an error rather than
        // claiming live pairing succeeded.
        let peer2 = PeerId::from(thurm_iroh::generate_secret_key().public()).to_string();
        let err = srv
            .authorize_peer("live-phone", &peer2)
            .expect_err("failed live SetPeers must return error");
        assert!(err.contains("iroh-peers.json"), "{err}");

        srv.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn isolated_adopt_preserves_queued_stream_until_configure_completes() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::net::{UnixDatagram, UnixStream};

        let dir = temp_dir("isolated-adopt-queued");
        let stub_exe = dir.join("adopt-helper.sh");
        let peer_sk = thurm_iroh::generate_secret_key();
        let peer_id = PeerId::from(peer_sk.public());
        let ep_id = PeerId::from(thurm_iroh::generate_secret_key().public()).to_string();

        // Simulate an already-running helper that answers Status and Configure (in_place_reused).
        let (ctl_parent, ctl_child) = UnixStream::pair().unwrap();
        let (stream_parent, stream_child) = UnixDatagram::pair().unwrap();
        let ep_bg = ep_id.clone();
        let child_thread = std::thread::spawn(move || {
            use std::io::{BufRead as _, BufReader};
            let mut writer = ctl_child.try_clone().unwrap();
            let mut reader = BufReader::new(ctl_child);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let id = v["id"].as_u64().unwrap();
                let cmd = v["cmd"].as_str().unwrap();
                let reply = if cmd == "configure" {
                    serde_json::json!({
                        "id": id,
                        "ok": true,
                        "running": true,
                        "in_place_reused": true,
                        "previous_generation": 1,
                        "endpoint_id": ep_bg,
                    })
                } else {
                    serde_json::json!({
                        "id": id,
                        "ok": true,
                        "running": true,
                        "endpoint_id": ep_bg,
                    })
                };
                let mut out = serde_json::to_string(&reply).unwrap();
                out.push('\n');
                let _ = writer.write_all(out.as_bytes());
                let _ = writer.flush();
                line.clear();
            }
        });

        let (delivered_tx, delivered_rx) = crossbeam_channel::bounded(2);
        let sup = HelperSupervisor::with_backoff(
            stub_exe,
            Duration::from_secs(60),
            move |stream, gen_id| {
                let _ = delivered_tx.send((stream.peer_id(), gen_id));
            },
        );
        // Queue a stream handoff BEFORE adopt() — simulating a peer connecting during SIGUSR2!
        let (_a, b) = UnixStream::pair().unwrap();
        let b_fd: OwnedFd = b.into();
        let notice = serde_json::json!({
            "peer_id": peer_id.to_string(),
            "peer_name": "during-upgrade",
            "generation": 1
        })
        .to_string();
        crate::iroh_helper::send_stream_fd(&stream_child, notice.as_bytes(), b_fd.as_raw_fd())
            .unwrap();
        drop(b_fd);

        let ctl_owned: OwnedFd = ctl_parent.into();
        let stream_owned: OwnedFd = stream_parent.into();
        let handoff = IrohHandoff {
            pid: std::process::id() as i32,
            ctl_fd: std::os::fd::IntoRawFd::into_raw_fd(ctl_owned),
            stream_fd: std::os::fd::IntoRawFd::into_raw_fd(stream_owned),
        };
        sup.adopt(handoff);

        // Must NOT drain/deliver the queued stream before policy is installed!
        assert!(
            delivered_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "adopted helper must keep stream receiver paused until configure completes"
        );

        // Once parent installs allowlist and unpauses, the queued stream is delivered intact!
        sup.resume_stream_rx();
        let (got_peer, got_gen) = delivered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("queued stream must be delivered once resumed");
        assert_eq!(got_peer, peer_id);
        assert_eq!(got_gen, 1);

        drop(stream_child);
        sup.stop();
        let _ = child_thread.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn initial_spawn_failure_arms_recovery_and_clears_status_error_on_retry() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = temp_dir("spawn-fail-recovery");
        let stub_exe = dir.join("appearing-helper.sh");
        let ep_id = PeerId::from(thurm_iroh::generate_secret_key().public()).to_string();

        // Start with a non-existent helper executable so `ensure_spawned` fails transiently.
        let server = IrohServer::new_isolated_with_backoff(
            Arc::new(AtomicUsize::new(0)),
            dir.clone(),
            stub_exe.clone(),
            Duration::from_millis(40),
        );
        let cfg = IrohListenConfig {
            enabled: true,
            ..Default::default()
        };
        let err = server
            .configure_offline(&cfg)
            .expect_err("initial configure should fail while helper exe is absent");
        assert!(!err.is_empty());
        assert!(
            server.status().error.is_some(),
            "status should surface initial spawn error before recovery"
        );

        // Now materialize the helper executable WITHOUT calling `configure` again.
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line <&3; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  printf '{{"id":%s,"ok":true,"running":true,"endpoint_id":"{ep}","relay_url":"https://relay.example.com"}}\n' "$id" >&3
done
"#,
            ep = ep_id
        );
        std::fs::write(&stub_exe, script).unwrap();
        std::fs::set_permissions(&stub_exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let st = server.status();
            if st.running && st.error.is_none() {
                assert_eq!(st.endpoint_id.as_deref(), Some(ep_id.as_str()));
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "supervised recovery must recover from spawn failure and clear status.error: {st:?}"
            );
            std::thread::sleep(Duration::from_millis(30));
        }

        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delayed_startup_does_not_overwrite_completed_disabling_reload() {
        let dir = temp_dir("delayed-startup-reload");
        let mut initial_cfg = Config::default();
        initial_cfg.iroh_listen.enabled = true;
        initial_cfg.iroh_listen.discovery = false;
        let daemon = Daemon::new(
            initial_cfg,
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        // Simulate a local ReloadConfig disabling `[iroh.listen]` completing BEFORE the async
        // `iroh-startup` worker runs `start_iroh_from_startup`.
        let mut disabled_cfg = Config::default();
        disabled_cfg.iroh_listen.enabled = false;
        daemon.apply_config(disabled_cfg);

        // Now the delayed startup worker runs; it must read the current config under
        // `listener_config_lock` and keep the listener disabled.
        daemon.start_iroh_from_startup(None);

        let st = daemon.iroh.status();
        assert!(
            !st.enabled && !st.running,
            "delayed startup must not re-enable Iroh after a completed disabling reload: {st:?}"
        );
        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
