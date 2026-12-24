//! Remote workspaces for the app: the tunnel supervisors (one per enabled `[[remote]]`), the
//! install and handoff operations, and the policy for remote panes. See `thurm.h`.

use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::{Mutex, RwLock};
use serde::Deserialize;
use serde_json::{Value, json};
use thurm_config::Config;
use thurm_config::project::TaskBackend;
use thurm_remote::add;
use thurm_remote::doctor;
use thurm_remote::forward::{self, Forwards};
use thurm_remote::handoff::{self, Registry, SshHost};
use thurm_remote::handoff_bundle::{self, HandoffBundleInput};
use thurm_remote::install::{self, Method};
use thurm_remote::task::{
    self, CleanupTaskOptions, CreateTaskOptions, MergeStrategy, MergeTaskOptions, TaskBackendKind,
    TaskRegistry, TaskStores,
};
use thurm_remote::tunnel::Supervisor;
use thurm_remote::{RemoteExec, Ssh, SshError, pairing, policy};

use crate::{Ctx, into_c, opt_str, thurm_remote_status_cb};

struct ManagedSupervisor {
    supervisor: Supervisor,
    stopped: Arc<AtomicBool>,
}

/// Default capabilities sent in `Hello` when connecting to an in-process `thurm-direct` host on
/// desktop: intentionally empty (desktop has no mobile pager/relay capabilities and no
/// plugin-UI/forwards; opt-in capabilities like `CAP_PANE_UID` use `_with_flags`).
const DIRECT_DESKTOP_CAPABILITIES: &[&str] = &[];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectHostPhase {
    Ready,
    Connecting,
    Connected,
    Offline,
    NeedsAttention,
}

impl DirectHostPhase {
    fn to_tunnel_phase(self) -> thurm_remote::tunnel::Phase {
        match self {
            DirectHostPhase::Ready | DirectHostPhase::Connected => {
                thurm_remote::tunnel::Phase::Connected
            }
            DirectHostPhase::Connecting => thurm_remote::tunnel::Phase::Connecting,
            DirectHostPhase::Offline => thurm_remote::tunnel::Phase::Reconnecting,
            DirectHostPhase::NeedsAttention => thurm_remote::tunnel::Phase::NeedsAttention,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DirectDestination {
    host: String,
    user: Option<String>,
    host_keys: Vec<String>,
    identity_file: Option<String>,
    wireguard: Option<String>,
    wg_cfg: Option<thurm_config::WireGuardConfig>,
    transport: thurm_config::DirectTransport,
    mosh_server: Option<String>,
    mosh_ports: Option<String>,
}

impl DirectDestination {
    fn from_config(r: &thurm_config::RemoteConfig, cfg: &Config) -> Self {
        Self {
            host: r.host.clone(),
            user: r.user.clone(),
            host_keys: r.host_keys.clone(),
            identity_file: r.identity_file.clone(),
            wireguard: r.wireguard.clone(),
            wg_cfg: r
                .wireguard
                .as_deref()
                .and_then(|name| cfg.wireguard(name).cloned()),
            transport: r.effective_transport(),
            mosh_server: r.mosh_server.clone(),
            mosh_ports: r.mosh_ports.clone(),
        }
    }
}

struct DirectHostState {
    name: String,
    phase: DirectHostPhase,
    attention_kind: Option<String>,
    message: Option<String>,
    connection_id: Option<u64>,
    last_disconnected_id: u64,
    settings: u64,
    destination: DirectDestination,
}

impl DirectHostState {
    fn to_status(&self) -> thurm_remote::tunnel::Status {
        let dummy = thurm_config::RemoteConfig {
            name: self.name.clone(),
            host: self.destination.host.clone(),
            mode: thurm_config::RemoteMode::Direct,
            enabled: true,
            ..Default::default()
        };
        let mut status = thurm_remote::tunnel::Status::new_direct(
            &dummy,
            self.phase.to_tunnel_phase(),
            self.message.clone(),
        );
        status.settings = self.settings;
        status
    }
}

struct Manager {
    supervisors: HashMap<String, ManagedSupervisor>,
    direct_hosts: HashMap<String, DirectHostState>,
    cb_gen: u64,
    /// Where each paired `[[remote]]` pointed at the last sync.
    destinations: HashMap<String, Destination>,
}

/// Where a `[[remote]]` reaches its daemon: its ssh target, socket, tailnet address,
/// WireGuard profile configuration, and Iroh target. A host whose destination changes under the
/// same name is another machine to its forwards.
type Destination = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<thurm_config::WireGuardConfig>,
    Option<thurm_config::IrohRemoteTarget>,
);

fn destination(r: &thurm_config::RemoteConfig, cfg: &Config) -> Destination {
    (
        r.host.clone(),
        r.socket.clone(),
        r.tailnet.clone(),
        r.wireguard.clone(),
        r.wireguard
            .as_deref()
            .and_then(|name| cfg.wireguard(name).cloned()),
        r.iroh.clone(),
    )
}

/// The paired hosts of `cfg` that point elsewhere than they did in `before`.
fn moved(before: &HashMap<String, Destination>, cfg: &Config) -> Vec<String> {
    cfg.remote
        .iter()
        .filter(|r| r.mode != thurm_config::RemoteMode::Direct)
        .filter(|r| before.get(&r.name).is_some_and(|d| *d != destination(r, cfg)))
        .map(|r| r.name.clone())
        .collect()
}

static MANAGER: Mutex<Option<Manager>> = Mutex::new(None);

#[derive(Clone, Copy)]
struct StatusCallback {
    generation: u64,
    cb: thurm_remote_status_cb,
    ctx: Ctx,
}

/// Where forward and supervisor changes are reported: guarded by an `RwLock` so
/// `thurm_remotes_stop` / `thurm_remotes_start` drain all in-flight `emit` calls before
/// clearing or replacing `ctx`.
static FORWARD_CB: RwLock<Option<StatusCallback>> = RwLock::new(None);
static CALLBACK_GEN: AtomicU64 = AtomicU64::new(1);

/// This app's forwards ([`forward`]).
fn forwards() -> &'static Forwards {
    static FORWARDS: std::sync::OnceLock<Forwards> = std::sync::OnceLock::new();
    FORWARDS.get_or_init(|| {
        let f = Forwards::default();
        report_changes(&f, |report| {
            let guard = FORWARD_CB.read();
            if let Some(target) = *guard {
                emit(target.cb, target.ctx, report);
            }
        });
        f
    })
}

/// Reports each change of `f` to `out` as `{forwards, change}`: every open forward and what
/// changed, each forward as the app reads it ([`forward_json`]). One report at a time, each
/// built and sent together: one built earlier is never sent after one built later, so the last
/// list the app gets is the one in force. A forward's connections coming and going are reported
/// the same way, with no `change`: only the numbers in the list differ.
fn report_changes(f: &Forwards, out: impl Fn(&str) + Send + Sync + 'static) {
    let in_order = Arc::new(Mutex::new(()));
    let out = Arc::new(out);
    let (me, one, send) = (f.clone(), in_order.clone(), out.clone());
    f.on_change(move |change| {
        let _one_at_a_time = one.lock();
        let report = json!({ "forwards": forward_list(&me), "change": change_json(&change) });
        send(&report.to_string());
    });
    let me = f.clone();
    f.on_connections(move || {
        let _one_at_a_time = in_order.lock();
        let report = json!({ "forwards": forward_list(&me) });
        out(&report.to_string());
    });
}

/// `change` with its forward as [`forward_json`] gives it (`local_port`, `url`).
fn change_json(change: &forward::Change) -> Value {
    match change {
        forward::Change::Opened { forward } => {
            json!({ "change": "opened", "forward": forward_json(forward, None) })
        }
        forward::Change::Linked { forward } => {
            json!({ "change": "linked", "forward": forward_json(forward, None) })
        }
        forward::Change::Closed { forward, why } => {
            json!({ "change": "closed", "why": why, "forward": forward_json(forward, None) })
        }
    }
}

/// Every forward, with the URL it opens at and the connections it carries now.
fn forward_list(f: &Forwards) -> Vec<Value> {
    let connections = f.connections();
    f.list()
        .iter()
        .map(|fw| {
            let mut v = forward_json(fw, None);
            v["connections"] = connections.get(&fw.id).copied().unwrap_or(0).into();
            v
        })
        .collect()
}

/// The forward's JSON for the app; `url` the link it opens at: `url` (the link it was just
/// opened for) or the one it was last opened for, rewritten to the forward's bound local
/// listeners; else its root over http on a bound local loopback address.
fn forward_json(fw: &forward::Forward, url: Option<&str>) -> Value {
    let url = fw.local_url(url);
    json!({
        "id": fw.id,
        "host": fw.host,
        "remote_port": fw.remote_port,
        "local_port": fw.local,
        "url": url,
    })
}

fn emit(cb: thurm_remote_status_cb, ctx: Ctx, json: &str) {
    if let (Some(cb), Ok(s)) = (cb, std::ffi::CString::new(json)) {
        unsafe { cb(ctx.0, s.as_ptr()) };
    }
}

/// Brings `f` in line with the config: closes the forwards of a host pointed elsewhere (before
/// its tunnel moves) and of a host removed or turned off, and remembers where each host points.
/// A config that could not be read changes nothing: an empty list in its place would close
/// every forward, though no host went anywhere.
fn reconcile_forwards(
    f: &Forwards,
    destinations: &mut HashMap<String, Destination>,
    cfg: Result<&Config, String>,
) {
    let cfg = match cfg {
        Ok(c) => c,
        Err(e) => {
            log::warn!("forwards kept as they are: the config could not be read: {e}");
            return;
        }
    };
    // Before the supervisors move their tunnels: a forward opened for the old destination must
    // not start reaching the new one. Direct hosts never participate in forwards.
    for name in moved(destinations, cfg) {
        f.host_moved(&name);
    }
    *destinations = cfg
        .remote
        .iter()
        .filter(|r| r.mode != thurm_config::RemoteMode::Direct)
        .map(|r| (r.name.clone(), destination(r, cfg)))
        .collect();
    let enabled: Vec<&str> = cfg
        .remote
        .iter()
        .filter(|r| r.enabled && r.mode != thurm_config::RemoteMode::Direct)
        .map(|r| r.name.as_str())
        .collect();
    f.retain_hosts(&enabled);
}

struct SyncResult {
    removed: Vec<ManagedSupervisor>,
    retain_wg: Option<Vec<String>>,
    direct_updates: Vec<thurm_remote::tunnel::Status>,
    direct_removed: Vec<String>,
    cb_gen: u64,
}

/// Starts or stops supervisors so they match the config's enabled remotes; updates changed
/// ones. Returns removed supervisors so callers can stop them outside `MANAGER.lock()`.
fn sync(m: &mut Manager) -> SyncResult {
    sync_with(m, Config::load().map_err(|e| e.to_string()))
}

/// [`sync`] with the config `loaded`. One that could not be read (being rewritten) changes
/// nothing: taken for no hosts, it would stop every tunnel, and every forward with it.
fn sync_with(m: &mut Manager, loaded: Result<Config, String>) -> SyncResult {
    let cfg = match loaded {
        Ok(cfg) => cfg,
        Err(e) => {
            log::warn!("remotes kept as they are: the config could not be read: {e}");
            return SyncResult {
                removed: Vec::new(),
                retain_wg: None,
                direct_updates: Vec::new(),
                direct_removed: Vec::new(),
                cb_gen: m.cb_gen,
            };
        }
    };
    reconcile_forwards(forwards(), &mut m.destinations, Ok(&cfg));
    let retain_wg: Vec<String> = cfg
        .remote
        .iter()
        .filter(|r| r.enabled)
        .filter_map(|r| r.wireguard.clone())
        .collect();
    let wanted_paired: HashMap<String, thurm_config::RemoteConfig> = cfg
        .remote
        .iter()
        .filter(|r| r.mode != thurm_config::RemoteMode::Direct)
        .map(|r| (r.name.clone(), r.clone()))
        .collect();
    let wanted_direct: HashMap<String, thurm_config::RemoteConfig> = cfg
        .remote
        .iter()
        .filter(|r| r.enabled && r.mode == thurm_config::RemoteMode::Direct)
        .map(|r| (r.name.clone(), r.clone()))
        .collect();

    let gone_direct: Vec<String> = m
        .direct_hosts
        .keys()
        .filter(|name| !wanted_direct.contains_key(*name))
        .cloned()
        .collect();
    for name in &gone_direct {
        m.direct_hosts.remove(name);
    }

    let gone: Vec<String> = m
        .supervisors
        .keys()
        .filter(|name| !wanted_paired.contains_key(*name))
        .cloned()
        .collect();
    let removed: Vec<ManagedSupervisor> = gone
        .iter()
        .filter_map(|n| m.supervisors.remove(n))
        .collect();
    for s in &removed {
        s.stopped.store(true, Ordering::Release);
    }

    let mut direct_updates = Vec::new();
    for (name, r) in &wanted_direct {
        let dest = DirectDestination::from_config(r, &cfg);
        match m.direct_hosts.get_mut(name) {
            Some(existing) => {
                if existing.destination != dest {
                    existing.destination = dest;
                    existing.settings = existing.settings.saturating_add(1);
                    if existing.phase != DirectHostPhase::Connected {
                        existing.phase = DirectHostPhase::Ready;
                        existing.attention_kind = None;
                        existing.message = None;
                    }
                    direct_updates.push(existing.to_status());
                }
            }
            None => {
                let state = DirectHostState {
                    name: name.clone(),
                    phase: DirectHostPhase::Ready,
                    attention_kind: None,
                    message: None,
                    connection_id: None,
                    last_disconnected_id: 0,
                    settings: 0,
                    destination: dest,
                };
                direct_updates.push(state.to_status());
                m.direct_hosts.insert(name.clone(), state);
            }
        }
    }

    let ssh_agent = thurm_remote::SshAgentConfig {
        agent: cfg.ssh_agent,
        custom_socket: cfg.ssh_agent_socket.clone(),
    };
    for (name, r) in wanted_paired {
        let wg_cfg = r
            .wireguard
            .as_deref()
            .and_then(|wg| cfg.wireguard(wg).cloned());
        match m.supervisors.get(&name) {
            Some(s) => match s
                .supervisor
                .update_with_config(r, wg_cfg, Some(ssh_agent.clone()))
            {
                // Forwards to a moved host open again once a connection with these settings
                // (the new destination's) is up.
                Ok(()) => forwards().await_settings(&name, s.supervisor.settings()),
                // Not taken (an ssh target it can't use): the tunnel keeps where it goes, and
                // the host's panes are still there, so its forwards may open once it is
                // connected with the settings it has.
                Err(e) => {
                    log::warn!("remote {name}: {e}");
                    forwards().await_settings(&name, s.supervisor.settings());
                }
            },
            None => {
                let ssh = match r
                    .ssh_target()
                    .map(|t| {
                        Ssh::new(t).map(|s| {
                            s.with_ssh_agent(cfg.ssh_agent, cfg.ssh_agent_socket.clone())
                        })
                    })
                    .transpose()
                {
                    Ok(s) => s,
                    Err(e) => {
                        log::warn!("remote {name}: {e}");
                        continue;
                    }
                };
                let my_gen = m.cb_gen;
                let stopped = Arc::new(AtomicBool::new(false));
                let cb_stopped = stopped.clone();
                let tunnel = forwards().host_started(&name);
                let sup = Supervisor::start_with_wireguard(r, ssh, wg_cfg, true, move |status| {
                    if status.phase == thurm_remote::tunnel::Phase::Connected {
                        forwards().host_connected(&status.name, tunnel, status.settings);
                    }
                    if cb_stopped.load(Ordering::Acquire) {
                        return;
                    }
                    if let Ok(j) = serde_json::to_string(status) {
                        let guard = FORWARD_CB.read();
                        if !cb_stopped.load(Ordering::Acquire)
                            && let Some(target) = *guard
                            && target.generation == my_gen
                        {
                            emit(target.cb, target.ctx, &j);
                        }
                    }
                });
                m.supervisors.insert(
                    name,
                    ManagedSupervisor {
                        supervisor: sup,
                        stopped,
                    },
                );
            }
        }
    }
    SyncResult {
        removed,
        retain_wg: Some(retain_wg),
        direct_updates,
        direct_removed: gone_direct,
        cb_gen: m.cb_gen,
    }
}

fn emit_direct_status(cb_gen: u64, status: &thurm_remote::tunnel::Status) {
    thurm_remote::tunnel::write_state_file(status);
    if let Ok(j) = serde_json::to_string(status) {
        let guard = FORWARD_CB.read();
        if let Some(target) = *guard
            && target.generation == cb_gen
        {
            emit(target.cb, target.ctx, &j);
        }
    }
}

fn finish_sync(result: SyncResult) {
    for name in result.direct_removed {
        thurm_remote::tunnel::remove_state_file(&name);
    }
    for status in &result.direct_updates {
        emit_direct_status(result.cb_gen, status);
    }
    let evicted_wg = result
        .retain_wg
        .map(|keep| {
            let refs: Vec<&str> = keep.iter().map(String::as_str).collect();
            thurm_remote::wireguard::WgPool::shared().retain_profiles(&refs)
        })
        .unwrap_or_default();
    let stale_bridges = prune_finished_terminal_bridges();
    stop_later_all(result.removed, evicted_wg, stale_bridges);
}

const MAX_TERMINAL_BRIDGES: usize = 64;
static TERMINAL_BRIDGES: Mutex<Vec<thurm_remote::wireguard::WgTcpBridge>> = Mutex::new(Vec::new());

fn prune_finished_terminal_bridges() -> Vec<thurm_remote::wireguard::WgTcpBridge> {
    let mut guard = TERMINAL_BRIDGES.lock();
    let mut finished = Vec::new();
    let mut active = Vec::with_capacity(guard.len());
    for bridge in guard.drain(..) {
        if bridge.is_finished() {
            finished.push(bridge);
        } else {
            active.push(bridge);
        }
    }
    *guard = active;
    finished
}

fn retain_terminal_bridge(bridge: thurm_remote::wireguard::WgTcpBridge) -> Result<(), String> {
    let (finished, full) = {
        let mut guard = TERMINAL_BRIDGES.lock();
        let mut finished = Vec::new();
        let mut active = Vec::with_capacity(guard.len());
        for existing in guard.drain(..) {
            if existing.is_finished() {
                finished.push(existing);
            } else {
                active.push(existing);
            }
        }
        *guard = active;
        let full = guard.len() >= MAX_TERMINAL_BRIDGES;
        if !full {
            guard.push(bridge);
        }
        (finished, full)
    };
    drop(finished);
    if full {
        return Err("too many active WireGuard terminal sessions".into());
    }
    Ok(())
}

fn clear_terminal_bridges() {
    let drained: Vec<_> = TERMINAL_BRIDGES.lock().drain(..).collect();
    drop(drained);
}

/// Stops `supervisors` (and any evicted WireGuard tunnels/bridges) on another thread so
/// joining background threads never blocks the UI main thread. Must be called outside
/// `MANAGER.lock()`.
fn stop_later_all(
    supervisors: Vec<ManagedSupervisor>,
    wg_tunnels: Vec<Arc<thurm_wg::WgTunnel>>,
    bridges: Vec<thurm_remote::wireguard::WgTcpBridge>,
) {
    if supervisors.is_empty() && wg_tunnels.is_empty() && bridges.is_empty() {
        return;
    }
    for s in &supervisors {
        s.stopped.store(true, Ordering::Release);
    }
    let slot = Arc::new(Mutex::new(Some((supervisors, wg_tunnels, bridges))));
    let theirs = slot.clone();
    let spawned = std::thread::Builder::new()
        .name("remote-stop".into())
        .spawn(move || drop(theirs.lock().take()));
    if let Err(e) = spawned {
        log::warn!("cannot stop remote tunnels in the background: {e}");
        // Do not synchronously block the caller (e.g., macOS UI main thread) joining tunnel
        // threads if thread creation fails; `stopped == true` still prevents stale callbacks.
        std::mem::forget(slot.lock().take());
    }
}

fn sync_manager() {
    let result = {
        let mut g = MANAGER.lock();
        g.as_mut().map(sync).unwrap_or(SyncResult {
            removed: Vec::new(),
            retain_wg: None,
            direct_updates: Vec::new(),
            direct_removed: Vec::new(),
            cb_gen: 0,
        })
    };
    finish_sync(result);
}

fn start_with_config(
    on_status: thurm_remote_status_cb,
    ctx: *mut c_void,
    loaded: Result<Config, String>,
) {
    let my_gen = CALLBACK_GEN.fetch_add(1, Ordering::Relaxed);
    *FORWARD_CB.write() = Some(StatusCallback {
        generation: my_gen,
        cb: on_status,
        ctx: Ctx(ctx),
    });
    let result = {
        let mut g = MANAGER.lock();
        if let Some(m) = g.as_mut() {
            m.cb_gen = my_gen;
            let mut old: Vec<ManagedSupervisor> = m.supervisors.drain().map(|(_, s)| s).collect();
            for s in &old {
                s.stopped.store(true, Ordering::Release);
            }
            let mut res = sync_with(m, loaded);
            old.extend(res.removed);
            res.removed = old;
            res
        } else {
            let mut m = Manager {
                supervisors: HashMap::new(),
                direct_hosts: HashMap::new(),
                cb_gen: my_gen,
                destinations: HashMap::new(),
            };
            let res = sync_with(&mut m, loaded);
            *g = Some(m);
            res
        }
    };
    finish_sync(result);
}

/// Starts supervising every enabled `[[remote]]`. `on_status` gets each host's status JSON
/// on every change (on a background thread). Calling it again replaces the callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_remotes_start(on_status: thurm_remote_status_cb, ctx: *mut c_void) {
    crate::ignore_sigpipe();
    start_with_config(on_status, ctx, Config::load().map_err(|e| e.to_string()));
}

/// Re-reads the `[[remote]]` entries (after a config change).
#[unsafe(no_mangle)]
pub extern "C" fn thurm_remotes_sync() {
    sync_manager();
}

/// Stops every tunnel (app quitting). Remote daemons and their panes keep running.
#[unsafe(no_mangle)]
pub extern "C" fn thurm_remotes_stop() {
    let taken = MANAGER.lock().take();
    let mut direct_names = Vec::new();
    if let Some(m) = &taken {
        for s in m.supervisors.values() {
            s.stopped.store(true, Ordering::Release);
        }
        direct_names.extend(m.direct_hosts.keys().cloned());
    }
    *FORWARD_CB.write() = None;
    drop(taken);
    for name in direct_names {
        thurm_remote::tunnel::remove_state_file(&name);
    }
    clear_terminal_bridges();
    thurm_remote::wireguard::WgPool::shared().clear();
}

/// Retry `name` (NULL: every host) now. With `restart`, check a connected tunnel and replace
/// it when it no longer answers (without cancelling an already-in-flight connect attempt).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_remote_kick(name: *const c_char, restart: bool) {
    let name = unsafe { opt_str(name) };
    kick_remotes(name, restart, false);
}

/// Retry `name` (NULL: every host) now (wake from sleep, network recovery, or explicit user
/// retry). For SSH supervisors, cancels any in-flight connect attempt (including WireGuard pool
/// acquisition), wakes backoff sleeps, and probes connected tunnels. For tailnet supervisors,
/// wakes backoff sleeps and probes connected relays (does not cancel an in-flight tailnet dial).
/// For direct hosts, re-emits `Ready` for `Offline`/`Ready` hosts (leaving `Connecting`,
/// `Connected`, and global `NeedsAttention` untouched).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_remote_reset(name: *const c_char) {
    let name = unsafe { opt_str(name) };
    kick_remotes(name, true, true);
}

fn kick_remotes(name: Option<&str>, restart: bool, cancel_in_flight: bool) {
    let (cb_gen, updates) = {
        let mut g = MANAGER.lock();
        let Some(m) = g.as_mut() else {
            return;
        };
        for (n, s) in &m.supervisors {
            if name.is_none_or(|x| x == n) {
                if cancel_in_flight {
                    s.supervisor.reset();
                } else {
                    s.supervisor.kick(restart);
                }
            }
        }
        let mut updates = Vec::new();
        for (n, d) in &mut m.direct_hosts {
            if !name.is_none_or(|x| x == n) {
                continue;
            }
            if d.phase == DirectHostPhase::Connected {
                continue;
            }
            let should_reset = match d.phase {
                DirectHostPhase::NeedsAttention => name.is_some() && restart,
                DirectHostPhase::Offline => true,
                DirectHostPhase::Ready => name.is_some() || cancel_in_flight,
                DirectHostPhase::Connecting | DirectHostPhase::Connected => false,
            };
            if should_reset {
                d.phase = DirectHostPhase::Ready;
                d.attention_kind = None;
                d.message = None;
                updates.push(d.to_status());
            }
        }
        (m.cb_gen, updates)
    };
    for status in updates {
        emit_direct_status(cb_gen, &status);
    }
}

pub(crate) fn direct_disconnected(name: &str, connection_id: u64) {
    let update = {
        let mut g = MANAGER.lock();
        let Some(m) = g.as_mut() else {
            return;
        };
        let Some(d) = m.direct_hosts.get_mut(name) else {
            return;
        };
        d.last_disconnected_id = d.last_disconnected_id.max(connection_id);
        if d.connection_id != Some(connection_id) {
            return;
        }
        d.connection_id = None;
        if d.phase != DirectHostPhase::NeedsAttention {
            d.phase = DirectHostPhase::Offline;
            d.message = None;
        }
        Some((m.cb_gen, d.to_status()))
    };
    if let Some((cb_gen, status)) = update {
        emit_direct_status(cb_gen, &status);
    }
}

fn register_direct_connection(name: &str, connection_id: u64) {
    let mut g = MANAGER.lock();
    if let Some(m) = g.as_mut()
        && let Some(d) = m.direct_hosts.get_mut(name)
    {
        d.connection_id = Some(connection_id);
    }
}

fn mark_direct_connected(name: &str, connection_id: u64) {
    let update = {
        let mut g = MANAGER.lock();
        let Some(m) = g.as_mut() else {
            return;
        };
        let Some(d) = m.direct_hosts.get_mut(name) else {
            return;
        };
        // If the connection's reader thread already fired `direct_disconnected(connection_id)`
        // before `mark_direct_connected` acquired the lock, do not promote back to Connected.
        if d.last_disconnected_id >= connection_id || d.connection_id != Some(connection_id) {
            return;
        }
        d.phase = DirectHostPhase::Connected;
        d.attention_kind = None;
        d.message = None;
        Some((m.cb_gen, d.to_status()))
    };
    if let Some((cb_gen, status)) = update {
        emit_direct_status(cb_gen, &status);
    }
}

fn update_direct_host_state(
    name: &str,
    phase: DirectHostPhase,
    attention_kind: Option<String>,
    message: Option<String>,
    connection_id: Option<u64>,
) {
    let update = {
        let mut g = MANAGER.lock();
        let Some(m) = g.as_mut() else {
            return;
        };
        let Some(d) = m.direct_hosts.get_mut(name) else {
            return;
        };
        d.phase = phase;
        d.attention_kind = attention_kind;
        d.message = message;
        if let Some(cid) = connection_id {
            d.connection_id = Some(cid);
        } else if phase != DirectHostPhase::Connected {
            d.connection_id = None;
        }
        Some((m.cb_gen, d.to_status()))
    };
    if let Some((cb_gen, status)) = update {
        emit_direct_status(cb_gen, &status);
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Call {
    Status,
    /// What installing on `name` would do.
    Plan {
        name: String,
        bins: Option<String>,
    },
    Install {
        name: String,
        method: Method,
        bins: Option<String>,
    },
    /// Replace `name`'s daemon with the installed build.
    UpgradeDaemon {
        name: String,
        allow_restart: bool,
    },
    /// Adds `[[remote]]` `name` at `address` (Settings › Remotes › Add Host…), read as
    /// `thurm remote add` reads it: over ssh once ssh logs in there (installing and the rest are
    /// `doctor` and `doctor_fix`), over the tailnet once its daemon answers. Refused, with
    /// `{error, kind, detail}`, when it can't be reached or is a host saved already.
    Add {
        name: String,
        address: String,
        #[serde(default)]
        wireguard: Option<String>,
    },
    /// Adds a direct SSH/Mosh `[[remote]]` (`mode = "direct"`, no remote thurm daemon).
    AddDirect {
        name: String,
        address: String,
        #[serde(default)]
        transport: Option<thurm_config::DirectTransport>,
        #[serde(default)]
        port: Option<u16>,
        #[serde(default)]
        user: Option<String>,
        #[serde(default)]
        identity_file: Option<String>,
        #[serde(default)]
        mosh_server: Option<String>,
        #[serde(default)]
        mosh_ports: Option<String>,
        #[serde(default)]
        wireguard: Option<String>,
        #[serde(default)]
        host_keys: Vec<String>,
    },
    /// Adds a `[[remote]]` reached over Iroh peer-to-peer QUIC (with optional SSH fallback host).
    AddIroh {
        name: String,
        endpoint_id: String,
        #[serde(default)]
        relay_url: Option<String>,
        #[serde(default)]
        host: Option<String>,
    },
    /// Whether `name` was just added, so the app opens a first workspace on it; the mark stays
    /// until `take_added`.
    Added {
        name: String,
    },
    /// Whether `name` was just added, forgetting it: true once.
    TakeAdded {
        name: String,
    },
    /// Removes `[[remote]]` `name` (its daemon and panes keep running there).
    Remove {
        name: String,
    },
    /// Sets `key` of `[[remote]]` `name`: `host`, `enabled` or `clipboard_read`.
    Set {
        name: String,
        key: String,
        value: serde_json::Value,
    },
    /// What the host needs, with fixes (`thurm remote doctor`).
    Doctor {
        name: String,
        bins: Option<String>,
    },
    /// Runs the fix of check `id`.
    DoctorFix {
        name: String,
        id: String,
        bins: Option<String>,
        #[serde(default)]
        allow_restart: bool,
    },
    /// The ssh command line that runs `script` on `name` in a terminal (a pane of this Mac).
    TerminalArgv {
        name: String,
        script: String,
    },
    /// "Always for devbox": store `clipboard_read = "always"`.
    AllowClipboard {
        name: String,
    },
    ClipboardRead {
        host: Option<String>,
    },
    ClipboardWrite {
        host: Option<String>,
    },
    Link {
        host: Option<String>,
        url: String,
    },
    /// Build a local app URL (e.g. `zed://ssh/<host>/<path>` or `zed://file/<path>`) for a
    /// `ui.open` request carrying `app`.
    OpenApp {
        #[serde(default)]
        host: Option<String>,
        app: String,
        url: String,
    },
    HandoffPrepare {
        host: String,
        path: String,
        branch: Option<String>,
    },
    HandoffSetPane {
        id: String,
        pane: Option<u64>,
    },
    HandoffFetch {
        id: String,
    },
    HandoffCheck {
        id: String,
    },
    HandoffCleanup {
        id: String,
        force: bool,
    },
    /// The tab closed while the host was offline: clean up once it is back.
    HandoffDefer {
        id: String,
    },
    HandoffList,
    /// Inspect `<path>/.thurm.toml` and return trust + bootstrap configuration.
    TaskTrustProject {
        path: String,
    },
    /// Pin `<path>/.thurm.toml` trust to `sha256` in `trusted-projects.json`.
    TaskSetTrusted {
        path: String,
        sha256: String,
    },
    /// Create a local or remote task worktree (`host = "local"` or a configured `[[remote]]`).
    TaskPrepare {
        host: String,
        path: String,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        base: Option<String>,
        #[serde(default)]
        backend: Option<TaskBackend>,
        #[serde(default)]
        preset: Option<String>,
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        compare_group: Option<String>,
        #[serde(default)]
        trust: bool,
        #[serde(default)]
        no_setup: bool,
    },
    /// Associate (or clear) the pane ID on an existing task record.
    TaskSetPane {
        id: String,
        #[serde(default)]
        pane: Option<u64>,
    },
    /// List all task records (reconciling stale remote handoff tasks).
    TaskList,
    /// Compute diff, commits, dirty status, and ahead count for task `id`.
    TaskDiff {
        id: String,
    },
    /// Merge task `id` back into its main repository.
    TaskMerge {
        id: String,
        #[serde(default)]
        strategy: MergeStrategy,
        #[serde(default)]
        target_branch: Option<String>,
        #[serde(default)]
        force: bool,
    },
    /// Clean up task `id` (verifying clean/merged state unless `force`, running trusted teardown).
    TaskCleanup {
        id: String,
        #[serde(default)]
        force: bool,
        #[serde(default = "default_true")]
        run_teardown: bool,
        #[serde(default)]
        defer_on_offline: bool,
    },
    /// Build a bounded, secret-free cross-agent handoff prompt bundle.
    HandoffBundleBuild {
        input: HandoffBundleInput,
    },
    /// Every enabled `[[remote]]` as the iOS pairing code describes it, or why it can't be in it.
    PairingHosts,
    /// Discovers peers on the tailnet, probing their Thurm daemon availability.
    DiscoverTailnet {
        #[serde(default)]
        include_non_thurm: bool,
        #[serde(default)]
        include_offline: bool,
        #[serde(default)]
        include_plain: bool,
        #[serde(default)]
        timeout_ms: Option<u32>,
    },
    /// Returns the local Mac daemon's signed host book (`SignedHostBook`).
    HostBookGet,
    /// Reloads local Mac config, forces host-book sync from `[[remote]]`, and returns the updated
    /// `SignedHostBook`.
    HostBookSyncFromConfig,
    /// Validates and adopts a synced host record from the host book into local `config.toml`
    /// without overwriting colliding names, destinations, or `daemon_id`s.
    HostBookAdopt {
        record: thurm_proto::SyncedHostRecord,
    },
    /// Puts the iOS device key line `key` (`ecdsa-sha2-nistp256 … thurm-ios:<device>`) in
    /// `name`'s authorized_keys.
    AuthorizeDevice {
        name: String,
        key: String,
        /// Whether the user agreed to replace another key under this device name. Absent
        /// replaces it, as callers that never ask expect.
        #[serde(default = "default_true")]
        replace: bool,
    },
    /// Authorizes an Iroh peer (`device`, `endpoint_id`) on remote `name`'s daemon via
    /// `Request::IrohAuthorizePeer` over an administrative (local-peer / SSH) route, verifying
    /// `expected_daemon_endpoint_id` (and any configured `iroh.endpoint_id`) before mutating.
    AuthorizeIrohPeer {
        name: String,
        device: String,
        endpoint_id: String,
        #[serde(default)]
        expected_daemon_endpoint_id: Option<String>,
    },
    /// Queries `Request::IrohStatus` (and `Request::DaemonId`) on remote `name`'s daemon over an
    /// administrative (local-peer / SSH) route without starting a stopped daemon, verifying
    /// `expected_daemon_id` and/or `expected_daemon_endpoint_id` when provided.
    RemoteIrohStatus {
        name: String,
        #[serde(default)]
        expected_daemon_id: Option<String>,
        #[serde(default)]
        expected_daemon_endpoint_id: Option<String>,
    },
    /// Queries ONLY `Request::DaemonId` (and resolves the remote Unix socket) on remote `name`'s
    /// already-running daemon over SSH without invoking `IrohStatus` or `start_daemon`, so older
    /// daemons that support `DaemonId` + `RevokePhone` but not `IrohStatus` can supply a verified
    /// revocation identity.
    RemoteDaemonIdentity {
        name: String,
    },
    /// Revokes `device` (`Request::RevokePhone`) on remote `name`'s daemon over a verified
    /// local-peer SSH administrative tunnel (never through an Iroh or Tailnet tunnel).
    RevokeRemotePhone {
        name: String,
        device: String,
        #[serde(default)]
        expected_daemon_id: Option<String>,
        #[serde(default)]
        expected_daemon_endpoint_id: Option<String>,
        #[serde(default)]
        expected_journal_host_key: Option<String>,
        #[serde(default)]
        expected_remote_socket: Option<String>,
    },
    RevokeDevice {
        name: String,
        device: String,
    },
    /// The devices with a key on `name`.
    PairedDevices {
        name: String,
        /// Answer `[{device, key}]` instead of the names.
        #[serde(default)]
        keys: bool,
    },
    /// Whether this Mac's `thurm` is found, and speaks our protocol, from the environment sshd
    /// gives a login (Pair iPhone's check of the command-line tool).
    LocalProbe,
    /// Opens `host`'s `port` here (or the port of `url`, a link to its loopback), or returns
    /// the forward that has it: `{id, host, remote_port, local_port, url, new}`, `url` being
    /// `url` rewritten to the forward. Connects to the host's daemon first; call it off the
    /// main thread.
    ForwardOpen {
        host: String,
        #[serde(default)]
        port: Option<u16>,
        #[serde(default)]
        url: Option<String>,
        /// The local port to listen on; else the remote port's number when free. When
        /// `temporary` is true, defaults to `port` (exact-port binding) and rejects any explicit
        /// nonmatching value (including `0`).
        #[serde(default)]
        local: Option<u16>,
        /// Explicit remote/local loopback target (`Any`, `V4`, or `V6`); derived from `url` when
        /// omitted. Rejected if both `at` and `url` are given and disagree.
        #[serde(default)]
        at: Option<thurm_proto::stream::Loopback>,
        /// Open as an exact-port temporary sign-in forward (closes promptly once the callback
        /// server exits or after a bounded TTL; reusing a pre-existing user forward leaves its
        /// lifecycle unchanged).
        #[serde(default)]
        temporary: bool,
    },
    ForwardClose {
        id: u64,
    },
    ForwardList,
    /// Forward `id` as it is now (as `forward_list` lists it), or an error once it has closed:
    /// asked before opening or copying a link the app has held on to.
    ForwardGet {
        id: u64,
    },
    /// A `PortsChanged` from `host`'s daemon.
    PortsChanged {
        host: String,
        pane: u64,
        ports: Vec<thurm_proto::PortEntryV2>,
        complete: bool,
    },
    /// The ports `host`'s panes listen on, as its last `PortsChanged` said.
    KnownPorts {
        host: String,
    },
    /// The connection to `host` dropped: its port lists are unknown until the daemon sends them
    /// again (every pane's, as the app joins the watch on connecting).
    HostDisconnected {
        host: String,
    },
    /// `host`'s panes on connecting (`ListPanes`): lists of others are dropped, and its
    /// forwards are looked at again, a host with no pane included.
    HostPanes {
        host: String,
        panes: Vec<u64>,
    },
}

/// The port `forward_open` forwards for `host`: `port`, or `url`'s. Only a configured host that
/// is turned on has forwards.
fn forward_port(
    cfg: &Config,
    host: &str,
    port: Option<u16>,
    url: Option<&str>,
) -> Result<u16, String> {
    let r = cfg
        .remote(host)
        .ok_or_else(|| format!("no remote named {host:?}"))?;
    if r.mode == thurm_config::RemoteMode::Direct {
        return Err(format!("{host:?} is a direct host without a thurm daemon"));
    }
    forward::forwardable(r)?;
    let from_url = url
        .map(|u| {
            policy::LocalUrl::parse(u)
                .map(|l| l.port)
                .ok_or_else(|| format!("{u} is not a link to {host}'s localhost"))
        })
        .transpose()?;
    match (port, from_url) {
        // Both: they must agree, or the link would open at another service's forward.
        (Some(p), Some(u)) if p != u => Err(format!(
            "port {p} and the link's port {u} differ; give one of them"
        )),
        (Some(p), _) | (None, Some(p)) => Ok(p),
        (None, None) => Err("a port or a URL to forward".into()),
    }
}

/// Runs scripts with the local `/bin/sh` in the PATH sshd gives a login, so the probe sees what
/// a host's would.
struct LocalShell;

impl RemoteExec for LocalShell {
    fn run(
        &self,
        script: &str,
        args: &[&str],
        _input: Option<&[u8]>,
        _timeout: std::time::Duration,
    ) -> Result<String, SshError> {
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .arg("thurm")
            .args(args)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .output()
            .map_err(|e| SshError::Attention(format!("sh: {e}")))?;
        match out.status.code() {
            Some(0) => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
            code => Err(SshError::Remote {
                code: code.unwrap_or(-1),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            }),
        }
    }
}

struct HandoffEndpoint {
    ssh_host: SshHost,
    _wg_bridge: Option<thurm_remote::wireguard::WgTcpBridge>,
}

fn ssh_for(name: &str) -> Result<thurm_remote::wireguard::SshEndpoint, String> {
    let cfg = Config::load().map_err(|e| e.to_string())?;
    if cfg
        .remote(name)
        .is_some_and(|r| r.mode == thurm_config::RemoteMode::Direct)
    {
        return Err(format!("{name:?} is a direct host without a thurm daemon"));
    }
    thurm_remote::wireguard::ssh_endpoint_for_config(&cfg, name)
}

fn ssh_for_terminal(name: &str) -> Result<thurm_remote::wireguard::SshEndpoint, String> {
    let cfg = Config::load().map_err(|e| e.to_string())?;
    if cfg
        .remote(name)
        .is_some_and(|r| r.mode == thurm_config::RemoteMode::Direct)
    {
        return Err(format!("{name:?} is a direct host without a thurm daemon"));
    }
    thurm_remote::wireguard::ssh_endpoint_for_config_with_options(
        &cfg,
        name,
        thurm_remote::wireguard::WgBridgeOptions {
            max_conns: Some(1),
            accept_timeout: Some(std::time::Duration::from_secs(15)),
        },
    )
}

fn host_for(name: &str) -> Result<HandoffEndpoint, String> {
    let ep = ssh_for(name)?;
    Ok(HandoffEndpoint {
        ssh_host: SshHost {
            name: ep.remote.name,
            ssh: ep.ssh,
        },
        _wg_bridge: ep._wg_bridge,
    })
}

fn default_true() -> bool {
    true
}

fn task_remote_host(id: &str, stores: &TaskStores) -> Result<Option<HandoffEndpoint>, String> {
    let Some(t) = stores.tasks.get(id) else {
        return Ok(None);
    };
    if t.backend == TaskBackendKind::RemoteHandoff {
        Ok(Some(host_for(&t.host)?))
    } else {
        Ok(None)
    }
}

fn handoff(id: &str) -> Result<handoff::Handoff, String> {
    Registry::default()
        .get(id)
        .ok_or_else(|| format!("no handoff {id:?}"))
}

fn call(c: Call) -> Result<Value, String> {
    let reg = Registry::default();
    Ok(match c {
        Call::Status => {
            let g = MANAGER.lock();
            let list: Vec<_> = g
                .as_ref()
                .map(|m| {
                    m.supervisors
                        .values()
                        .map(|s| s.supervisor.status())
                        .chain(m.direct_hosts.values().map(DirectHostState::to_status))
                        .collect()
                })
                .unwrap_or_default();
            json!(list)
        }
        Call::Plan { name, bins } => {
            let ep = ssh_for(&name)?;
            let plan = install::plan(
                &ep.ssh,
                ep.remote.socket.as_deref(),
                bins.as_deref().map(std::path::Path::new),
            )
            .map_err(|e| e.to_string())?;
            let mut v = serde_json::to_value(&plan).map_err(|e| e.to_string())?;
            v["labels"] = json!(plan.methods.iter().map(|m| m.label()).collect::<Vec<_>>());
            v
        }
        Call::Install { name, method, bins } => {
            let ep = ssh_for(&name)?;
            let host = thurm_remote::probe(&ep.ssh).map_err(|e| e.to_string())?;
            let bins = bins.map(PathBuf::from);
            let info = install::install(&ep.ssh, &host, method, bins.as_deref())
                .map_err(|e| e.to_string())?;
            json!(info)
        }
        Call::UpgradeDaemon {
            name,
            allow_restart,
        } => {
            let ep = ssh_for(&name)?;
            let plan = install::plan(&ep.ssh, ep.remote.socket.as_deref(), None)
                .map_err(|e| e.to_string())?;
            match install::upgrade_daemon(
                &ep.ssh,
                ep.remote.socket.as_deref(),
                plan.daemon.as_ref(),
                allow_restart,
            ) {
                Ok(out) => json!({ "ok": true, "output": out }),
                Err(install::UpgradeError::WouldStopPanes { protocol }) => {
                    json!({ "ok": false, "would_stop_panes": true, "protocol": protocol })
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Call::Add {
            name,
            address,
            wireguard,
        } => {
            thurm_config::validate_remote_name(&name)?;
            let wg_name = wireguard
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let cfg = Config::load().map_err(|e| e.to_string())?;
            if cfg.remote(&name).is_some() {
                return Err(format!("a remote named {name:?} exists already"));
            }
            if let Some(ref wg) = wg_name {
                thurm_config::validate_wireguard_name(wg)?;
                if cfg.wireguard(wg).is_none() {
                    return Err(format!("unknown wireguard profile {wg:?}"));
                }
            }
            let added = match add::parse_address(&address)? {
                add::Address::Ssh(target) => add_ssh(&name, &target, wg_name.as_deref(), &cfg),
                add::Address::Tailnet(address) => {
                    if wg_name.is_some() {
                        return Err("cannot combine tailnet and wireguard transports".into());
                    }
                    add_tailnet(&name, &address, &cfg.remote)
                }
            };
            match added {
                Ok(v) => v,
                Err(Refused::Add(e)) => json!({
                    "error": e.to_string(),
                    "kind": e.kind(),
                    "detail": e.detail(),
                }),
                Err(Refused::Other(e)) => return Err(e),
            }
        }
        Call::AddDirect {
            name,
            address,
            transport,
            port,
            user,
            identity_file,
            mosh_server,
            mosh_ports,
            wireguard,
            host_keys,
        } => {
            thurm_config::validate_remote_name(&name)?;
            let cfg = Config::load().map_err(|e| e.to_string())?;
            if cfg.remote(&name).is_some() {
                return Err(format!("a remote named {name:?} exists already"));
            }
            let parsed = add::parse_direct_address(&address).map_err(|e| e.to_string())?;
            let final_user = match user.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(u) => {
                    thurm_config::validate_remote_user(u)?;
                    Some(u.to_owned())
                }
                None => parsed.user.clone(),
            };
            let final_port = port.or(parsed.port);
            if final_port == Some(0) {
                return Err("port must be 1..=65535".into());
            }
            let final_id = match identity_file
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(id) => {
                    thurm_config::validate_identity_file_str(id)?;
                    Some(id.to_owned())
                }
                None => None,
            };
            let final_mosh_server = match mosh_server
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(ms) => {
                    thurm_config::validate_mosh_server(ms)?;
                    Some(ms.to_owned())
                }
                None => None,
            };
            let final_mosh_ports = match mosh_ports
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(mp) => {
                    thurm_config::validate_mosh_ports(mp)?;
                    Some(mp.to_owned())
                }
                None => None,
            };
            let wg_name = wireguard
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(ref wg) = wg_name {
                thurm_config::validate_wireguard_name(wg)?;
                if cfg.wireguard(wg).is_none() {
                    return Err(format!("unknown wireguard profile {wg:?}"));
                }
            }
            let mut validated_keys = Vec::with_capacity(host_keys.len());
            for fk in host_keys {
                let fk_t = fk.trim();
                if fk_t.is_empty() {
                    continue;
                }
                thurm_config::validate_host_key_fingerprint(fk_t)?;
                if !validated_keys.iter().any(|k| k == fk_t) {
                    validated_keys.push(fk_t.to_owned());
                }
            }
            let host_str = match final_port {
                Some(p) if parsed.host.contains(':') => format!("[{}]:{p}", parsed.host),
                Some(p) => format!("{}:{p}", parsed.host),
                None => parsed.host,
            };
            let entry = thurm_config::RemoteConfig {
                name: name.clone(),
                host: host_str,
                mode: thurm_config::RemoteMode::Direct,
                transport: Some(transport.unwrap_or_default()),
                user: final_user,
                identity_file: final_id,
                mosh_server: final_mosh_server,
                mosh_ports: final_mosh_ports,
                wireguard: wg_name,
                host_keys: validated_keys,
                ..Default::default()
            };
            save_added(&entry)?;
            json!({ "name": name, "mode": "direct" })
        }
        Call::AddIroh {
            name,
            endpoint_id,
            relay_url,
            host,
        } => {
            thurm_config::validate_remote_name(&name)?;
            let cfg = Config::load().map_err(|e| e.to_string())?;
            if cfg.remote(&name).is_some() {
                return Err(format!("a remote named {name:?} exists already"));
            }
            let canonical_id = thurm_config::validate_iroh_endpoint_id(&endpoint_id)?;
            let canonical_relay = relay_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(thurm_config::validate_iroh_relay_url)
                .transpose()?;
            let host_trimmed = host
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            if !host_trimmed.is_empty() {
                thurm_remote::ssh::validate_target(&host_trimmed)?;
            }
            let iroh_target = thurm_config::IrohRemoteTarget {
                endpoint_id: canonical_id.clone(),
                relay_url: canonical_relay.clone(),
            };
            thurm_config::validate_iroh_remote(&iroh_target)?;
            let entry = thurm_config::RemoteConfig {
                name: name.clone(),
                host: host_trimmed,
                iroh: Some(iroh_target),
                ..Default::default()
            };
            let candidate = add::Candidate {
                ssh_target: entry.ssh_target().map(str::to_owned),
                tailnet: None,
                iroh_endpoint_id: Some(canonical_id.clone()),
                daemon_id: None,
            };
            add::check_new(&name, &candidate, &cfg.remote).map_err(|e| e.to_string())?;
            save_added(&entry)?;
            json!({
                "name": name,
                "iroh": {
                    "endpoint_id": canonical_id,
                    "relay_url": canonical_relay,
                }
            })
        }
        Call::Added { name } => json!(thurm_config::remote_added(&name)),
        Call::TakeAdded { name } => json!(thurm_config::take_remote_added(&name)),
        Call::Remove { name } => {
            thurm_config::edit_remotes(|t| thurm_config::with_remote_removed(t, &name))?;
            // A host saved later under this name wasn't just added.
            thurm_config::take_remote_added(&name);
            sync_manager();
            json!("Ok")
        }
        Call::Set { name, key, value } => {
            let literal = remote_setting_literal(&key, &value)?;
            if let Some(candidate) = destination_candidate(&key, &value) {
                let cfg = Config::load().map_err(|e| e.to_string())?;
                if cfg
                    .remote(&name)
                    .is_some_and(|r| r.mode != thurm_config::RemoteMode::Direct)
                {
                    add::check_edit(&name, &candidate, &cfg.remote).map_err(|e| e.to_string())?;
                }
            }
            thurm_config::edit_remotes(|t| {
                thurm_config::with_remote_setting(t, &name, &key, &literal)
            })?;
            sync_manager();
            json!("Ok")
        }
        Call::Doctor { name, bins } => {
            let ep = ssh_for(&name)?;
            let report = doctor::run(
                &ep.ssh,
                &name,
                ep.remote.socket.as_deref(),
                bins.as_deref().map(std::path::Path::new),
                ep.remote.wireguard.is_some(),
            )
            .map_err(|e| e.to_string())?;
            json!(report)
        }
        Call::DoctorFix {
            name,
            id,
            bins,
            allow_restart,
        } => {
            let ep = ssh_for(&name)?;
            let out = doctor::fix(
                &ep.ssh,
                ep.remote.socket.as_deref(),
                bins.as_deref().map(std::path::Path::new),
                &id,
                allow_restart,
            )
            .map_err(|e| e.to_string())?;
            json!({ "output": out })
        }
        Call::TerminalArgv { name, script } => {
            let ep = ssh_for_terminal(&name)?;
            let argv = ep.ssh.interactive_argv(&script)?;
            if let Some(bridge) = ep._wg_bridge {
                retain_terminal_bridge(bridge)?;
            }
            json!(argv)
        }
        Call::AllowClipboard { name } => {
            thurm_config::edit_remotes(|t| {
                thurm_config::with_remote_setting(t, &name, "clipboard_read", "\"always\"")
            })?;
            json!("Ok")
        }
        Call::ClipboardRead { host } => {
            let cfg = Config::load().unwrap_or_default();
            json!(policy::clipboard_read(&cfg, host.as_deref()))
        }
        Call::ClipboardWrite { host } => {
            let cfg = Config::load().unwrap_or_default();
            json!(policy::clipboard_write(&cfg, host.as_deref()))
        }
        Call::Link { host, url } => {
            static LINKS: policy::Links = policy::Links::new();
            json!(LINKS.link(Config::load().ok(), host.as_deref(), &url))
        }
        Call::OpenApp { host, app, url } => {
            let app = policy::OpenApp::parse(&app)?;
            let cfg = if host.is_some() {
                Config::load().map_err(|e| e.to_string())?
            } else {
                Config::default()
            };
            let resolved = policy::app_url(&cfg, host.as_deref(), app, &url)?;
            json!({ "url": resolved })
        }
        Call::HandoffPrepare { host, path, branch } => {
            let ep = host_for(&host)?;
            let h = handoff::prepare_registered(
                &ep.ssh_host,
                std::path::Path::new(&path),
                branch.as_deref(),
                &reg,
            )?;
            json!(h)
        }
        Call::HandoffSetPane { id, pane } => {
            let h = reg
                .update(&id, |h| h.pane = pane)?
                .ok_or_else(|| format!("no handoff {id:?}"))?;
            json!(h)
        }
        Call::HandoffFetch { id } => {
            let mut h = handoff(&id)?;
            let ep = host_for(&h.host)?;
            let res = handoff::fetch(&ep.ssh_host, &mut h);
            let h = reg.record_fetch(&h)?.unwrap_or(h);
            match res {
                Ok(_) => json!(h),
                Err(e) => return Err(e),
            }
        }
        Call::HandoffCheck { id } => {
            let h = handoff(&id)?;
            let ep = host_for(&h.host)?;
            json!(handoff::check_cleanup(&ep.ssh_host, &h)?)
        }
        Call::HandoffCleanup { id, force } => {
            let mut h = handoff(&id)?;
            let ep = host_for(&h.host)?;
            match handoff::cleanup(&ep.ssh_host, &mut h, force) {
                Ok(out) => {
                    reg.remove(&id)?;
                    TaskRegistry::default().remove_by_handoff_id(&id)?;
                    json!(out)
                }
                Err(e) => {
                    reg.record_fetch(&h)?;
                    return Err(e);
                }
            }
        }
        Call::HandoffDefer { id } => {
            let h = reg
                .update(&id, |h| h.pending_cleanup = true)?
                .ok_or_else(|| format!("no handoff {id:?}"))?;
            json!(h)
        }
        Call::HandoffList => json!(reg.list()),
        Call::TaskTrustProject { path } => {
            let stores = TaskStores::default();
            json!(task::trust_project(std::path::Path::new(&path), &stores)?)
        }
        Call::TaskSetTrusted { path, sha256 } => {
            let stores = TaskStores::default();
            task::set_project_trusted(std::path::Path::new(&path), &sha256, &stores)?;
            json!("Ok")
        }
        Call::TaskPrepare {
            host,
            path,
            branch,
            base,
            backend,
            preset,
            prompt,
            compare_group,
            trust,
            no_setup,
        } => {
            let stores = TaskStores::default();
            let ep = if host == "local" || host.trim().is_empty() {
                None
            } else {
                Some(host_for(&host)?)
            };
            let opts = CreateTaskOptions {
                path: PathBuf::from(&path),
                host: Some(host),
                branch,
                base,
                backend: backend.unwrap_or_default(),
                preset,
                prompt,
                compare_group,
                trust,
                no_setup,
            };
            let record = task::create_task(
                &opts,
                ep.as_ref()
                    .map(|e| &e.ssh_host as &dyn thurm_remote::handoff::Host),
                &stores,
            )?;
            json!(record)
        }
        Call::TaskSetPane { id, pane } => {
            let stores = TaskStores::default();
            json!(task::set_task_pane(&id, pane, &stores)?)
        }
        Call::TaskList => {
            let stores = TaskStores::default();
            json!(task::list_tasks(&stores))
        }
        Call::TaskDiff { id } => {
            let stores = TaskStores::default();
            let ep = task_remote_host(&id, &stores)?;
            json!(task::diff_task(
                &id,
                ep.as_ref()
                    .map(|e| &e.ssh_host as &dyn thurm_remote::handoff::Host),
                &stores,
            )?)
        }
        Call::TaskMerge {
            id,
            strategy,
            target_branch,
            force,
        } => {
            let stores = TaskStores::default();
            let ep = task_remote_host(&id, &stores)?;
            let opts = MergeTaskOptions {
                strategy,
                target_branch,
                force,
            };
            json!(task::merge_task(
                &id,
                &opts,
                ep.as_ref()
                    .map(|e| &e.ssh_host as &dyn thurm_remote::handoff::Host),
                &stores,
            )?)
        }
        Call::TaskCleanup {
            id,
            force,
            run_teardown,
            defer_on_offline,
        } => {
            let stores = TaskStores::default();
            let ep = task_remote_host(&id, &stores)?;
            let opts = CleanupTaskOptions {
                force,
                run_teardown,
                defer_on_offline,
            };
            json!(task::cleanup_task(
                &id,
                &opts,
                ep.as_ref()
                    .map(|e| &e.ssh_host as &dyn thurm_remote::handoff::Host),
                &stores,
            )?)
        }
        Call::HandoffBundleBuild { input } => json!(handoff_bundle::build_handoff_bundle(&input)),
        Call::PairingHosts => {
            thurm_remote::ssh::prepare_dir().map_err(|e| e.to_string())?;
            let cfg = Config::load().map_err(|e| e.to_string())?;
            let local_book = try_local_host_book();
            let entries: Vec<Value> = cfg
                .remote
                .iter()
                .filter(|r| r.enabled && r.mode != thurm_config::RemoteMode::Direct)
                .map(|r| {
                    let can_manage_iroh = r.ssh_target().is_some();
                    let mut management_key: Option<String> = None;
                    let mut entry = match thurm_remote::ssh_for(r) {
                        Ok(ssh) => {
                            management_key = match r.wireguard.as_deref() {
                                Some(wg_name) => cfg
                                    .wireguard(wg_name)
                                    .and_then(|wg| {
                                        thurm_remote::wireguard::resolve_wg_config(wg_name, wg).ok()
                                    })
                                    .and_then(|resolved| {
                                        let pub_b64 = resolved.peer.public_key.to_base64();
                                        pairing::journal_host_key_for_wireguard(
                                            &r.name, &ssh, wg_name, &pub_b64,
                                        )
                                        .ok()
                                    }),
                                None => pairing::journal_host_key(&r.name, &ssh).ok(),
                            };
                            pairing::host_entry(r, &ssh)
                        }
                        // The phone reaches it over Iroh or the tailnet, as this Mac does.
                        Err(_) if r.ssh_target().is_none() => pairing::HostEntry {
                            name: r.name.clone(),
                            error: Some(if r.iroh.is_some() {
                                format!(
                                    "{} has no SSH management route: add an SSH target in Settings \u{203a} Remotes or run `thurm iroh authorize` on {}",
                                    r.name, r.name
                                )
                            } else {
                                format!(
                                    "{} is reached over the tailnet only: the iPhone connects to it there",
                                    r.name
                                )
                            }),
                            ..Default::default()
                        },
                        Err(e) => pairing::HostEntry {
                            name: r.name.clone(),
                            error: Some(e),
                            ..Default::default()
                        },
                    };
                    // Return configured Iroh descriptors immediately without blocking PairingHosts
                    // on serial per-host RPCs; live status is fetched asynchronously per host.
                    entry.iroh = r.iroh.as_ref().and_then(|cfg_iroh| {
                        pairing::PairingIroh::new(
                            &cfg_iroh.endpoint_id,
                            cfg_iroh.relay_url.as_deref(),
                        )
                        .ok()
                    });
                    let mut val = serde_json::to_value(&entry).map_err(|e| e.to_string())?;
                    val["can_manage_iroh"] = json!(can_manage_iroh);
                    if let Some(ref mkey) = management_key {
                        val["management_key"] = json!(mkey);
                    }
                    let daemon_id = r.daemon_id.clone().or_else(|| {
                        local_book.as_ref().and_then(|b| {
                            b.records
                                .iter()
                                .find(|rec| !rec.deleted && rec.name == r.name)
                                .and_then(|rec| rec.daemon_id.clone())
                        })
                    });
                    if let Some(ref did) = daemon_id {
                        val["daemon_id"] = json!(did);
                        if let Some(ref book) = local_book
                            && did == &book.book_id
                        {
                            val["sync_key"] = json!(book.signing_pubkey);
                        }
                    }
                    Ok(val)
                })
                .collect::<Result<Vec<_>, String>>()?;
            json!(entries)
        }
        Call::DiscoverTailnet {
            include_non_thurm,
            include_offline,
            include_plain,
            timeout_ms,
        } => {
            let opts = thurm_proto::TailnetDiscoverOptions {
                include_non_thurm,
                include_offline,
                include_plain,
                timeout_ms,
            };
            let peers = if let Ok(c) = connect_local_daemon()
                && c.has_capability(thurm_proto::CAP_TAILNET_DISCOVER)
            {
                match c.request_timeout(
                    thurm_proto::Request::TailnetDiscover(opts.clone()),
                    Some(std::time::Duration::from_secs(60)),
                ) {
                    Ok(thurm_proto::Response::TailnetDiscovered(peers)) => peers,
                    Ok(other) => {
                        return Err(format!("unexpected daemon response: {other:?}"));
                    }
                    Err(thurm_client::ClientError::Daemon(msg)) => return Err(msg),
                    Err(_) => {
                        let cfg = Config::load().map_err(|e| e.to_string())?;
                        thurm_remote::discover::discover(
                            &thurm_config::tailnet_dial_socket_path(),
                            &cfg.remote,
                            &opts,
                        )?
                    }
                }
            } else {
                let cfg = Config::load().map_err(|e| e.to_string())?;
                thurm_remote::discover::discover(
                    &thurm_config::tailnet_dial_socket_path(),
                    &cfg.remote,
                    &opts,
                )?
            };
            json!(peers)
        }
        Call::HostBookGet => {
            let c = connect_local_daemon()?;
            if !c.has_capability(thurm_proto::CAP_HOST_BOOK_SYNC) {
                return Err("this daemon does not support host-book sync".into());
            }
            match c
                .request_timeout(
                    thurm_proto::Request::HostBookGet,
                    Some(std::time::Duration::from_secs(10)),
                )
                .map_err(|e| e.to_string())?
            {
                thurm_proto::Response::HostBook(book) => json!(book),
                other => return Err(format!("unexpected daemon response: {other:?}")),
            }
        }
        Call::HostBookSyncFromConfig => {
            let c = connect_local_daemon()?;
            if !c.has_capability(thurm_proto::CAP_HOST_BOOK_SYNC) {
                return Err("this daemon does not support host-book sync".into());
            }
            match c
                .request_timeout(
                    thurm_proto::Request::ReloadConfig,
                    Some(std::time::Duration::from_secs(10)),
                )
                .map_err(|e| e.to_string())?
            {
                thurm_proto::Response::Ok => {}
                other => return Err(format!("unexpected daemon response: {other:?}")),
            }
            match c
                .request_timeout(
                    thurm_proto::Request::HostBookGet,
                    Some(std::time::Duration::from_secs(10)),
                )
                .map_err(|e| e.to_string())?
            {
                thurm_proto::Response::HostBook(book) => json!(book),
                other => return Err(format!("unexpected daemon response: {other:?}")),
            }
        }
        Call::HostBookAdopt { record } => {
            thurm_config::validate_new_remote_name(&record.name)?;
            let entry = thurm_config::RemoteConfig::from_synced_record(&record)?;
            if !entry.host.is_empty() {
                thurm_remote::ssh::validate_target(&entry.host)?;
            }
            entry.validate()?;
            let cfg = Config::load().map_err(|e| e.to_string())?;
            if let Some(existing) = cfg
                .remote
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case(&entry.name))
            {
                return Err(if existing.mode == thurm_config::RemoteMode::Direct {
                    format!(
                        "a direct host named {:?} exists already; rename before adopting",
                        existing.name
                    )
                } else {
                    format!("a remote named {:?} exists already", existing.name)
                });
            }
            let candidate = add::Candidate {
                ssh_target: entry.ssh_target().map(str::to_owned),
                tailnet: entry.tailnet.clone(),
                iroh_endpoint_id: entry.iroh.as_ref().map(|i| i.endpoint_id.clone()),
                daemon_id: entry.daemon_id.clone(),
            };
            add::check_new(&entry.name, &candidate, &cfg.remote).map_err(|e| e.to_string())?;
            save_added(&entry)?;
            if let Ok(c) = connect_local_daemon()
                && c.has_capability(thurm_proto::CAP_HOST_BOOK_SYNC)
            {
                let _ = c.request_timeout(
                    thurm_proto::Request::ReloadConfig,
                    Some(std::time::Duration::from_secs(3)),
                );
            }
            json!({
                "name": entry.name,
                "adopted": true,
                "daemon_id": entry.daemon_id,
            })
        }
        Call::AuthorizeDevice { name, key, replace } => {
            let key = pairing::DeviceKey::parse(&key)?;
            let ep = ssh_for(&name)?;
            let pending = pairing::PendingPushRevokes::default();
            let journal_key = match (
                ep.remote.wireguard.as_deref(),
                ep.wg_server_public_key.as_deref(),
            ) {
                (Some(wg_name), Some(pub_b64)) => pairing::journal_host_key_for_wireguard(
                    &name,
                    &ep.unbridged_ssh,
                    wg_name,
                    pub_b64,
                )?,
                _ => pairing::journal_host_key(&name, &ep.unbridged_ssh)?,
            };
            // Cleanup goes to the daemon behind the same ssh target the key edit uses, not
            // through the remote's tunnel, which may lead elsewhere (its tailnet route).
            match pairing::authorize_with_push_cleanup(
                &ep.ssh,
                &key,
                &name,
                &pending,
                &journal_key,
                if replace {
                    pairing::OnConflict::Replace
                } else {
                    pairing::OnConflict::Refuse
                },
                || pairing::connect_remote_daemon(&ep.ssh, &name, ep.remote.socket.as_deref()),
            ) {
                Ok(replaced) => json!({ "device": key.device, "replaced": replaced }),
                Err(e @ pairing::PairingError::CleanupPending(_)) => json!({
                    "device": key.device, "replaced": false, "warning": e.to_string(),
                }),
                Err(e @ pairing::PairingError::WouldReplace) => json!({
                    "error": e.to_string(),
                    "would_replace": true,
                }),
                Err(e @ pairing::PairingError::NotWritable { nixos }) => json!({
                    "error": e.to_string(),
                    "not_writable": true,
                    "line": key.line(),
                    "nixos": nixos.then(|| pairing::nixos_snippet(&key)),
                }),
                Err(e) => return Err(e.to_string()),
            }
        }
        Call::AuthorizeIrohPeer {
            name,
            device,
            endpoint_id,
            expected_daemon_endpoint_id,
        } => {
            let trimmed_device = device.trim();
            pairing::validate_device_name(trimmed_device)?;
            let canonical_id = thurm_config::validate_iroh_endpoint_id(&endpoint_id)?;
            let cfg = Config::load().map_err(|e| e.to_string())?;
            let remote = cfg
                .remote(&name)
                .ok_or_else(|| format!("no remote named {name:?}"))?;
            if remote.mode == thurm_config::RemoteMode::Direct {
                return Err(format!("{name:?} is a direct host without a thurm daemon"));
            }
            let expected_daemon_id = resolve_expected_iroh_endpoint(
                remote,
                expected_daemon_endpoint_id.as_deref(),
            )?;
            if remote.ssh_target().is_none() {
                return Err(format!(
                    "{name:?} has no SSH management route; authorize manually on {name} with \
                     `thurm iroh authorize --name {trimmed_device} {canonical_id}` or add an \
                     optional SSH target"
                ));
            }
            // Only use a live supervisor socket if its transport is a local-peer SSH tunnel;
            // Iroh and Tailnet sockets authenticate as remote principals and cannot run local-only
            // `IrohAuthorizePeer`.
            let live_sock = live_local_peer_socket(&name);
            let status = if let Some(sock) = live_sock {
                match pairing::authorize_iroh_peer_on_socket(
                    &sock,
                    trimmed_device,
                    &canonical_id,
                    expected_daemon_id.as_deref(),
                ) {
                    Ok(s) => s,
                    Err(sock_err) if sock_err.contains("daemon identity mismatch") => {
                        return Err(sock_err);
                    }
                    Err(sock_err) => {
                        let ep = ssh_for(&name)?;
                        pairing::authorize_iroh_peer_on_remote(
                            &ep.ssh,
                            &name,
                            ep.remote.socket.as_deref(),
                            trimmed_device,
                            &canonical_id,
                            expected_daemon_id.as_deref(),
                        )
                        .map_err(|ssh_err| format!("{sock_err}; ssh fallback failed: {ssh_err}"))?
                    }
                }
            } else {
                let ep = ssh_for(&name)?;
                pairing::authorize_iroh_peer_on_remote(
                    &ep.ssh,
                    &name,
                    ep.remote.socket.as_deref(),
                    trimmed_device,
                    &canonical_id,
                    expected_daemon_id.as_deref(),
                )?
            };
            json!({
                "device": trimmed_device,
                "endpoint_id": canonical_id,
                "status": status,
            })
        }
        Call::RemoteIrohStatus {
            name,
            expected_daemon_id,
            expected_daemon_endpoint_id,
        } => {
            let cfg = Config::load().map_err(|e| e.to_string())?;
            let remote = cfg
                .remote(&name)
                .ok_or_else(|| format!("no remote named {name:?}"))?;
            if remote.mode == thurm_config::RemoteMode::Direct {
                return Err(format!("{name:?} is a direct host without a thurm daemon"));
            }
            let expected_did =
                resolve_expected_daemon_id(remote, expected_daemon_id.as_deref())?;
            let expected_ep = resolve_expected_iroh_endpoint(
                remote,
                expected_daemon_endpoint_id.as_deref(),
            )?;
            if remote.ssh_target().is_none() {
                return Err(format!(
                    "{name:?} has no SSH management route; run `thurm iroh status` on {name} or \
                     add an optional SSH target"
                ));
            }
            let ep = ssh_for(&name)?;
            let result = pairing::iroh_status_on_remote(
                &ep.ssh,
                &name,
                ep.remote.socket.as_deref(),
                expected_did.as_deref(),
                expected_ep.as_deref(),
            )?;
            let mut out = json!({ "status": result.status });
            if let Some(did) = result.daemon_id {
                out["daemon_id"] = json!(did);
            }
            if let Some(sock) = result.remote_socket.filter(|s| !s.trim().is_empty()) {
                out["remote_socket"] = json!(sock);
            }
            out
        }
        Call::RemoteDaemonIdentity { name } => {
            let cfg = Config::load().map_err(|e| e.to_string())?;
            let remote = cfg
                .remote
                .iter()
                .find(|r| r.name == name)
                .ok_or_else(|| format!("no remote named {name:?}"))?;
            if remote.ssh_target().is_none() {
                return Err(format!(
                    "{name:?} has no SSH management route; add an optional SSH target"
                ));
            }
            let ep = ssh_for(&name)?;
            let id_res = pairing::daemon_identity_on_remote(
                &ep.ssh,
                &name,
                ep.remote.socket.as_deref(),
            )?;
            json!({
                "daemon_id": id_res.daemon_id,
                "remote_socket": id_res.remote_socket,
            })
        }
        Call::RevokeRemotePhone {
            name,
            device,
            expected_daemon_id,
            expected_daemon_endpoint_id,
            expected_journal_host_key,
            expected_remote_socket,
        } => {
            let trimmed_device = device.trim();
            pairing::validate_device_name(trimmed_device)?;
            let provided_did = expected_daemon_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    format!(
                        "daemon identity mismatch: expected_daemon_id is required to revoke on \
                         {name:?}"
                    )
                })?;
            let expected_sock = expected_remote_socket
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    format!(
                        "remote socket mismatch: expected_remote_socket is required to revoke on \
                         {name:?}"
                    )
                })?;
            let ep = ssh_for(&name)?;
            let expected_did = resolve_expected_daemon_id(&ep.remote, Some(provided_did))?
                .ok_or_else(|| {
                    format!(
                        "daemon identity mismatch: expected_daemon_id is required to revoke on \
                         {name:?}"
                    )
                })?;
            let expected_ep = resolve_expected_iroh_endpoint(
                &ep.remote,
                expected_daemon_endpoint_id.as_deref(),
            )?;
            let journal_key = match (
                ep.remote.wireguard.as_deref(),
                ep.wg_server_public_key.as_deref(),
            ) {
                (Some(wg_name), Some(pub_b64)) => pairing::journal_host_key_for_wireguard(
                    &name,
                    &ep.unbridged_ssh,
                    wg_name,
                    pub_b64,
                )?,
                _ => pairing::journal_host_key(&name, &ep.unbridged_ssh)?,
            };
            if let Some(expected_key) = expected_journal_host_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && expected_key != journal_key
            {
                return Err(format!(
                    "remote {name:?} now points to a different SSH destination than when \
                     revocation was queued"
                ));
            }
            pairing::revoke_phone_on_remote(
                &ep.ssh,
                &name,
                ep.remote.socket.as_deref(),
                trimmed_device,
                Some(&expected_did),
                expected_ep.as_deref(),
                Some(expected_sock),
            )?;
            json!({
                "ok": true,
                "daemon_id": expected_did,
                "journal_host_key": journal_key,
                "remote_socket": expected_sock,
            })
        }
        Call::RevokeDevice { name, device } => {
            let ep = ssh_for(&name)?;
            pairing::revoke(&ep.ssh, &device).map_err(|e| e.to_string())?;
            json!("Ok")
        }
        Call::PairedDevices { name, keys } => {
            let ep = ssh_for(&name)?;
            if keys {
                let devices = pairing::device_keys(&ep.ssh).map_err(|e| e.to_string())?;
                return Ok(devices
                    .iter()
                    .map(|d| json!({"device": d.device, "key": d.key}))
                    .collect());
            }
            json!(pairing::devices(&ep.ssh).map_err(|e| e.to_string())?)
        }
        Call::ForwardOpen {
            host,
            port,
            url,
            local,
            at,
            temporary,
        } => {
            let f = forwards();
            // Before reading where the host is: if it is pointed elsewhere from here on, this
            // open (checked against the old destination) is refused rather than attached to the
            // new one.
            let since = f.epoch(&host);
            let cfg = Config::load().map_err(|e| e.to_string())?;
            let port = forward_port(&cfg, &host, port, url.as_deref())?;
            let at = match (at, url.as_deref()) {
                (Some(explicit), Some(u)) => {
                    let url_at = forward::loopback_of(Some(u));
                    if explicit != url_at {
                        return Err(format!(
                            "loopback target {explicit:?} and the link's loopback {url_at:?} differ"
                        ));
                    }
                    explicit
                }
                (Some(explicit), None) => explicit,
                (None, u) => forward::loopback_of(u),
            };
            f.check_for(&host, at, temporary)?;
            // With its link from the start: the change it reports lists the URL it opens at.
            let (fw, new) = if temporary {
                f.open_temporary_at_since(&host, port, local, at, url.as_deref(), since)?
            } else {
                f.open_at_since(&host, port, local, at, url.as_deref(), since)?
            };
            let mut v = forward_json(&fw, url.as_deref());
            v["new"] = json!(new);
            v
        }
        Call::ForwardClose { id } => json!(forward_json(&forwards().close(id)?, None)),
        Call::ForwardList => json!(forward_list(forwards())),
        Call::ForwardGet { id } => {
            forward_json(&forwards().get(id).ok_or("that forward has closed")?, None)
        }
        Call::PortsChanged {
            host,
            pane,
            ports,
            complete,
        } => {
            forwards().ports_changed(&host, pane, ports, complete);
            json!("Ok")
        }
        Call::KnownPorts { host } => json!(forwards().known(&host)),
        Call::HostDisconnected { host } => {
            forwards().host_disconnected(&host);
            json!("Ok")
        }
        Call::HostPanes { host, panes } => {
            forwards().host_panes(&host, &panes);
            json!("Ok")
        }
        Call::LocalProbe => {
            let host = thurm_remote::probe(&LocalShell).map_err(|e| e.to_string())?;
            json!({
                "found": host.thurm.is_some(),
                "protocol_ok": host.speaks_our_protocol(),
            })
        }
    })
}

/// `value` for `key` of a `[[remote]]` as a TOML literal, if the window may set that key.
fn remote_setting_literal(key: &str, value: &serde_json::Value) -> Result<String, String> {
    // A JSON string is also a TOML basic string.
    match (key, value) {
        // Empty: no ssh target, for a host reached over the tailnet (the config refuses it
        // for any other).
        ("host", serde_json::Value::String(s)) => {
            if !s.trim().is_empty() {
                thurm_remote::ssh::validate_target(s.trim())?;
            }
            Ok(json!(s.trim()).to_string())
        }
        ("enabled" | "forward_links", serde_json::Value::Bool(b)) => Ok(b.to_string()),
        ("tailnet", serde_json::Value::String(s)) => {
            thurm_config::parse_remote_tailnet(s)?;
            Ok(json!(s.trim()).to_string())
        }
        ("clipboard_read", serde_json::Value::String(s))
            if matches!(s.as_str(), "ask" | "always" | "never") =>
        {
            Ok(value.to_string())
        }
        ("icon", serde_json::Value::String(s)) => {
            thurm_config::validate_remote_icon(s)?;
            Ok(json!(s.trim()).to_string())
        }
        ("wireguard", serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                thurm_config::validate_wireguard_name(trimmed)?;
            }
            Ok(json!(trimmed).to_string())
        }
        ("iroh", serde_json::Value::String(s)) if s.trim().is_empty() => Ok("\"\"".to_owned()),
        ("iroh", serde_json::Value::Null) => Ok("\"\"".to_owned()),
        ("iroh", serde_json::Value::Object(map)) => {
            let endpoint_id = map
                .get("endpoint_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "iroh.endpoint_id must be a string".to_owned())?;
            let canonical_id = thurm_config::validate_iroh_endpoint_id(endpoint_id)?;
            let relay_url = match map.get("relay_url") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(s)) if s.trim().is_empty() => None,
                Some(serde_json::Value::String(s)) => {
                    Some(thurm_config::validate_iroh_relay_url(s)?)
                }
                Some(_) => return Err("iroh.relay_url must be a string".into()),
            };
            match relay_url {
                Some(relay) => Ok(format!(
                    "{{ endpoint_id = {}, relay_url = {} }}",
                    json!(canonical_id),
                    json!(relay),
                )),
                None => Ok(format!("{{ endpoint_id = {} }}", json!(canonical_id))),
            }
        }
        ("mode", serde_json::Value::String(s)) if matches!(s.as_str(), "thurmd" | "direct") => {
            Ok(value.to_string())
        }
        ("transport", serde_json::Value::String(s))
            if matches!(s.trim(), "" | "mosh" | "mosh_only" | "ssh") =>
        {
            Ok(json!(s.trim()).to_string())
        }
        ("user", serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                thurm_config::validate_remote_user(trimmed)?;
            }
            Ok(json!(trimmed).to_string())
        }
        ("identity_file", serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                thurm_config::validate_identity_file_str(trimmed)?;
            }
            Ok(json!(trimmed).to_string())
        }
        ("mosh_server", serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                thurm_config::validate_mosh_server(trimmed)?;
            }
            Ok(json!(trimmed).to_string())
        }
        ("mosh_ports", serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                thurm_config::validate_mosh_ports(trimmed)?;
            }
            Ok(json!(trimmed).to_string())
        }
        ("host_keys", serde_json::Value::Array(items)) => {
            let mut validated = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err("host_keys entries must be strings".into());
                };
                let trimmed = s.trim();
                thurm_config::validate_host_key_fingerprint(trimmed)?;
                if !validated.iter().any(|k| k == trimmed) {
                    validated.push(trimmed.to_owned());
                }
            }
            Ok(json!(validated).to_string())
        }
        _ => Err(format!("{key} can't be set to {value}")),
    }
}

/// Returns a connected supervisor socket for `name` only when its active transport is a
/// local-peer SSH tunnel (`ssh` or `wireguard`), never an Iroh or Tailnet socket.
fn live_local_peer_socket(name: &str) -> Option<PathBuf> {
    let g = MANAGER.lock();
    g.as_ref().and_then(|m| {
        m.supervisors.get(name).and_then(|s| {
            let st = s.supervisor.status();
            (st.phase == thurm_remote::tunnel::Phase::Connected
                && !st.socket.is_empty()
                && matches!(
                    st.transport,
                    thurm_remote::tunnel::Transport::Ssh
                        | thurm_remote::tunnel::Transport::WireGuard
                ))
            .then(|| PathBuf::from(st.socket))
        })
    })
}

/// Resolves the expected daemon ID from the caller argument and/or saved remote config.
/// Fails closed if both are present and disagree.
fn resolve_expected_daemon_id(
    remote: &thurm_config::RemoteConfig,
    provided: Option<&str>,
) -> Result<Option<String>, String> {
    let provided = provided
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let configured = remote
        .daemon_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    match (provided, configured) {
        (Some(p), Some(c)) if p != c => Err(format!(
            "daemon identity mismatch: requested daemon_id {p} differs from configured {c}"
        )),
        (Some(p), _) => Ok(Some(p)),
        (None, Some(c)) => Ok(Some(c)),
        (None, None) => Ok(None),
    }
}

/// Resolves the expected daemon Iroh `endpoint_id` from the caller argument and/or saved remote
/// config. Fails closed if either is invalid or if both are present and disagree.
fn resolve_expected_iroh_endpoint(
    remote: &thurm_config::RemoteConfig,
    provided: Option<&str>,
) -> Result<Option<String>, String> {
    let provided = provided
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(thurm_config::validate_iroh_endpoint_id)
        .transpose()?;
    let configured = remote
        .iroh
        .as_ref()
        .map(|i| thurm_config::validate_iroh_endpoint_id(&i.endpoint_id))
        .transpose()?;
    match (provided, configured) {
        (Some(p), Some(c)) if p != c => Err(format!(
            "daemon identity mismatch: requested Iroh endpoint {p} differs from configured {c}"
        )),
        (Some(p), _) => Ok(Some(p)),
        (None, Some(c)) => Ok(Some(c)),
        (None, None) => Ok(None),
    }
}

/// The destination that setting `key` to `value` gives a `[[remote]]`, to check that no other
/// saved host has it: an ssh target, a tailnet address, or an Iroh endpoint ID.
fn destination_candidate(key: &str, value: &serde_json::Value) -> Option<add::Candidate> {
    if key == "iroh" {
        let map = value.as_object()?;
        let endpoint_id = map.get("endpoint_id")?.as_str()?;
        let canonical = thurm_config::validate_iroh_endpoint_id(endpoint_id).ok()?;
        return Some(add::Candidate {
            iroh_endpoint_id: Some(canonical),
            ..Default::default()
        });
    }
    let s = value.as_str().map(str::trim).filter(|s| !s.is_empty())?;
    match key {
        "host" => Some(add::Candidate {
            ssh_target: Some(s.to_owned()),
            ..Default::default()
        }),
        "tailnet" => Some(add::Candidate {
            tailnet: Some(s.to_owned()),
            ..Default::default()
        }),
        _ => None,
    }
}

/// Why an add was refused: a failure `add` describes, or anything else.
enum Refused {
    Add(add::AddError),
    Other(String),
}

impl From<String> for Refused {
    fn from(e: String) -> Self {
        Refused::Other(e)
    }
}

impl From<add::AddError> for Refused {
    fn from(e: add::AddError) -> Self {
        Refused::Add(e)
    }
}

/// Connects to the local `thurmd` daemon socket with a short timeout.
fn connect_local_daemon() -> Result<Arc<thurm_client::Client>, String> {
    thurm_client::Client::connect_with_timeout(
        thurm_client::ConnectOptions {
            socket: thurm_config::socket_path(),
            spawn_daemon: None,
            client_name: "thurm-ffi-remote",
            ui: false,
        },
        &[],
        Some(std::time::Duration::from_secs(2)),
        |_| {},
        || {},
    )
    .map_err(|e| format!("local daemon unavailable: {e}"))
}

fn try_local_host_book() -> Option<thurm_proto::SignedHostBook> {
    let c = connect_local_daemon().ok()?;
    if !c.has_capability(thurm_proto::CAP_HOST_BOOK_SYNC) {
        return None;
    }
    match c.request_timeout(
        thurm_proto::Request::HostBookGet,
        Some(std::time::Duration::from_secs(3)),
    ) {
        Ok(thurm_proto::Response::HostBook(book)) => Some(book),
        _ => None,
    }
}

/// Writes `entry`, marked as just added, and has the app connect to it.
fn save_added(entry: &thurm_config::RemoteConfig) -> Result<(), String> {
    thurm_config::edit_remotes(|t| thurm_config::with_remote_added(t, entry))?;
    if let Err(e) = thurm_config::mark_remote_added(&entry.name) {
        log::warn!(
            "remote {}: no first workspace on connecting: {e}",
            entry.name
        );
    }
    sync_manager();
    Ok(())
}

/// Adds `name` at the ssh `target`, once ssh logs in there (optionally bridged through
/// `wireguard`).
fn add_ssh(
    name: &str,
    target: &str,
    wireguard: Option<&str>,
    cfg: &Config,
) -> Result<Value, Refused> {
    thurm_remote::ssh::prepare_dir().map_err(|e| e.to_string())?;
    let base_ssh = Ssh::new(target)?.with_ssh_agent(cfg.ssh_agent, cfg.ssh_agent_socket.clone());
    let classify = |e: thurm_remote::SshError| add::classify_ssh(target, &e);
    let effective = base_ssh.effective_config().map_err(classify)?;
    thurm_remote::ssh::check_forwards(&effective)?;
    let (probe_ssh, wg_active) = if let Some(wg_name) = wireguard {
        let wg_profile = cfg
            .wireguard(wg_name)
            .ok_or_else(|| format!("unknown wireguard profile {wg_name:?}"))?;
        let wg_cfg = thurm_remote::wireguard::resolve_wg_config(wg_name, wg_profile)?;
        let pool_key = format!("profile:{wg_name}");
        let tunnel = thurm_remote::wireguard::WgPool::shared()
            .get_or_connect(&pool_key, wg_cfg)
            .map_err(|e| format!("wireguard: {e}"))?;
        let opts = thurm_remote::wireguard::WgBridgeOptions {
            max_conns: Some(4),
            accept_timeout: Some(std::time::Duration::from_secs(30)),
        };
        let (bridged, bridge) = thurm_remote::wireguard::ssh_over_wireguard_from_effective(
            &base_ssh,
            &effective,
            Arc::clone(&tunnel),
            opts,
        )
        .map_err(classify)?;
        (bridged, Some((pool_key, tunnel, bridge)))
    } else {
        (base_ssh, None)
    };
    let probe_res = thurm_remote::probe(&probe_ssh);
    let wg_pool_info = wg_active.map(|(pool_key, tunnel, bridge)| {
        drop(bridge);
        (pool_key, tunnel)
    });
    let host = match probe_res {
        Ok(host) => host,
        Err(e) => {
            if matches!(e, thurm_remote::SshError::Transient(_))
                && let Some((pool_key, tunnel)) = wg_pool_info
            {
                thurm_remote::wireguard::WgPool::shared().invalidate_if_same(&pool_key, &tunnel);
            }
            return Err(classify(e).into());
        }
    };
    let candidate = add::Candidate {
        ssh_target: Some(target.to_owned()),
        tailnet: None,
        iroh_endpoint_id: None,
        daemon_id: host.info.as_ref().and_then(|i| i.daemon_id.clone()),
    };
    add::check_new(name, &candidate, &cfg.remote)?;
    save_added(&thurm_config::RemoteConfig {
        name: name.to_owned(),
        host: target.to_owned(),
        daemon_id: candidate.daemon_id,
        wireguard: wireguard.map(str::to_owned),
        ..Default::default()
    })?;
    Ok(json!({ "name": name, "host": host }))
}

/// Adds `name` reached over the tailnet at `address`, with no ssh target, once a daemon this
/// Mac can talk to answers there.
fn add_tailnet(
    name: &str,
    address: &str,
    saved: &[thurm_config::RemoteConfig],
) -> Result<Value, Refused> {
    let checked = thurm_remote::tailnet::check(
        address,
        &thurm_config::tailnet_dial_socket_path(),
        thurm_remote::tailnet::CONNECT_TIMEOUT,
    )
    .map_err(|e| add::classify_tailnet(address, e))?;
    if let Some(e) = add::protocol_problem(address, checked.protocol, &checked.build) {
        return Err(e.into());
    }
    let candidate = add::tailnet_candidate(&checked);
    add::check_new(name, &candidate, saved)?;
    save_added(&thurm_config::RemoteConfig {
        name: name.to_owned(),
        host: String::new(),
        tailnet: Some(checked.url.clone()),
        daemon_id: candidate.daemon_id.clone(),
        ..Default::default()
    })?;
    Ok(json!({ "name": name, "tailnet": checked }))
}

fn set_direct_err(err: *mut *mut c_char, json: String) {
    if !err.is_null() {
        unsafe { *err = into_c(json) };
    }
}

fn direct_mode_of(t: thurm_config::DirectTransport) -> thurm_direct::Mode {
    match t {
        thurm_config::DirectTransport::Mosh => thurm_direct::Mode::Mosh,
        thurm_config::DirectTransport::MoshOnly => thurm_direct::Mode::MoshOnly,
        thurm_config::DirectTransport::Ssh => thurm_direct::Mode::Ssh,
    }
}

fn map_direct_resolve_error(e: &thurm_remote::direct::DirectResolveError) -> (String, bool) {
    use thurm_remote::direct::DirectResolveError as E;
    let (kind, attention) = match e {
        E::HostKeyRevoked { .. } => ("host_key_revoked", true),
        E::UnsupportedProxyConfig(_) => ("unsupported_proxy_config", true),
        E::UnsafeAgentSocket(_) => ("unsafe_agent_socket", true),
        E::UnsafeIdentityFile(_) => ("unsafe_identity_file", true),
        E::IdentityFileReadFailed(_) => ("identity_file_read_failed", true),
        E::InvalidConfig(_) | E::InvalidAddress(_) => ("invalid_config", true),
        E::SshConfigLookupFailed(_) | E::WireGuard(_) | E::Other(_) => ("failed", false),
    };
    (crate::direct_failure_json(kind, e, None, None), attention)
}

fn direct_error_kind(json_err: &str) -> (&'static str, String) {
    let parsed: serde_json::Value =
        serde_json::from_str(json_err).unwrap_or_else(|_| json!({ "kind": "failed", "message": json_err }));
    let kind = parsed
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("failed");
    let msg = parsed
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or(json_err)
        .to_owned();
    let static_kind = match kind {
        "unknown_host_key" => "unknown_host_key",
        "host_key_changed" => "host_key_changed",
        "host_key_revoked" => "host_key_revoked",
        "unsupported_host_key" => "unsupported_host_key",
        "key_rejected" => "key_rejected",
        "password_rejected" => "password_rejected",
        "imported_key_rejected" => "imported_key_rejected",
        "passphrase_required" => "passphrase_required",
        "bad_passphrase" => "bad_passphrase",
        "unsupported_key" => "unsupported_key",
        "invalid_key" => "invalid_key",
        "unsafe_agent_socket" => "unsafe_agent_socket",
        "agent_unavailable" => "agent_unavailable",
        "unsafe_identity_file" => "unsafe_identity_file",
        "identity_file_read_failed" => "identity_file_read_failed",
        "unsupported_proxy_config" => "unsupported_proxy_config",
        "invalid_config" => "invalid_config",
        "tailscale_check_required" => "tailscale_check_required",
        "auth_cancelled" => "auth_cancelled",
        "auth_failed" => "auth_failed",
        _ => "failed",
    };
    (static_kind, msg)
}

/// Connects to configured `mode = "direct"` remote `host_name` in-process over SSH/Mosh.
/// Blocks while resolving/handshaking; call off `@MainActor`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_direct_connect_host(
    host_name: *const c_char,
    client_name: *const c_char,
    passphrase: *const c_char,
    on_event: crate::thurm_event_cb,
    on_frame: crate::thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut crate::thurm_client {
    unsafe {
        thurm_direct_connect_host_with_flags(
            host_name,
            client_name,
            passphrase,
            0,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like `thurm_direct_connect_host`, with optional capability opt-in flags
/// (`THURM_CONNECT_FLAG_*`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_direct_connect_host_with_flags(
    host_name: *const c_char,
    client_name: *const c_char,
    passphrase: *const c_char,
    flags: u64,
    on_event: crate::thurm_event_cb,
    on_frame: crate::thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut crate::thurm_client {
    crate::ignore_sigpipe();
    if flags & !crate::KNOWN_CONNECT_FLAGS != 0 {
        set_direct_err(
            err,
            crate::direct_failure_json(
                "failed",
                format!("unknown connect flags: {flags:#x}"),
                None,
                None,
            ),
        );
        return std::ptr::null_mut();
    }
    let Some(name) = (unsafe { opt_str(host_name) }).map(str::to_owned) else {
        set_direct_err(
            err,
            crate::direct_failure_json("failed", "invalid host_name", None, None),
        );
        return std::ptr::null_mut();
    };
    let client_name = unsafe { opt_str(client_name) }.unwrap_or("Thurm").to_owned();
    let passphrase_secret = unsafe { opt_str(passphrase) }
        .filter(|s| !s.is_empty())
        .map(|s| thurm_direct::SecretString::new(s.to_owned()));

    let cfg = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            set_direct_err(err, crate::direct_failure_json("failed", e, None, None));
            return std::ptr::null_mut();
        }
    };
    let Some(remote_cfg) = cfg.remote(&name) else {
        set_direct_err(
            err,
            crate::direct_failure_json(
                "failed",
                format!("no remote named {name:?}"),
                None,
                None,
            ),
        );
        return std::ptr::null_mut();
    };
    if !remote_cfg.enabled {
        set_direct_err(
            err,
            crate::direct_failure_json(
                "failed",
                format!("remote {name:?} is disabled"),
                None,
                None,
            ),
        );
        return std::ptr::null_mut();
    }
    if remote_cfg.mode != thurm_config::RemoteMode::Direct {
        set_direct_err(
            err,
            crate::direct_failure_json(
                "failed",
                format!("remote {name:?} is not configured with mode = \"direct\""),
                None,
                None,
            ),
        );
        return std::ptr::null_mut();
    }

    update_direct_host_state(&name, DirectHostPhase::Connecting, None, None, None);

    let resolved = match thurm_remote::direct::resolve_direct_target(&cfg, remote_cfg) {
        Ok(r) => r,
        Err(e) => {
            let (json_err, is_attn) = map_direct_resolve_error(&e);
            let (kind, msg) = direct_error_kind(&json_err);
            let phase = if is_attn {
                DirectHostPhase::NeedsAttention
            } else {
                DirectHostPhase::Offline
            };
            update_direct_host_state(
                &name,
                phase,
                is_attn.then(|| kind.to_owned()),
                Some(msg),
                None,
            );
            set_direct_err(err, json_err);
            return std::ptr::null_mut();
        }
    };

    match resolved.known_hosts_status {
        thurm_remote::direct::HostKeyTrustStatus::Revoked => {
            let msg = format!(
                "host key for {} is marked @revoked in known_hosts",
                resolved.host
            );
            update_direct_host_state(
                &name,
                DirectHostPhase::NeedsAttention,
                Some("host_key_revoked".into()),
                Some(msg.clone()),
                None,
            );
            set_direct_err(
                err,
                crate::direct_failure_json("host_key_revoked", msg, None, None),
            );
            return std::ptr::null_mut();
        }
        thurm_remote::direct::HostKeyTrustStatus::UnsupportedAlgorithmOnly => {
            let msg = format!(
                "known_hosts for {} contains only unsupported SSH host key algorithms (Ed25519 or ECDSA required)",
                resolved.host
            );
            update_direct_host_state(
                &name,
                DirectHostPhase::NeedsAttention,
                Some("unsupported_host_key".into()),
                Some(msg.clone()),
                None,
            );
            set_direct_err(
                err,
                crate::direct_failure_json("unsupported_host_key", msg, None, None),
            );
            return std::ptr::null_mut();
        }
        _ => {}
    }

    let explicit_identity = remote_cfg
        .identity_file
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let pass_bytes = passphrase_secret.as_ref().map(|p| p.expose().as_bytes());
    let mut private_key = None;
    let mut deferred_passphrase_required = false;

    for id_path in &resolved.identity_files {
        let loaded = match thurm_remote::direct::load_identity_file(id_path) {
            Ok(bytes) => bytes,
            Err(thurm_remote::direct::DirectResolveError::IdentityFileReadFailed(_))
                if !explicit_identity && !id_path.exists() =>
            {
                continue;
            }
            Err(e) => {
                let (json_err, is_attn) = map_direct_resolve_error(&e);
                let (kind, msg) = direct_error_kind(&json_err);
                update_direct_host_state(
                    &name,
                    if is_attn {
                        DirectHostPhase::NeedsAttention
                    } else {
                        DirectHostPhase::Offline
                    },
                    is_attn.then(|| kind.to_owned()),
                    Some(msg),
                    None,
                );
                set_direct_err(err, json_err);
                return std::ptr::null_mut();
            }
        };
        match thurm_ssh::resolve_direct_private_key_with_cancel(
            loaded.expose(),
            pass_bytes,
            None,
            None,
            std::time::Duration::from_secs(20),
        ) {
            Ok(pk) => {
                private_key = Some(pk);
                break;
            }
            Err(thurm_ssh::SessionError::UnsupportedKey(_)) if !explicit_identity => {
                continue;
            }
            Err(thurm_ssh::SessionError::PassphraseRequired)
                if !explicit_identity && resolved.identity_agent.is_some() =>
            {
                deferred_passphrase_required = true;
                continue;
            }
            Err(se) => {
                let de: thurm_direct::DirectError = se.into();
                let json_err = crate::map_direct_connect_error(&de);
                let (kind, msg) = direct_error_kind(&json_err);
                update_direct_host_state(
                    &name,
                    DirectHostPhase::NeedsAttention,
                    Some(kind.to_owned()),
                    Some(msg),
                    None,
                );
                set_direct_err(err, json_err);
                return std::ptr::null_mut();
            }
        }
    }

    if private_key.is_none() && deferred_passphrase_required && resolved.identity_agent.is_none() {
        let json_err = crate::map_direct_connect_error(&thurm_direct::DirectError::PassphraseRequired);
        update_direct_host_state(
            &name,
            DirectHostPhase::NeedsAttention,
            Some("passphrase_required".into()),
            Some("private key is encrypted and requires a passphrase".into()),
            None,
        );
        set_direct_err(err, json_err);
        return std::ptr::null_mut();
    }

    let target = thurm_direct::DirectTarget {
        host: resolved.host.clone(),
        port: resolved.port,
        user: resolved.user.clone(),
        host_keys: resolved.host_keys.clone(),
        mode: direct_mode_of(resolved.transport),
        mosh_server: resolved.mosh_server.clone(),
        mosh_ports: resolved.mosh_ports.clone(),
        allow_tailscale_ssh: resolved.allow_tailscale_ssh,
        ssh_compression: resolved.ssh_compression,
        wireguard: resolved.wireguard.clone(),
    };
    let auth = thurm_direct::DirectAuth {
        base: thurm_direct::AuthOptions {
            device_key: None,
            allow_tailscale_ssh: resolved.allow_tailscale_ssh,
            skip_device_key: true,
            callback: None,
            cancel: None,
            check_timeout: None,
        },
        password: None,
        private_key,
        private_key_pem: None,
        key_passphrase: None,
        agent_socket: resolved.identity_agent.clone(),
    };

    let mut connected_id: Option<u64> = None;
    let res = crate::new_direct_host_connection(
        name.clone(),
        on_event,
        on_frame,
        ctx,
        |conn_id, on_ev, on_disc| {
            let (stream, direct) = thurm_direct::serve_with_auth(target, auth).map_err(|e| {
                if deferred_passphrase_required
                    && matches!(
                        e,
                        thurm_direct::DirectError::AuthFailed(_)
                            | thurm_direct::DirectError::AgentUnavailable(_)
                            | thurm_direct::DirectError::ImportedKeyRejected
                            | thurm_direct::DirectError::KeyRejected
                    )
                {
                    crate::map_direct_connect_error(&thurm_direct::DirectError::PassphraseRequired)
                } else {
                    crate::map_direct_connect_error(&e)
                }
            })?;
            // Register `conn_id` BEFORE `Client::from_stream_timeout` spawns its reader thread
            // so an immediate EOF / `direct_disconnected(conn_id)` is never dropped.
            register_direct_connection(&name, conn_id);
            let mut capabilities = DIRECT_DESKTOP_CAPABILITIES.to_vec();
            if flags & crate::THURM_CONNECT_FLAG_PANE_UID != 0 {
                capabilities.push(thurm_proto::CAP_PANE_UID);
            }
            if flags & crate::THURM_CONNECT_FLAG_AGENT_STATUS_SINCE != 0 {
                capabilities.push(thurm_proto::CAP_AGENT_STATUS_SINCE);
            }
            let client = ::thurm_client::Client::from_stream_timeout(
                stream,
                &client_name,
                false,
                &capabilities,
                Some(std::time::Duration::from_secs(20)),
                on_ev,
                on_disc,
            )
            .map_err(|e| crate::direct_failure_json("failed", e, None, None))?;
            connected_id = Some(conn_id);
            Ok((client, Some(Box::new(direct) as Box<dyn std::any::Any + Send>)))
        },
    );

    match res {
        Ok(ptr) => {
            if let Some(cid) = connected_id {
                mark_direct_connected(&name, cid);
            }
            ptr
        }
        Err(json_err) => {
            let (kind, msg) = direct_error_kind(&json_err);
            let is_attn = !matches!(kind, "failed" | "auth_cancelled");
            let phase = if is_attn {
                DirectHostPhase::NeedsAttention
            } else {
                DirectHostPhase::Offline
            };
            update_direct_host_state(
                &name,
                phase,
                is_attn.then(|| kind.to_owned()),
                Some(msg),
                None,
            );
            set_direct_err(err, json_err);
            std::ptr::null_mut()
        }
    }
}

/// Probes the SSH host key of `address` (without running user authentication). Returns heap-
/// allocated JSON `{"algorithm","fingerprint","host","port","user","trusted","known_hosts_fingerprints"}`
/// (free with `thurm_string_free()`), or NULL with `err` set to structured JSON
/// `{"kind","message","fingerprint"?}` (free with `thurm_string_free()`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_direct_probe_host_json(
    address: *const c_char,
    user: *const c_char,
    wireguard_profile: *const c_char,
    host_keys_json: *const c_char,
    err: *mut *mut c_char,
) -> *mut c_char {
    crate::ignore_sigpipe();
    let Some(address) = (unsafe { opt_str(address) })
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        set_direct_err(
            err,
            crate::direct_failure_json("invalid_config", "address must not be empty", None, None),
        );
        return std::ptr::null_mut();
    };
    let parsed = match add::parse_direct_address(address) {
        Ok(p) => p,
        Err(e) => {
            set_direct_err(
                err,
                crate::direct_failure_json("invalid_config", e, None, None),
            );
            return std::ptr::null_mut();
        }
    };
    let user_override = match unsafe { opt_str(user) } {
        Some(u) if !u.trim().is_empty() => {
            let trimmed = u.trim();
            if let Err(e) = thurm_config::validate_remote_user(trimmed) {
                set_direct_err(
                    err,
                    crate::direct_failure_json("invalid_config", e, None, None),
                );
                return std::ptr::null_mut();
            }
            Some(trimmed.to_owned())
        }
        _ => parsed.user.clone(),
    };
    let wg_profile = unsafe { opt_str(wireguard_profile) }
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref wg) = wg_profile
        && let Err(e) = thurm_config::validate_wireguard_name(wg)
    {
        set_direct_err(
            err,
            crate::direct_failure_json("invalid_config", e, None, None),
        );
        return std::ptr::null_mut();
    }
    let host_keys: Vec<String> = match unsafe { opt_str(host_keys_json) }
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match serde_json::from_str::<Vec<String>>(raw) {
            Ok(list) => {
                for fk in &list {
                    if let Err(e) = thurm_config::validate_host_key_fingerprint(fk) {
                        set_direct_err(
                            err,
                            crate::direct_failure_json("invalid_config", e, None, None),
                        );
                        return std::ptr::null_mut();
                    }
                }
                list
            }
            Err(e) => {
                set_direct_err(
                    err,
                    crate::direct_failure_json(
                        "invalid_config",
                        format!("invalid host_keys_json: {e}"),
                        None,
                        None,
                    ),
                );
                return std::ptr::null_mut();
            }
        },
        None => Vec::new(),
    };
    let cfg = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            set_direct_err(err, crate::direct_failure_json("failed", e, None, None));
            return std::ptr::null_mut();
        }
    };
    let host_str = match parsed.port {
        Some(p) if parsed.host.contains(':') => format!("[{}]:{p}", parsed.host),
        Some(p) => format!("{}:{p}", parsed.host),
        None => parsed.host,
    };
    let temp = thurm_config::RemoteConfig {
        name: "probe".into(),
        host: host_str,
        user: user_override,
        mode: thurm_config::RemoteMode::Direct,
        wireguard: wg_profile,
        host_keys,
        ..Default::default()
    };
    let resolved = match thurm_remote::direct::resolve_direct_target(&cfg, &temp) {
        Ok(r) => r,
        Err(e) => {
            let (json_err, _) = map_direct_resolve_error(&e);
            set_direct_err(err, json_err);
            return std::ptr::null_mut();
        }
    };
    match resolved.known_hosts_status {
        thurm_remote::direct::HostKeyTrustStatus::Revoked => {
            set_direct_err(
                err,
                crate::direct_failure_json(
                    "host_key_revoked",
                    format!(
                        "host key for {} is marked @revoked in known_hosts",
                        resolved.host
                    ),
                    None,
                    None,
                ),
            );
            return std::ptr::null_mut();
        }
        thurm_remote::direct::HostKeyTrustStatus::UnsupportedAlgorithmOnly => {
            set_direct_err(
                err,
                crate::direct_failure_json(
                    "unsupported_host_key",
                    format!(
                        "known_hosts for {} contains only unsupported SSH host key algorithms",
                        resolved.host
                    ),
                    None,
                    None,
                ),
            );
            return std::ptr::null_mut();
        }
        _ => {}
    }
    let target = thurm_direct::DirectTarget {
        host: resolved.host.clone(),
        port: resolved.port,
        user: resolved.user.clone(),
        host_keys: Vec::new(),
        mode: direct_mode_of(resolved.transport),
        mosh_server: resolved.mosh_server.clone(),
        mosh_ports: resolved.mosh_ports.clone(),
        allow_tailscale_ssh: resolved.allow_tailscale_ssh,
        ssh_compression: resolved.ssh_compression,
        wireguard: resolved.wireguard.clone(),
    };
    match thurm_direct::probe_host_key(&target, None) {
        Ok(probe) => {
            let trusted = resolved.host_keys.contains(&probe.fingerprint);
            into_c(
                json!({
                    "algorithm": probe.algorithm,
                    "fingerprint": probe.fingerprint,
                    "host": resolved.host,
                    "port": resolved.port,
                    "user": resolved.user,
                    "trusted": trusted,
                    "known_hosts_fingerprints": resolved.host_keys,
                })
                .to_string(),
            )
        }
        Err(e) => {
            set_direct_err(err, crate::map_direct_connect_error(&e));
            std::ptr::null_mut()
        }
    }
}

/// One remote operation: `json` is {"op": "...", ...} (see `Call`); answers the result as
/// JSON or {"error": "..."}. Operations that talk to a host block (ssh); call them off the
/// main thread. Free the result.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_remote_call(json: *const c_char) -> *mut c_char {
    crate::ignore_sigpipe();
    let Some(text) = (unsafe { opt_str(json) }) else {
        return into_c(crate::error_json("invalid string"));
    };
    let out = match serde_json::from_str::<Call>(text) {
        Ok(c) => match call(c) {
            Ok(v) => v.to_string(),
            Err(e) => crate::error_json(e),
        },
        Err(e) => crate::error_json(format!("bad call: {e}")),
    };
    into_c(out)
}

/// Add a `[[remote]]` host with an optional WireGuard tunnel profile name (`wireguard` may be
/// NULL or empty). Blocks while probing the host; call off the main thread. Free the result.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_remote_add_with_wireguard(
    name: *const c_char,
    address: *const c_char,
    wireguard: *const c_char,
) -> *mut c_char {
    crate::ignore_sigpipe();
    let (Some(name), Some(address)) = (unsafe { opt_str(name) }, unsafe { opt_str(address) })
    else {
        return into_c(crate::error_json("invalid host name or address"));
    };
    let wireguard = if wireguard.is_null() {
        None
    } else {
        let Some(wg) = (unsafe { opt_str(wireguard) }) else {
            return into_c(crate::error_json("invalid UTF-8 in wireguard profile name"));
        };
        let trimmed = wg.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let out = match call(Call::Add {
        name: name.to_owned(),
        address: address.to_owned(),
        wireguard,
    }) {
        Ok(v) => v.to_string(),
        Err(e) => crate::error_json(e),
    };
    into_c(out)
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct WireGuardSaveInput {
    endpoint: Option<String>,
    server_public_key: Option<String>,
    private_key: Option<thurm_config::RedactedSecret>,
    private_key_file: Option<String>,
    preshared_key: Option<thurm_config::RedactedSecret>,
    preshared_key_file: Option<String>,
    #[serde(alias = "client_ip")]
    address: Option<String>,
    mtu: Option<u16>,
    #[serde(alias = "persistent_keepalive")]
    persistent_keepalive_secs: Option<u16>,
    allowed_ips: Option<Vec<String>>,
    config_file: Option<String>,
    clear_preshared_key: bool,
}

fn non_empty_trimmed(opt: Option<String>) -> Option<String> {
    opt.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

/// Resync remote supervisors after mutating `[wireguard.<name>]`, then evict any pooled
/// WireGuard tunnel for `name` (dropped off-thread via [`stop_later_all`]) and force-reconnect
/// supervisors referencing `name` so updated `config_file` / key file contents take effect
/// immediately even when the `WireGuardConfig` struct fields themselves did not change.
fn refresh_wireguard_profile(name: &str, force_reconnect: bool) {
    sync_manager();

    let pool = thurm_remote::wireguard::WgPool::shared();
    let mut evicted_wg = Vec::new();
    if let Some(t) = pool.take(&format!("profile:{name}")) {
        evicted_wg.push(t);
    }
    if let Some(t) = pool.take(name) {
        evicted_wg.push(t);
    }

    if force_reconnect {
        let g = MANAGER.lock();
        if let Some(m) = g.as_ref() {
            let affected: Vec<String> = m
                .destinations
                .iter()
                .filter(|(_, d)| d.3.as_deref() == Some(name))
                .map(|(host, _)| host.clone())
                .collect();
            for host in affected {
                forwards().host_moved(&host);
                if let Some(managed) = m.supervisors.get(&host) {
                    managed.supervisor.force_reconnect();
                    forwards().await_settings(&host, managed.supervisor.settings());
                }
            }
        }
    }

    stop_later_all(Vec::new(), evicted_wg, Vec::new());
}

fn wireguard_save_impl(
    name: &str,
    profile_json: &str,
    preserve_existing_secrets: bool,
) -> Result<(), String> {
    thurm_config::validate_wireguard_name(name)?;
    if profile_json.len() > thurm_config::WG_MAX_CONF_BYTES {
        return Err(format!(
            "wireguard profile JSON exceeds maximum size of {} bytes",
            thurm_config::WG_MAX_CONF_BYTES
        ));
    }
    let input: WireGuardSaveInput = serde_json::from_str(profile_json)
        .map_err(|e| format!("invalid wireguard profile JSON: {e}"))?;

    let server_public_key = non_empty_trimmed(input.server_public_key);
    if let Some(ref pk) = server_public_key {
        thurm_wg::PublicKey::from_base64(pk)
            .map_err(|e| format!("wireguard.{name}.server_public_key: {e}"))?;
    }

    let private_key = match input.private_key {
        Some(secret) => {
            let trimmed = secret.expose().trim();
            if trimmed.is_empty() {
                None
            } else if trimmed == thurm_config::WG_REDACTED_SENTINEL {
                Some(thurm_config::RedactedSecret::from(
                    thurm_config::WG_REDACTED_SENTINEL,
                ))
            } else {
                thurm_wg::SecretKey::from_base64(trimmed)
                    .map_err(|e| format!("wireguard.{name}.private_key: {e}"))?;
                Some(thurm_config::RedactedSecret::new(trimmed.to_owned()))
            }
        }
        None => None,
    };

    let preshared_key = if input.clear_preshared_key {
        if preserve_existing_secrets {
            Some(thurm_config::RedactedSecret::from(""))
        } else {
            None
        }
    } else {
        match input.preshared_key {
            Some(secret) => {
                let trimmed = secret.expose().trim();
                if trimmed.is_empty() {
                    if preserve_existing_secrets {
                        Some(thurm_config::RedactedSecret::from(""))
                    } else {
                        None
                    }
                } else if trimmed == thurm_config::WG_REDACTED_SENTINEL {
                    Some(thurm_config::RedactedSecret::from(
                        thurm_config::WG_REDACTED_SENTINEL,
                    ))
                } else {
                    thurm_wg::SecretKey::from_base64(trimmed)
                        .map_err(|e| format!("wireguard.{name}.preshared_key: {e}"))?;
                    Some(thurm_config::RedactedSecret::new(trimmed.to_owned()))
                }
            }
            None => None,
        }
    };

    let allowed_ips = input.allowed_ips.and_then(|list| {
        let cleaned: Vec<String> = list
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        (!cleaned.is_empty()).then_some(cleaned)
    });

    let preshared_key_file = if input.clear_preshared_key {
        None
    } else {
        non_empty_trimmed(input.preshared_key_file)
    };

    let profile = thurm_config::WireGuardConfig {
        endpoint: non_empty_trimmed(input.endpoint),
        server_public_key,
        private_key,
        private_key_file: non_empty_trimmed(input.private_key_file),
        preshared_key,
        preshared_key_file,
        address: non_empty_trimmed(input.address),
        mtu: input.mtu,
        persistent_keepalive_secs: input.persistent_keepalive_secs,
        allowed_ips,
        config_file: non_empty_trimmed(input.config_file),
    };

    thurm_config::upsert_wireguard_profile_with_validator(
        &thurm_config::config_path(),
        name,
        &profile,
        preserve_existing_secrets,
        |resolved| thurm_remote::wireguard::resolve_wg_config(name, resolved).map(|_| ()),
    )?;
    refresh_wireguard_profile(name, true);
    Ok(())
}

/// Create or update `[wireguard.<name>]` in `settings.toml` and resync remote supervisors.
/// Blocks; call off the main thread. Returns NULL on success, or a heap-allocated error string
/// (free with `thurm_string_free()`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_wireguard_save(
    name: *const c_char,
    profile_json: *const c_char,
    preserve_existing_secrets: bool,
) -> *mut c_char {
    let (Some(name), Some(profile_json)) =
        (unsafe { opt_str(name) }, unsafe { opt_str(profile_json) })
    else {
        return into_c("missing wireguard profile name or JSON".into());
    };
    match wireguard_save_impl(name, profile_json, preserve_existing_secrets) {
        Ok(()) => std::ptr::null_mut(),
        Err(e) => into_c(e),
    }
}

fn wireguard_import_conf_impl(
    name: &str,
    conf_path: &str,
    reference_file: bool,
) -> Result<(), String> {
    thurm_remote::wireguard::import_wg_quick_conf_file(
        &thurm_config::config_path(),
        name,
        conf_path,
        reference_file,
    )?;
    refresh_wireguard_profile(name, true);
    Ok(())
}

/// Import a `wg-quick` `.conf` file into `[wireguard.<name>]` in `settings.toml` and resync
/// remote supervisors. Blocks; call off the main thread. Returns NULL on success, or an error
/// string (free with `thurm_string_free()`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_wireguard_import_conf(
    name: *const c_char,
    conf_path: *const c_char,
    reference_file: bool,
) -> *mut c_char {
    let (Some(name), Some(conf_path)) = (unsafe { opt_str(name) }, unsafe { opt_str(conf_path) })
    else {
        return into_c("missing wireguard profile name or .conf path".into());
    };
    match wireguard_import_conf_impl(name, conf_path, reference_file) {
        Ok(()) => std::ptr::null_mut(),
        Err(e) => into_c(e),
    }
}

/// Remove `[wireguard.<name>]` and resync remote supervisors. Blocks; call off the main thread.
/// Returns NULL on success, or an error string (free with `thurm_string_free()`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_wireguard_remove(name: *const c_char) -> *mut c_char {
    let Some(name) = (unsafe { opt_str(name) }) else {
        return into_c("missing wireguard profile name".into());
    };
    match thurm_config::remove_wireguard_profile(&thurm_config::config_path(), name) {
        Ok(()) => {
            refresh_wireguard_profile(name, true);
            std::ptr::null_mut()
        }
        Err(e) => into_c(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_parse() {
        for s in [
            r#"{"op":"status"}"#,
            r#"{"op":"plan","name":"devbox","bins":null}"#,
            r#"{"op":"install","name":"devbox","method":"download","bins":"/x"}"#,
            r#"{"op":"upgrade_daemon","name":"devbox","allow_restart":false}"#,
            r#"{"op":"clipboard_read","host":"devbox"}"#,
            r#"{"op":"link","host":null,"url":"https://x"}"#,
            r#"{"op":"open_app","host":"devbox","app":"zed","url":"file:///work/repo"}"#,
            r#"{"op":"open_app","host":null,"app":"zed","url":"file:///tmp/proj"}"#,
            r#"{"op":"handoff_prepare","host":"devbox","path":"/r","branch":null}"#,
            r#"{"op":"handoff_cleanup","id":"a/b/c","force":true}"#,
            r#"{"op":"handoff_list"}"#,
            r#"{"op":"add","name":"pi","address":"me@pi"}"#,
            r#"{"op":"add","name":"pi","address":"me@10.0.10.5","wireguard":"home"}"#,
            r#"{"op":"add","name":"bastion","address":"bastion.tail1234.ts.net"}"#,
            r#"{"op":"added","name":"pi"}"#,
            r#"{"op":"take_added","name":"pi"}"#,
            r#"{"op":"doctor","name":"pi","bins":null}"#,
            r#"{"op":"doctor_fix","name":"pi","id":"hooks.claude","bins":null}"#,
            r#"{"op":"terminal_argv","name":"pi","script":"exec claude"}"#,
            r#"{"op":"remove","name":"pi"}"#,
            r#"{"op":"set","name":"pi","key":"enabled","value":false}"#,
            r#"{"op":"pairing_hosts"}"#,
            r#"{"op":"discover_tailnet"}"#,
            r#"{"op":"discover_tailnet","include_non_thurm":true,"include_plain":true,"timeout_ms":1500}"#,
            r#"{"op":"host_book_get"}"#,
            r#"{"op":"host_book_sync_from_config"}"#,
            r#"{"op":"host_book_adopt","record":{"id":"id-1","name":"mini","ssh_host":"mini.tail.ts.net","ssh_port":22,"ssh_user":"nkl","ssh_host_keys":[],"tailnet_url":"wss://mini.tail.ts.net/v1/connect","plain_urls":[],"forward_links":false,"enabled":true,"rev":1,"updated_at_ms":100,"writer_id":"mac","deleted":false}}"#,
            r#"{"op":"authorize_device","name":"pi","key":"ecdsa-sha2-nistp256 AAAA thurm-ios:iPhone"}"#,
            r#"{"op":"authorize_device","name":"pi","key":"ecdsa-sha2-nistp256 AAAA thurm-ios:iPhone","replace":false}"#,
            r#"{"op":"revoke_device","name":"pi","device":"iPhone"}"#,
            r#"{"op":"paired_devices","name":"pi"}"#,
            r#"{"op":"paired_devices","name":"pi","keys":true}"#,
            r#"{"op":"local_probe"}"#,
            r#"{"op":"forward_open","host":"pi","port":5173}"#,
            r#"{"op":"forward_open","host":"pi","url":"http://localhost:5173/","local":5174}"#,
            r#"{"op":"forward_open","host":"pi","port":54321,"local":54321,"temporary":true}"#,
            r#"{"op":"forward_close","id":3}"#,
            r#"{"op":"forward_list"}"#,
            r#"{"op":"forward_get","id":3}"#,
            r#"{"op":"ports_changed","host":"pi","pane":2,"ports":[{"port":5173,"address":"127.0.0.1","pid":9,"command":"vite"}],"complete":true}"#,
            r#"{"op":"known_ports","host":"pi"}"#,
            // As the app relays a PortsChanged: with `initial`, a list like any other here.
            r#"{"op":"ports_changed","host":"pi","pane":2,"ports":[],"complete":true,"initial":true}"#,
            r#"{"op":"host_disconnected","host":"pi"}"#,
            r#"{"op":"host_panes","host":"pi","panes":[]}"#,
            r#"{"op":"host_panes","host":"pi","panes":[2,3]}"#,
        ] {
            serde_json::from_str::<Call>(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        }
        // Assert `keys`, `temporary` and `at` actually decode (Serde ignores unknown fields by default).
        for (request, wanted) in [
            (r#"{"op":"paired_devices","name":"pi"}"#, false),
            (r#"{"op":"paired_devices","name":"pi","keys":true}"#, true),
        ] {
            assert!(matches!(
                serde_json::from_str::<Call>(request).unwrap(),
                Call::PairedDevices { name, keys } if name == "pi" && keys == wanted
            ));
        }
        assert!(matches!(
            serde_json::from_str::<Call>(
                r#"{"op":"forward_open","host":"pi","port":54321,"local":54321,"temporary":true}"#
            )
            .unwrap(),
            Call::ForwardOpen {
                host,
                port: Some(54321),
                url: None,
                local: Some(54321),
                at: None,
                temporary: true,
            } if host == "pi"
        ));
        assert!(matches!(
            serde_json::from_str::<Call>(
                r#"{"op":"forward_open","host":"pi","port":54321,"local":54321,"at":"V6","temporary":true}"#
            )
            .unwrap(),
            Call::ForwardOpen {
                host,
                port: Some(54321),
                url: None,
                local: Some(54321),
                at: Some(thurm_proto::stream::Loopback::V6),
                temporary: true,
            } if host == "pi"
        ));
        assert!(matches!(
            serde_json::from_str::<Call>(r#"{"op":"forward_open","host":"pi","port":5173}"#)
                .unwrap(),
            Call::ForwardOpen {
                host,
                port: Some(5173),
                url: None,
                local: None,
                at: None,
                temporary: false,
            } if host == "pi"
        ));
        let v = call(Call::Link {
            host: Some("devbox".into()),
            url: "file:///etc/hosts".into(),
        })
        .unwrap();
        assert_eq!(v, json!({"action": "copy_path", "path": "/etc/hosts"}));
        let v = call(Call::OpenApp {
            host: None,
            app: "zed".into(),
            url: "file:///tmp/proj/main.rs%3A42".into(),
        })
        .unwrap();
        assert_eq!(v, json!({"url": "zed://file/tmp/proj/main.rs:42"}));
        assert!(
            call(Call::OpenApp {
                host: None,
                app: "bogus".into(),
                url: "file:///tmp/proj".into(),
            })
            .unwrap_err()
            .contains("unsupported open app")
        );
        let v = call(Call::ClipboardRead { host: None }).unwrap();
        assert_eq!(v, json!("allow"));
        // Refusing to replace a key must survive decoding, and not asking keeps replacing.
        for (field, expected) in [("", true), (r#","replace":false"#, false)] {
            let text = format!(r#"{{"op":"authorize_device","name":"pi","key":"k"{field}}}"#);
            let parsed: Call = serde_json::from_str(&text).unwrap();
            assert!(
                matches!(parsed, Call::AuthorizeDevice { replace, .. } if replace == expected),
                "{text}"
            );
        }
        // A bad key is refused before looking for the host.
        let e = call(Call::AuthorizeDevice {
            name: "nowhere".into(),
            key: "ssh-ed25519 AAAA thurm-ios:iPhone".into(),
            replace: true,
        })
        .unwrap_err();
        assert!(e.contains("not a Thurm device key"), "{e}");
    }

    #[test]
    fn an_unreadable_config_stops_no_tunnel() {
        let _serial = REMOTE_CB_TEST_LOCK.lock();
        let remote = |name: &str| thurm_config::RemoteConfig {
            name: name.into(),
            host: "me@nowhere".into(),
            // Turned off: its supervisor makes no connection.
            enabled: false,
            ..Default::default()
        };
        let sup = Supervisor::start(
            remote("devbox"),
            Some(Ssh::new("me@nowhere").unwrap()),
            false,
            |_| {},
        );
        let mut m = Manager {
            supervisors: HashMap::from([(
                "devbox".to_owned(),
                ManagedSupervisor {
                    supervisor: sup,
                    stopped: Arc::new(AtomicBool::new(false)),
                },
            )]),
            direct_hosts: HashMap::new(),
            cb_gen: 0,
            destinations: HashMap::new(),
        };
        // Being rewritten: nothing stops.
        let _ = sync_with(&mut m, Err("expected `=`".into()));
        assert!(m.supervisors.contains_key("devbox"));
        // Read, without the host: its tunnel stops.
        let _ = sync_with(&mut m, Ok(Config::parse("").unwrap()));
        assert!(m.supervisors.is_empty());
    }

    #[test]
    fn a_move_the_tunnel_cannot_take_does_not_shut_its_forwards_out_for_good() {
        let _serial = REMOTE_CB_TEST_LOCK.lock();
        // A name of its own: the app's forwards are shared by these tests.
        let name = "bad-move";
        let remote = |host: &str| thurm_config::RemoteConfig {
            name: name.into(),
            host: host.into(),
            enabled: false,
            ..Default::default()
        };
        let cfg = |host: &str| {
            let mut c = Config::parse("").unwrap();
            c.remote = vec![remote(host)];
            c
        };
        // Its tunnel, connected with the settings it starts with.
        let tunnel = forwards().host_started(name);
        let sup = Supervisor::start(
            remote("me@one"),
            Some(Ssh::new("me@one").unwrap()),
            false,
            |_| {},
        );
        let settings = sup.settings();
        forwards().host_connected(name, tunnel, settings);
        let mut m = Manager {
            supervisors: HashMap::from([(
                name.to_owned(),
                ManagedSupervisor {
                    supervisor: sup,
                    stopped: Arc::new(AtomicBool::new(false)),
                },
            )]),
            direct_hosts: HashMap::new(),
            cb_gen: 0,
            destinations: HashMap::new(),
        };
        let _ = sync_with(&mut m, Ok(cfg("me@one")));
        assert_eq!(forwards().opens(name), Ok(()));
        // Pointed at an ssh target the tunnel refuses: it keeps going where it went.
        let _ = sync_with(&mut m, Ok(cfg("-oProxyCommand=x")));
        assert_eq!(forwards().opens(name), Ok(()), "forwards shut out for good");
    }

    #[test]
    fn reports_list_forwards_as_the_app_reads_them_and_in_order() {
        let dir = std::env::temp_dir().join(format!("thurm-ffi-reports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = Forwards::new(dir.join("forwards.json"), dir_socket);
        let reports = std::sync::Arc::new(Mutex::new(Vec::<Value>::new()));
        let theirs = reports.clone();
        report_changes(&f, move |r| {
            theirs.lock().push(serde_json::from_str(r).unwrap())
        });
        let (fw, _) = f.open("devbox", 7000, Some(0)).unwrap();
        f.close(fw.id).unwrap();
        {
            let r = reports.lock();
            assert_eq!(r[0]["change"]["change"], "opened");
            assert_eq!(r[0]["change"]["forward"]["local_port"], fw.local);
            assert_eq!(r[0]["forwards"][0]["local_port"], fw.local);
            assert_eq!(r[1]["change"]["why"], "closed");
            assert_eq!(r[1]["change"]["forward"]["local_port"], fw.local);
            assert_eq!(r[1]["forwards"], json!([]));
        }
        // Forwards opened and closed on many threads at once: the last report is what is open.
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let f = f.clone();
                std::thread::spawn(move || {
                    for j in 0..10 {
                        let (fw, _) = f.open(&format!("h{i}"), 8000 + j, Some(0)).unwrap();
                        if j % 2 == 0 {
                            f.close(fw.id).unwrap();
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let last = reports.lock().last().unwrap()["forwards"].clone();
        assert_eq!(last, json!(forward_list(&f)));
        for fw in f.list() {
            f.close(fw.id).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_config_closes_no_forward() {
        let dir = std::env::temp_dir().join(format!("thurm-ffi-reconcile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = Forwards::new(dir.join("forwards.json"), dir_socket);
        let (fw, _) = f.open("devbox", 7000, Some(0)).unwrap();
        let on = Config::parse("[[remote]]\nname = \"devbox\"\nhost = \"a\"\n").unwrap();
        let mut destinations = HashMap::new();
        reconcile_forwards(&f, &mut destinations, Ok(&on));
        assert_eq!(f.list(), vec![fw.clone()]);
        // The config can't be read for a moment (being rewritten): nothing changes.
        reconcile_forwards(&f, &mut destinations, Err("expected `=`".into()));
        assert_eq!(f.list(), vec![fw.clone()]);
        assert!(
            destinations.contains_key("devbox"),
            "where hosts point is kept"
        );
        // Read again, without the host: its forward closes.
        let none = Config::parse("").unwrap();
        reconcile_forwards(&f, &mut destinations, Ok(&none));
        assert!(f.list().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn dir_socket(host: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!("/nonexistent/{host}.sock"))
    }

    #[test]
    fn a_host_pointed_elsewhere_has_moved() {
        let cfg = |devbox: &str| {
            Config::parse(&format!(
                "[wireguard.home]\nendpoint = \"203.0.113.10:51820\"\nserver_public_key = \"AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=\"\nprivate_key = \"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=\"\naddress = \"10.0.10.2/24\"\n[[remote]]\nname = \"devbox\"\n{devbox}\n[[remote]]\nname = \"pi\"\nhost = \"pi\"\n"
            ))
            .unwrap()
        };
        let initial = cfg("host = \"a\"");
        let before: HashMap<String, Destination> = initial
            .remote
            .iter()
            .map(|r| (r.name.clone(), destination(r, &initial)))
            .collect();
        // Settings that keep the destination: not moved.
        assert!(
            moved(
                &before,
                &cfg("host = \"a\"\nforward_links = false\nclipboard_read = \"never\"\nicon = \"mac-studio\"")
            )
            .is_empty()
        );
        assert!(moved(&before, &cfg("host = \"a\"\nenabled = false")).is_empty());
        // Another ssh target, socket, tailnet address, or wireguard profile under the same name: moved.
        assert_eq!(moved(&before, &cfg("host = \"b\"")), ["devbox"]);
        assert_eq!(
            moved(&before, &cfg("host = \"a\"\nsocket = \"/run/x.sock\"")),
            ["devbox"]
        );
        assert_eq!(
            moved(
                &before,
                &cfg("host = \"a\"\ntailnet = \"wss://devbox.tail1.ts.net/v1/connect\"")
            ),
            ["devbox"]
        );
        assert_eq!(
            moved(&before, &cfg("host = \"a\"\nwireguard = \"home\"")),
            ["devbox"]
        );
        // Changing an active wireguard profile's endpoint also counts as moving the host.
        let wg_before_cfg = cfg("host = \"a\"\nwireguard = \"home\"");
        let wg_before: HashMap<String, Destination> = wg_before_cfg
            .remote
            .iter()
            .map(|r| (r.name.clone(), destination(r, &wg_before_cfg)))
            .collect();
        let wg_moved_cfg = Config::parse(
            "[wireguard.home]\nendpoint = \"203.0.113.20:51820\"\nserver_public_key = \"AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=\"\nprivate_key = \"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=\"\naddress = \"10.0.10.2/24\"\n[[remote]]\nname = \"devbox\"\nhost = \"a\"\nwireguard = \"home\"\n[[remote]]\nname = \"pi\"\nhost = \"pi\"\n",
        )
        .unwrap();
        assert_eq!(moved(&wg_before, &wg_moved_cfg), ["devbox"]);
        // A host added since: nothing to move.
        assert!(moved(&HashMap::new(), &cfg("host = \"b\"")).is_empty());
    }

    #[test]
    fn forwards_only_for_hosts_that_are_on() {
        let cfg = Config::parse(
            "[[remote]]\nname = \"on\"\nhost = \"a\"\n[[remote]]\nname = \"off\"\nhost = \"b\"\nenabled = false\n",
        )
        .unwrap();
        assert_eq!(forward_port(&cfg, "on", Some(5173), None), Ok(5173));
        assert_eq!(
            forward_port(&cfg, "on", None, Some("https://localhost:8443/x")),
            Ok(8443)
        );
        let e = forward_port(&cfg, "off", Some(5173), None).unwrap_err();
        assert!(e.contains("turned off"), "{e}");
        assert!(forward_port(&cfg, "gone", Some(5173), None).is_err());
        assert!(forward_port(&cfg, "on", None, Some("https://example.com")).is_err());
        assert!(forward_port(&cfg, "on", None, None).is_err());
        // A port and a link that agree; and that don't.
        assert_eq!(
            forward_port(&cfg, "on", Some(8443), Some("https://localhost:8443/x")),
            Ok(8443)
        );
        let e = forward_port(&cfg, "on", Some(5173), Some("http://localhost:3000/")).unwrap_err();
        assert!(e.contains("differ"), "{e}");
        assert!(forward_port(&cfg, "on", Some(5173), Some("https://example.com/")).is_err());
    }

    #[test]
    fn a_listed_forward_opens_at_the_link_it_was_opened_for() {
        let mut fw = forward::Forward {
            id: 1,
            host: "devbox".into(),
            remote_port: 8443,
            at: Default::default(),
            local: 18443,
            local_at: Default::default(),
            local_v6_unavailable: false,
            link: None,
        };
        assert_eq!(forward_json(&fw, None)["url"], "http://localhost:18443/");
        fw.link = Some("https://localhost:8443/app".into());
        assert_eq!(
            forward_json(&fw, None)["url"],
            "https://localhost:18443/app"
        );
        assert_eq!(
            forward_json(&fw, Some("http://127.0.0.1:8443/b"))["url"],
            "http://127.0.0.1:18443/b"
        );
    }

    #[test]
    fn remote_v6_ordinary_forward_with_local_v4_only_uses_ipv4_url() {
        let mut fw = forward::Forward {
            id: 2,
            host: "devbox".into(),
            remote_port: 8443,
            at: thurm_proto::stream::Loopback::V6,
            local: 18443,
            local_at: thurm_proto::stream::Loopback::V4,
            local_v6_unavailable: true,
            link: None,
        };
        assert_eq!(forward_json(&fw, None)["url"], "http://127.0.0.1:18443/");
        fw.link = Some("https://[::1]:8443/app?x=1".into());
        assert_eq!(
            forward_json(&fw, None)["url"],
            "https://127.0.0.1:18443/app?x=1"
        );
        assert_eq!(
            forward_json(&fw, Some("http://[::1]:8443/other"))["url"],
            "http://127.0.0.1:18443/other"
        );
        assert_eq!(
            forward_json(&fw, Some("https://localhost:8443/secure"))["url"],
            "https://localhost:18443/secure"
        );
    }

    #[test]
    fn temporary_v6_forward_with_link_keeps_ipv6_in_open_and_get_json() {
        if std::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).is_err() {
            return;
        }
        let dir = PathBuf::from(format!(
            "/tmp/thurm-ffi-v6-link-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let sock = dir.join("unused.sock");
        let f = Forwards::new(dir.join("forwards.json"), move |_| sock.clone());
        // Pick an exact port outside ephemeral ranges.
        let mut port = 17_000 + (std::process::id() % 40) as u16 * 50;
        while std::net::TcpStream::connect_timeout(
            &(std::net::Ipv6Addr::LOCALHOST, port).into(),
            std::time::Duration::from_millis(50),
        )
        .is_ok()
        {
            port += 1;
        }
        let link = format!("https://me:pw@[::1]:{port}/oauth/cb?code=1#done");
        let since = f.epoch("devbox");
        let (fw, new) = f
            .open_temporary_at_since(
                "devbox",
                port,
                Some(port),
                thurm_proto::stream::Loopback::V6,
                Some(&link),
                since,
            )
            .unwrap();
        assert!(new);
        let open_json = forward_json(&fw, Some(&link));
        assert_eq!(open_json["url"], link);
        let fetched = f.get(fw.id).expect("temporary V6 forward is open");
        let get_json = forward_json(&fetched, None);
        assert_eq!(get_json["url"], link);
        assert_eq!(get_json["local_port"], port);
        f.close(fw.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn destinations_are_checked_against_other_hosts() {
        let host = destination_candidate("host", &json!(" me@pi ")).unwrap();
        assert_eq!(host.ssh_target.as_deref(), Some("me@pi"));
        let tailnet = destination_candidate("tailnet", &json!("pi.tail1.ts.net")).unwrap();
        assert_eq!(tailnet.tailnet.as_deref(), Some("pi.tail1.ts.net"));
        // No ssh target, and the other settings, point at no host.
        assert_eq!(destination_candidate("host", &json!(" ")), None);
        assert_eq!(destination_candidate("enabled", &json!(false)), None);
        assert_eq!(destination_candidate("clipboard_read", &json!("ask")), None);
    }

    #[test]
    fn remote_setting_literals() {
        assert_eq!(
            remote_setting_literal("enabled", &json!(false)).unwrap(),
            "false"
        );
        assert_eq!(
            remote_setting_literal("host", &json!(" me@pi ")).unwrap(),
            "\"me@pi\""
        );
        assert_eq!(
            remote_setting_literal("clipboard_read", &json!("never")).unwrap(),
            "\"never\""
        );
        // No ssh target: only a host reached over the tailnet may have none.
        let empty = remote_setting_literal("host", &json!(" ")).unwrap();
        assert_eq!(empty, "\"\"");
        let ssh_only = "[[remote]]\nname = \"a\"\nhost = \"me@a\"\n";
        assert!(thurm_config::with_remote_setting(ssh_only, "a", "host", &empty).is_err());
        let tailnet = "[[remote]]\nname = \"a\"\nhost = \"me@a\"\ntailnet = \"a\"\n";
        assert!(thurm_config::with_remote_setting(tailnet, "a", "host", &empty).is_ok());
        assert!(remote_setting_literal("host", &json!("a b")).is_err());
        assert!(remote_setting_literal("host", &json!("-oProxyCommand=evil")).is_err());
        assert!(remote_setting_literal("host", &json!(1)).is_err());
        assert!(remote_setting_literal("clipboard_read", &json!("maybe")).is_err());
        assert!(remote_setting_literal("enabled", &json!("yes")).is_err());
        assert_eq!(
            remote_setting_literal("forward_links", &json!(false)).unwrap(),
            "false"
        );
        assert_eq!(
            remote_setting_literal("icon", &json!(" mac-studio ")).unwrap(),
            "\"mac-studio\""
        );
        assert_eq!(remote_setting_literal("icon", &json!("")).unwrap(), "\"\"");
        assert!(remote_setting_literal("icon", &json!("bad\nicon")).is_err());
        assert!(remote_setting_literal("icon", &json!(1)).is_err());
        assert!(remote_setting_literal("name", &json!("x")).is_err());
        assert_eq!(
            remote_setting_literal("tailnet", &json!("wss://bastion.tail1234.ts.net")).unwrap(),
            "\"wss://bastion.tail1234.ts.net\""
        );
        assert!(remote_setting_literal("tailnet", &json!("https://bastion")).is_err());
        assert_eq!(
            remote_setting_literal("wireguard", &json!(" home ")).unwrap(),
            "\"home\""
        );
        assert_eq!(
            remote_setting_literal("wireguard", &json!("")).unwrap(),
            "\"\""
        );
        assert!(remote_setting_literal("wireguard", &json!("bad name")).is_err());
        assert!(remote_setting_literal("wireguard", &json!(1)).is_err());
    }

    #[test]
    fn sync_with_wireguard_config_tracks_profile_changes_without_moving_stale_forwards() {
        let _serial = REMOTE_CB_TEST_LOCK.lock();
        let cfg_v1 = Config::parse(
            "[wireguard.home]\n\
             endpoint = \"203.0.113.10:51820\"\n\
             server_public_key = \"AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=\"\n\
             private_key = \"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=\"\n\
             address = \"10.0.10.2/24\"\n\
             [[remote]]\n\
             name = \"wg-sync\"\n\
             host = \"me@10.0.10.10\"\n\
             wireguard = \"home\"\n\
             enabled = false\n",
        )
        .unwrap();
        let cfg_v2 = Config::parse(
            "[wireguard.home]\n\
             endpoint = \"203.0.113.20:51820\"\n\
             server_public_key = \"AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=\"\n\
             private_key = \"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=\"\n\
             address = \"10.0.10.2/24\"\n\
             [[remote]]\n\
             name = \"wg-sync\"\n\
             host = \"me@10.0.10.10\"\n\
             wireguard = \"home\"\n\
             enabled = false\n",
        )
        .unwrap();

        let mut m = Manager {
            supervisors: HashMap::new(),
            direct_hosts: HashMap::new(),
            cb_gen: 0,
            destinations: HashMap::new(),
        };
        let _ = sync_with(&mut m, Ok(cfg_v1));
        let sup = &m.supervisors["wg-sync"].supervisor;
        assert_eq!(
            sup.status().transport,
            thurm_remote::tunnel::Transport::WireGuard
        );
        let s1 = sup.settings();

        let _ = sync_with(&mut m, Ok(cfg_v2));
        let s2 = m.supervisors["wg-sync"].supervisor.settings();
        assert!(
            s2 > s1,
            "updating [wireguard.home] endpoint must bump supervisor settings"
        );

        let cleared = sync_with(&mut m, Ok(Config::parse("").unwrap()));
        finish_sync(cleared);
    }

    static REMOTE_CB_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn remotes_stop_drains_inflight_forward_callback_and_blocks_further_emits() {
        use std::sync::atomic::AtomicUsize;

        let _serial = REMOTE_CB_TEST_LOCK.lock();

        struct BarrierCtx {
            entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            calls: AtomicUsize,
            after_stop: AtomicBool,
            saw_after_stop: AtomicBool,
        }

        unsafe extern "C" fn on_status(ctx: *mut c_void, json: *const c_char) {
            let st = unsafe { &*(ctx as *const BarrierCtx) };
            let text = unsafe { std::ffi::CStr::from_ptr(json) }.to_string_lossy();
            if st.after_stop.load(Ordering::Acquire) {
                st.saw_after_stop.store(true, Ordering::Release);
            }
            st.calls.fetch_add(1, Ordering::SeqCst);
            if text.contains("cb-drain-host") {
                if let Some(tx) = st.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = st.release.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
        }

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let ctx_data = Arc::new(BarrierCtx {
            entered: std::sync::Mutex::new(Some(entered_tx)),
            release: std::sync::Mutex::new(Some(release_rx)),
            calls: AtomicUsize::new(0),
            after_stop: AtomicBool::new(false),
            saw_after_stop: AtomicBool::new(false),
        });
        let raw = Arc::into_raw(ctx_data.clone()) as *mut c_void;

        start_with_config(Some(on_status), raw, Ok(Config::parse("").unwrap()));

        let open_thread = std::thread::spawn(|| forwards().open("cb-drain-host", 9123, Some(0)));
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("in-flight callback never started");

        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            thurm_remotes_stop();
            let _ = stop_tx.send(());
        });
        assert!(
            stop_rx
                .recv_timeout(std::time::Duration::from_millis(80))
                .is_err(),
            "thurm_remotes_stop returned while callback was still in flight"
        );

        release_tx.send(()).unwrap();
        stop_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("thurm_remotes_stop did not finish after callback exited");
        let (fw, _) = open_thread.join().unwrap().unwrap();

        ctx_data.after_stop.store(true, Ordering::Release);
        let count_at_stop = ctx_data.calls.load(Ordering::SeqCst);
        let _ = forwards().close(fw.id);
        assert!(
            !ctx_data.saw_after_stop.load(Ordering::Acquire),
            "callback ran after thurm_remotes_stop returned"
        );
        assert_eq!(ctx_data.calls.load(Ordering::SeqCst), count_at_stop);

        unsafe { drop(Arc::from_raw(raw as *const BarrierCtx)) };
    }

    #[test]
    fn remotes_start_replaces_callback_and_suppresses_old_generation() {
        let _serial = REMOTE_CB_TEST_LOCK.lock();

        struct LogCtx(Mutex<Vec<String>>);
        unsafe extern "C" fn push_json(ctx: *mut c_void, json: *const c_char) {
            let log = unsafe { &*(ctx as *const LogCtx) };
            let text = unsafe { std::ffi::CStr::from_ptr(json) }
                .to_string_lossy()
                .into_owned();
            log.0.lock().push(text);
        }

        let log1 = Arc::new(LogCtx(Mutex::new(Vec::new())));
        let log2 = Arc::new(LogCtx(Mutex::new(Vec::new())));
        let raw1 = Arc::into_raw(log1.clone()) as *mut c_void;
        let raw2 = Arc::into_raw(log2.clone()) as *mut c_void;

        let disabled_cfg = Config::parse(
            "[[remote]]\nname = \"gen-test\"\nhost = \"me@nowhere\"\nenabled = false\n",
        )
        .unwrap();
        start_with_config(Some(push_json), raw1, Ok(disabled_cfg.clone()));
        let gen1 = MANAGER.lock().as_ref().unwrap().cb_gen;

        // Replace callback via start_with_config (bumping CALLBACK_GEN and draining old reads).
        start_with_config(Some(push_json), raw2, Ok(disabled_cfg));
        let gen2 = MANAGER.lock().as_ref().unwrap().cb_gen;
        assert!(gen2 > gen1);

        // Simulate a late callback from generation 1 after replacement: it must be suppressed.
        // `start_with_config` already drained `FORWARD_CB` readers before returning, so `log1`
        // must receive zero further callbacks, whereas `log2` may asynchronously receive the new
        // supervisor's initial `"phase":"disabled"` notification (assert on sentinels, not total
        // length).
        let count1_before = log1.0.lock().len();
        {
            let guard = FORWARD_CB.read();
            if let Some(target) = *guard
                && target.generation == gen1
            {
                emit(target.cb, target.ctx, r#"{"name":"stale-gen1"}"#);
            }
            if let Some(target) = *guard
                && target.generation == gen2
            {
                emit(target.cb, target.ctx, r#"{"name":"live-gen2"}"#);
            }
        }
        let assert_logs = || {
            let l1 = log1.0.lock();
            let l2 = log2.0.lock();
            assert_eq!(l1.len(), count1_before, "{:?}", *l1);
            assert_eq!(
                l1.iter()
                    .filter(|s| s.contains("stale-gen1") || s.contains("live-gen2"))
                    .count(),
                0,
                "{:?}",
                *l1
            );
            assert_eq!(
                l2.iter().filter(|s| s.contains("stale-gen1")).count(),
                0,
                "{:?}",
                *l2
            );
            assert_eq!(
                l2.iter().filter(|s| s.contains("live-gen2")).count(),
                1,
                "{:?}",
                *l2
            );
        };
        assert_logs();

        thurm_remotes_stop();
        assert_logs();
        unsafe {
            drop(Arc::from_raw(raw1 as *const LogCtx));
            drop(Arc::from_raw(raw2 as *const LogCtx));
        }
    }

    #[test]
    fn wireguard_ffi_save_import_remove_and_add_validation() {
        use std::ffi::{CStr, CString};
        use std::os::unix::fs::PermissionsExt;

        struct ConfigDirGuard(Option<std::ffi::OsString>);
        impl Drop for ConfigDirGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(prev) => std::env::set_var("THURM_CONFIG_DIR", prev),
                        None => std::env::remove_var("THURM_CONFIG_DIR"),
                    }
                }
            }
        }

        let _serial = REMOTE_CB_TEST_LOCK.lock();
        let dir = std::env::temp_dir().join(format!("thurm-ffi-wg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), "").unwrap();
        let _guard = ConfigDirGuard(std::env::var_os("THURM_CONFIG_DIR"));
        unsafe {
            std::env::set_var("THURM_CONFIG_DIR", &dir);
        }

        let take_err = |ptr: *mut c_char| -> Option<String> {
            if ptr.is_null() {
                None
            } else {
                let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
                unsafe { crate::thurm_string_free(ptr) };
                Some(s)
            }
        };

        let priv_key = thurm_wg::SecretKey::generate();
        let peer_pub = thurm_wg::SecretKey::generate().public_key().to_base64();
        let psk = thurm_wg::SecretKey::generate();
        // Encode keys via base64 using standard alphabet (reuse thurm_wg::PublicKey/Config or manual).
        let priv_b64 = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        let psk_b64 = "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=";
        let _ = (priv_key, psk);

        // 1. Reject low-order non-contributory Curve25519 public key.
        let low_order_pub = "AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let c_name = CString::new("badpub").unwrap();
        let c_bad_json = CString::new(
            json!({
                "endpoint": "203.0.113.10:51820",
                "server_public_key": low_order_pub,
                "private_key": priv_b64,
                "address": "10.0.10.2/24",
            })
            .to_string(),
        )
        .unwrap();
        let err = take_err(unsafe {
            thurm_wireguard_save(c_name.as_ptr(), c_bad_json.as_ptr(), false)
        })
        .expect("low-order public key must fail");
        assert!(err.contains("low-order"), "{err}");

        // 2. Save valid inline profile -> 0600 settings.toml.
        let c_home = CString::new("home").unwrap();
        let c_good_json = CString::new(
            json!({
                "endpoint": "203.0.113.10:51820",
                "server_public_key": peer_pub,
                "private_key": priv_b64,
                "preshared_key": psk_b64,
                "address": "10.0.10.2/24",
                "mtu": 1380,
                "persistent_keepalive": 25,
                "allowed_ips": ["10.0.10.0/24"],
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            take_err(unsafe { thurm_wireguard_save(c_home.as_ptr(), c_good_json.as_ptr(), false) }),
            None
        );
        let overlay = dir.join("settings.toml");
        let mode = std::fs::metadata(&overlay).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // 3. Edit preserving private_key while explicitly clearing preshared_key.
        let c_edit_json = CString::new(
            json!({
                "endpoint": "203.0.113.99:51820",
                "server_public_key": peer_pub,
                "address": "10.0.10.2/24",
                "clear_preshared_key": true,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            take_err(unsafe { thurm_wireguard_save(c_home.as_ptr(), c_edit_json.as_ptr(), true) }),
            None
        );
        let cfg = Config::load().unwrap();
        let home = cfg.wireguard("home").unwrap();
        assert_eq!(home.endpoint.as_deref(), Some("203.0.113.99:51820"));
        assert_eq!(
            home.private_key.as_ref().map(thurm_config::RedactedSecret::expose),
            Some(priv_b64)
        );
        assert!(home.preshared_key.is_none());

        // 4. Import .conf: inline allows 0644 regular file, rejects symlink; reference_file requires 0600.
        let conf_text = format!(
            "[Interface]\nPrivateKey = {priv_b64}\nAddress = 10.66.66.2/24\n\
             [Peer]\nPublicKey = {peer_pub}\nEndpoint = 203.0.113.55:51820\nAllowedIPs = 10.66.66.0/24\n"
        );
        let conf_file = dir.join("office.conf");
        std::fs::write(&conf_file, &conf_text).unwrap();
        std::fs::set_permissions(&conf_file, std::fs::Permissions::from_mode(0o644)).unwrap();

        let c_office = CString::new("office").unwrap();
        let c_conf_path = CString::new(conf_file.to_str().unwrap()).unwrap();
        let ref_err = take_err(unsafe {
            thurm_wireguard_import_conf(c_office.as_ptr(), c_conf_path.as_ptr(), true)
        })
        .expect("reference_file must reject 0644");
        assert!(ref_err.contains("permissions are too open"), "{ref_err}");

        assert_eq!(
            take_err(unsafe {
                thurm_wireguard_import_conf(c_office.as_ptr(), c_conf_path.as_ptr(), false)
            }),
            None
        );
        let cfg = Config::load().unwrap();
        assert_eq!(
            cfg.wireguard("office").unwrap().endpoint.as_deref(),
            Some("203.0.113.55:51820")
        );

        let sym_conf = dir.join("sym.conf");
        std::os::unix::fs::symlink(&conf_file, &sym_conf).unwrap();
        let c_sym = CString::new(sym_conf.to_str().unwrap()).unwrap();
        let sym_err = take_err(unsafe {
            thurm_wireguard_import_conf(c_office.as_ptr(), c_sym.as_ptr(), false)
        })
        .expect("inline import must reject symlink");
        assert!(sym_err.contains("symlink"), "{sym_err}");

        std::fs::set_permissions(&conf_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let c_linked = CString::new("linked").unwrap();
        assert_eq!(
            take_err(unsafe {
                thurm_wireguard_import_conf(c_linked.as_ptr(), c_conf_path.as_ptr(), true)
            }),
            None
        );
        let cfg = Config::load().unwrap();
        let linked = cfg.wireguard("linked").unwrap();
        assert_eq!(linked.config_file.as_deref(), conf_file.to_str());
        assert!(linked.private_key.is_none());

        // 5. thurm_remote_add_with_wireguard rejects combining tailnet + wireguard and unknown profile.
        let c_host = CString::new("box").unwrap();
        let c_tailnet = CString::new("box.tail1234.ts.net").unwrap();
        let add_resp = take_err(unsafe {
            thurm_remote_add_with_wireguard(c_host.as_ptr(), c_tailnet.as_ptr(), c_home.as_ptr())
        })
        .unwrap();
        assert!(add_resp.contains("cannot combine tailnet and wireguard"), "{add_resp}");

        let c_unknown = CString::new("missing").unwrap();
        let c_ssh = CString::new("me@10.0.10.5").unwrap();
        let add_resp2 = take_err(unsafe {
            thurm_remote_add_with_wireguard(c_host.as_ptr(), c_ssh.as_ptr(), c_unknown.as_ptr())
        })
        .unwrap();
        assert!(add_resp2.contains("unknown wireguard profile"), "{add_resp2}");

        // 6. Remove succeeds cleanly when unreferenced.
        assert_eq!(take_err(unsafe { thurm_wireguard_remove(c_home.as_ptr()) }), None);
        assert_eq!(take_err(unsafe { thurm_wireguard_remove(c_office.as_ptr()) }), None);
        assert_eq!(take_err(unsafe { thurm_wireguard_remove(c_linked.as_ptr()) }), None);
        assert!(Config::load().unwrap().wireguard.is_empty());

        // 7. thurm_wireguard_save validates config_file & private_key_file on disk BEFORE writing
        //    settings.toml (rejecting 0o644 and malformed files cleanly).
        let open_conf = dir.join("open.conf");
        std::fs::write(&open_conf, &conf_text).unwrap();
        std::fs::set_permissions(&open_conf, std::fs::Permissions::from_mode(0o644)).unwrap();
        let c_open = CString::new("openconf").unwrap();
        let c_open_json = CString::new(json!({ "config_file": open_conf }).to_string()).unwrap();
        let open_err = take_err(unsafe {
            thurm_wireguard_save(c_open.as_ptr(), c_open_json.as_ptr(), false)
        })
        .expect("0o644 config_file must be rejected before write");
        assert!(open_err.contains("permissions are too open"), "{open_err}");
        assert!(Config::load().unwrap().wireguard("openconf").is_none());

        let bad_conf = dir.join("bad.conf");
        std::fs::write(&bad_conf, "[Interface]\nNotValid = ???\n").unwrap();
        std::fs::set_permissions(&bad_conf, std::fs::Permissions::from_mode(0o600)).unwrap();
        let c_bad_conf_json = CString::new(json!({ "config_file": bad_conf }).to_string()).unwrap();
        assert!(
            take_err(unsafe {
                thurm_wireguard_save(c_open.as_ptr(), c_bad_conf_json.as_ptr(), false)
            })
            .is_some(),
            "malformed config_file must be rejected before write"
        );
        assert!(Config::load().unwrap().wireguard("openconf").is_none());

        let open_key = dir.join("open.key");
        std::fs::write(&open_key, format!("{priv_b64}\n")).unwrap();
        std::fs::set_permissions(&open_key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let c_key_json = CString::new(
            json!({
                "endpoint": "203.0.113.10:51820",
                "server_public_key": peer_pub,
                "private_key_file": open_key,
                "address": "10.0.10.2/24",
            })
            .to_string(),
        )
        .unwrap();
        let open_key_err = take_err(unsafe {
            thurm_wireguard_save(c_open.as_ptr(), c_key_json.as_ptr(), false)
        })
        .expect("0o644 private_key_file must be rejected before write");
        assert!(open_key_err.contains("permissions are too open"), "{open_key_err}");
        assert!(Config::load().unwrap().wireguard("openconf").is_none());

        let bad_key = dir.join("bad.key");
        std::fs::write(&bad_key, "not-valid-base64!!!\n").unwrap();
        std::fs::set_permissions(&bad_key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let c_bad_key_json = CString::new(
            json!({
                "endpoint": "203.0.113.10:51820",
                "server_public_key": peer_pub,
                "private_key_file": bad_key,
                "address": "10.0.10.2/24",
            })
            .to_string(),
        )
        .unwrap();
        assert!(
            take_err(unsafe {
                thurm_wireguard_save(c_open.as_ptr(), c_bad_key_json.as_ptr(), false)
            })
            .is_some(),
            "malformed private_key_file must be rejected before write"
        );
        assert!(Config::load().unwrap().wireguard("openconf").is_none());

        // 8. clear_preshared_key = true clears preshared_key_file as well as inline preshared_key.
        let psk_file = dir.join("wg.psk");
        std::fs::write(&psk_file, format!("{psk_b64}\n")).unwrap();
        std::fs::set_permissions(&psk_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let c_psk_host = CString::new("pskfile").unwrap();
        let c_with_psk_file = CString::new(
            json!({
                "endpoint": "203.0.113.10:51820",
                "server_public_key": peer_pub,
                "private_key": priv_b64,
                "preshared_key_file": psk_file,
                "address": "10.0.10.2/24",
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            take_err(unsafe {
                thurm_wireguard_save(c_psk_host.as_ptr(), c_with_psk_file.as_ptr(), false)
            }),
            None
        );
        assert!(
            Config::load()
                .unwrap()
                .wireguard("pskfile")
                .unwrap()
                .preshared_key_file
                .is_some()
        );
        let c_clear_psk_file = CString::new(
            json!({
                "endpoint": "203.0.113.10:51820",
                "server_public_key": peer_pub,
                "preshared_key_file": psk_file,
                "clear_preshared_key": true,
                "address": "10.0.10.2/24",
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            take_err(unsafe {
                thurm_wireguard_save(c_psk_host.as_ptr(), c_clear_psk_file.as_ptr(), true)
            }),
            None
        );
        let cleared = Config::load().unwrap();
        let psk_prof = cleared.wireguard("pskfile").unwrap();
        assert!(psk_prof.preshared_key.is_none());
        assert!(psk_prof.preshared_key_file.is_none());
        assert_eq!(take_err(unsafe { thurm_wireguard_remove(c_psk_host.as_ptr()) }), None);

        // 9. NULL-pointer handling for all 4 WireGuard / remote C FFI exports.
        assert!(
            take_err(unsafe {
                thurm_wireguard_save(std::ptr::null(), c_good_json.as_ptr(), false)
            })
            .is_some()
        );
        assert!(
            take_err(unsafe { thurm_wireguard_save(c_home.as_ptr(), std::ptr::null(), false) })
                .is_some()
        );
        assert!(
            take_err(unsafe {
                thurm_wireguard_import_conf(std::ptr::null(), c_conf_path.as_ptr(), false)
            })
            .is_some()
        );
        assert!(
            take_err(unsafe {
                thurm_wireguard_import_conf(c_office.as_ptr(), std::ptr::null(), false)
            })
            .is_some()
        );
        assert!(take_err(unsafe { thurm_wireguard_remove(std::ptr::null()) }).is_some());
        let null_name_add = take_err(unsafe {
            thurm_remote_add_with_wireguard(std::ptr::null(), c_ssh.as_ptr(), std::ptr::null())
        })
        .unwrap();
        assert!(null_name_add.contains("error"), "{null_name_add}");
        let null_addr_add = take_err(unsafe {
            thurm_remote_add_with_wireguard(c_host.as_ptr(), std::ptr::null(), std::ptr::null())
        })
        .unwrap();
        assert!(null_addr_add.contains("error"), "{null_addr_add}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_hosts_manager_lifecycle_kick_state_files_and_exclusions() {
        use std::ffi::CString;

        struct EnvGuard {
            prev_cfg: Option<std::ffi::OsString>,
            prev_state: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.prev_cfg {
                        Some(v) => std::env::set_var("THURM_CONFIG_DIR", v),
                        None => std::env::remove_var("THURM_CONFIG_DIR"),
                    }
                    match &self.prev_state {
                        Some(v) => std::env::set_var("THURM_STATE_DIR", v),
                        None => std::env::remove_var("THURM_STATE_DIR"),
                    }
                }
            }
        }

        let _serial = REMOTE_CB_TEST_LOCK.lock();
        let dir = std::path::PathBuf::from(format!(
            "/tmp/thurm-ffi-direct-mgr-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg_dir = dir.join("cfg");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        let _env = EnvGuard {
            prev_cfg: std::env::var_os("THURM_CONFIG_DIR"),
            prev_state: std::env::var_os("THURM_STATE_DIR"),
        };
        unsafe {
            std::env::set_var("THURM_CONFIG_DIR", &cfg_dir);
            std::env::set_var("THURM_STATE_DIR", &state_dir);
        }
        std::fs::write(cfg_dir.join("config.toml"), "").unwrap();

        let status_emits = Box::new(std::sync::atomic::AtomicUsize::new(0));
        let status_ctx = (&*status_emits as *const std::sync::atomic::AtomicUsize)
            .cast_mut()
            .cast::<c_void>();
        extern "C" fn count_status(ctx: *mut c_void, _json: *const c_char) {
            if !ctx.is_null() {
                unsafe {
                    (*(ctx.cast::<std::sync::atomic::AtomicUsize>()))
                        .fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        unsafe { thurm_remotes_start(Some(count_status), status_ctx) };

        // 1. AddDirect creates mode = "direct" remote without spawning any Supervisor.
        let add_res = call(serde_json::from_value(json!({
            "op": "add_direct",
            "name": "lab",
            "address": "me@lab.example:2222",
            "transport": "mosh",
            "mosh_ports": "60000:60100",
        }))
        .unwrap())
        .unwrap();
        assert_eq!(add_res["name"], "lab");
        assert_eq!(add_res["mode"], "direct");
        let _ = thurm_config::take_remote_added("lab");

        {
            let g = MANAGER.lock();
            let m = g.as_ref().unwrap();
            assert!(!m.supervisors.contains_key("lab"), "must not spawn Supervisor");
            assert!(m.direct_hosts.contains_key("lab"));
            assert!(!m.destinations.contains_key("lab"), "forwards must exclude direct host");
        }

        // State file must exist with Transport::Direct.
        let state_path = thurm_config::remote_state_path("lab");
        let raw_state = std::fs::read_to_string(&state_path).expect("direct .state file must be written");
        let st: thurm_remote::tunnel::Status = serde_json::from_str(&raw_state).unwrap();
        assert_eq!(st.transport, thurm_remote::tunnel::Transport::Direct);
        assert_eq!(st.phase, thurm_remote::tunnel::Phase::Connected);

        // Call::Status includes `lab`.
        let status_list = call(Call::Status).unwrap();
        let arr = status_list.as_array().unwrap();
        assert!(arr.iter().any(|s| s["name"] == "lab" && s["transport"] == "direct"), "{status_list}");

        // 2. Direct host is excluded from Forwards, PairingHosts, and daemon-only Call ops.
        let cfg = Config::load().unwrap();
        let fwd_err = forward_port(&cfg, "lab", Some(8080), None).unwrap_err();
        assert!(fwd_err.contains("direct host"), "{fwd_err}");
        let pairing = call(Call::PairingHosts).unwrap();
        assert!(!pairing.as_array().unwrap().iter().any(|e| e["name"] == "lab"));
        for op_json in [
            json!({"op":"plan","name":"lab"}),
            json!({"op":"doctor","name":"lab"}),
            json!({"op":"terminal_argv","name":"lab","script":"echo hi"}),
            json!({"op":"paired_devices","name":"lab"}),
            json!({"op":"revoke_device","name":"lab","device":"iPhone"}),
        ] {
            let parsed: Call = serde_json::from_value(op_json).unwrap();
            let err = call(parsed).unwrap_err();
            assert!(err.contains("direct host"), "{err}");
        }

        // 3. Call::Set accepts direct keys and updates manager destination.
        call(Call::Set {
            name: "lab".into(),
            key: "transport".into(),
            value: json!("mosh_only"),
        })
        .unwrap();
        assert_eq!(
            Config::load().unwrap().remote("lab").unwrap().effective_transport(),
            thurm_config::DirectTransport::MoshOnly
        );
        call(Call::Set {
            name: "lab".into(),
            key: "mosh_ports".into(),
            value: json!(""),
        })
        .unwrap();
        call(Call::Set {
            name: "lab".into(),
            key: "transport".into(),
            value: json!("ssh"),
        })
        .unwrap();
        assert_eq!(
            Config::load().unwrap().remote("lab").unwrap().effective_transport(),
            thurm_config::DirectTransport::Ssh
        );

        // 4. thurm_remote_kick / thurm_remote_reset preserve NeedsAttention on global kick/reset,
        //    clear on explicit retry, re-emit Ready on global reset (avoiding stranding direct hosts
        //    after Swift backoff clear), and leave Connected untouched.
        update_direct_host_state(
            "lab",
            DirectHostPhase::NeedsAttention,
            Some("passphrase_required".into()),
            Some("needs passphrase".into()),
            None,
        );
        unsafe { thurm_remote_kick(std::ptr::null(), true) };
        assert_eq!(
            MANAGER.lock().as_ref().unwrap().direct_hosts["lab"].phase,
            DirectHostPhase::NeedsAttention
        );
        unsafe { thurm_remote_reset(std::ptr::null()) };
        assert_eq!(
            MANAGER.lock().as_ref().unwrap().direct_hosts["lab"].phase,
            DirectHostPhase::NeedsAttention
        );
        let c_lab = CString::new("lab").unwrap();
        unsafe { thurm_remote_kick(c_lab.as_ptr(), true) };
        assert_eq!(
            MANAGER.lock().as_ref().unwrap().direct_hosts["lab"].phase,
            DirectHostPhase::Ready
        );
        let before_reset = status_emits.load(Ordering::SeqCst);
        unsafe { thurm_remote_reset(std::ptr::null()) };
        assert_eq!(
            status_emits.load(Ordering::SeqCst),
            before_reset + 1,
            "global thurm_remote_reset must re-emit Ready so cleared Swift backoff retries"
        );
        update_direct_host_state("lab", DirectHostPhase::Connected, None, None, Some(42));
        let before_connected_reset = status_emits.load(Ordering::SeqCst);
        unsafe { thurm_remote_reset(std::ptr::null()) };
        assert_eq!(status_emits.load(Ordering::SeqCst), before_connected_reset);
        unsafe { thurm_remote_kick(c_lab.as_ptr(), true) };
        assert_eq!(
            MANAGER.lock().as_ref().unwrap().direct_hosts["lab"].phase,
            DirectHostPhase::Connected
        );

        // 5. Disabling or thurm_remotes_stop removes <name>.state.
        call(Call::Set {
            name: "lab".into(),
            key: "enabled".into(),
            value: json!(false),
        })
        .unwrap();
        assert!(!state_path.exists(), "disabling direct host must remove .state file");

        call(Call::Set {
            name: "lab".into(),
            key: "enabled".into(),
            value: json!(true),
        })
        .unwrap();
        assert!(state_path.exists());
        thurm_remotes_stop();
        assert!(!state_path.exists(), "thurm_remotes_stop must remove direct .state files");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_desktop_probe_connect_host_and_disconnect_and_wait() {
        use std::ffi::{CStr, CString};
        use std::os::unix::fs::PermissionsExt as _;

        struct EnvGuard {
            prev_cfg: Option<std::ffi::OsString>,
            prev_state: Option<std::ffi::OsString>,
            prev_home: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.prev_cfg {
                        Some(v) => std::env::set_var("THURM_CONFIG_DIR", v),
                        None => std::env::remove_var("THURM_CONFIG_DIR"),
                    }
                    match &self.prev_state {
                        Some(v) => std::env::set_var("THURM_STATE_DIR", v),
                        None => std::env::remove_var("THURM_STATE_DIR"),
                    }
                    match &self.prev_home {
                        Some(v) => std::env::set_var("HOME", v),
                        None => std::env::remove_var("HOME"),
                    }
                }
            }
        }

        let _serial = REMOTE_CB_TEST_LOCK.lock();
        let dir = std::path::PathBuf::from(format!(
            "/tmp/thurm-ffi-direct-conn-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg_dir = dir.join("cfg");
        let state_dir = dir.join("state");
        let home_dir = dir.join("home");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(home_dir.join(".ssh")).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(home_dir.join(".ssh"), std::fs::Permissions::from_mode(0o700))
            .unwrap();

        let _env = EnvGuard {
            prev_cfg: std::env::var_os("THURM_CONFIG_DIR"),
            prev_state: std::env::var_os("THURM_STATE_DIR"),
            prev_home: std::env::var_os("HOME"),
        };
        unsafe {
            std::env::set_var("THURM_CONFIG_DIR", &cfg_dir);
            std::env::set_var("THURM_STATE_DIR", &state_dir);
            std::env::set_var("HOME", &home_dir);
        }
        std::fs::write(cfg_dir.join("config.toml"), "").unwrap();

        let (id_pub, id_pem) = thurm_ssh::testing::ed25519_keypair([55u8; 32]);
        let id_path = home_dir.join(".ssh/id_ed25519_test");
        std::fs::write(&id_path, &id_pem).unwrap();
        std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let server = thurm_ssh::testing::serve_with(
            &thurm_ssh::testing::TestKey::new(88),
            thurm_ssh::testing::Options {
                allowed_public_keys: vec![id_pub],
                ..Default::default()
            },
        );
        let target = thurm_ssh::testing::target(&server);
        let addr = format!("{}@{}:{}", target.user, target.host, target.port);
        let expected_fp = target.host_keys[0].clone();

        // 1. thurm_direct_probe_host_json discovers host key without authenticating.
        let c_addr = CString::new(addr.clone()).unwrap();
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let probed_ptr = unsafe {
            thurm_direct_probe_host_json(
                c_addr.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                &mut err_ptr,
            )
        };
        assert!(err_ptr.is_null(), "unexpected probe error");
        assert!(!probed_ptr.is_null());
        let probed_json: Value = serde_json::from_str(
            unsafe { CStr::from_ptr(probed_ptr) }.to_str().unwrap(),
        )
        .unwrap();
        unsafe { crate::thurm_string_free(probed_ptr) };
        assert_eq!(probed_json["algorithm"], "ssh-ed25519");
        assert_eq!(probed_json["fingerprint"], expected_fp);
        assert_eq!(probed_json["trusted"], false);

        // 2. Register direct host without pinned host_keys -> unknown_host_key fails closed.
        let status_emits = Box::new(std::sync::atomic::AtomicUsize::new(0));
        let status_ctx = (&*status_emits as *const std::sync::atomic::AtomicUsize)
            .cast_mut()
            .cast::<c_void>();
        extern "C" fn count_status(ctx: *mut c_void, _json: *const c_char) {
            if !ctx.is_null() {
                unsafe {
                    (*(ctx.cast::<std::sync::atomic::AtomicUsize>()))
                        .fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        unsafe { thurm_remotes_start(Some(count_status), status_ctx) };
        call(serde_json::from_value(json!({
            "op": "add_direct",
            "name": "box",
            "address": addr,
            "transport": "ssh",
            "identity_file": id_path.to_str().unwrap(),
        }))
        .unwrap())
        .unwrap();
        let c_name = CString::new("box").unwrap();
        let c_client_name = CString::new("ThurmTest").unwrap();
        let client_unpinned = unsafe {
            thurm_direct_connect_host(
                c_name.as_ptr(),
                c_client_name.as_ptr(),
                std::ptr::null(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err_ptr,
            )
        };
        assert!(client_unpinned.is_null());
        let err_str = unsafe { CStr::from_ptr(err_ptr) }.to_str().unwrap().to_owned();
        unsafe { crate::thurm_string_free(err_ptr) };
        err_ptr = std::ptr::null_mut();
        let err_v: Value = serde_json::from_str(&err_str).unwrap();
        assert_eq!(err_v["kind"], "unknown_host_key", "{err_v}");
        assert_eq!(err_v["fingerprint"], expected_fp);

        // 3. Pin host_keys -> thurm_direct_connect_host succeeds, sets Connected,
        //    thurm_is_direct_host == true, and thurm_disconnect_and_wait cleans up cleanly.
        call(Call::Set {
            name: "box".into(),
            key: "host_keys".into(),
            value: json!([expected_fp]),
        })
        .unwrap();
        assert!(!unsafe { crate::thurm_is_direct_host(std::ptr::null()) });

        let client = unsafe {
            thurm_direct_connect_host(
                c_name.as_ptr(),
                c_client_name.as_ptr(),
                std::ptr::null(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err_ptr,
            )
        };
        assert!(err_ptr.is_null());
        assert!(!client.is_null());
        assert!(unsafe { crate::thurm_is_direct_host(client) });
        let c_list_panes = CString::new(r#""ListPanes""#).unwrap();
        let legacy_list_ptr =
            unsafe { crate::thurm_request_timeout(client, c_list_panes.as_ptr(), 5000) };
        assert!(!legacy_list_ptr.is_null());
        let legacy_list_json = unsafe { CStr::from_ptr(legacy_list_ptr) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::thurm_string_free(legacy_list_ptr) };
        assert!(
            legacy_list_json.contains(r#""Panes""#)
                && !legacy_list_json.contains("PanesWithIdentity"),
            "legacy thurm_direct_connect_host must keep ListPanes in legacy Panes shape: {legacy_list_json}"
        );
        assert_eq!(
            MANAGER.lock().as_ref().unwrap().direct_hosts["box"].phase,
            DirectHostPhase::Connected
        );
        unsafe { crate::thurm_direct_wake(client) };
        unsafe { crate::thurm_disconnect_and_wait(client, 500) };
        assert_eq!(
            MANAGER.lock().as_ref().unwrap().direct_hosts["box"].phase,
            DirectHostPhase::Offline
        );

        // 3b. Opting into THURM_CONNECT_FLAG_PANE_UID via thurm_direct_connect_host_with_flags
        //     negotiates CAP_PANE_UID; unknown flag bits are rejected cleanly.
        let bad_flag_client = unsafe {
            thurm_direct_connect_host_with_flags(
                c_name.as_ptr(),
                c_client_name.as_ptr(),
                std::ptr::null(),
                1u64 << 63,
                None,
                None,
                std::ptr::null_mut(),
                &mut err_ptr,
            )
        };
        assert!(bad_flag_client.is_null());
        assert!(!err_ptr.is_null());
        let bad_flag_err = unsafe { CStr::from_ptr(err_ptr) }.to_str().unwrap().to_owned();
        unsafe { crate::thurm_string_free(err_ptr) };
        err_ptr = std::ptr::null_mut();
        assert!(bad_flag_err.contains("unknown connect flags"), "{bad_flag_err}");

        let client_uid = unsafe {
            thurm_direct_connect_host_with_flags(
                c_name.as_ptr(),
                c_client_name.as_ptr(),
                std::ptr::null(),
                crate::THURM_CONNECT_FLAG_PANE_UID,
                None,
                None,
                std::ptr::null_mut(),
                &mut err_ptr,
            )
        };
        assert!(err_ptr.is_null());
        assert!(!client_uid.is_null());
        let uid_list_ptr =
            unsafe { crate::thurm_request_timeout(client_uid, c_list_panes.as_ptr(), 5000) };
        assert!(!uid_list_ptr.is_null());
        let uid_list_json = unsafe { CStr::from_ptr(uid_list_ptr) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::thurm_string_free(uid_list_ptr) };
        assert!(
            uid_list_json.contains("PanesWithIdentity"),
            "thurm_direct_connect_host_with_flags(THURM_CONNECT_FLAG_PANE_UID) must return PanesWithIdentity: {uid_list_json}"
        );
        unsafe { crate::thurm_disconnect_and_wait(client_uid, 500) };

        // 4. Early EOF race: `direct_disconnected(cid)` firing after `register_direct_connection(cid)`
        //    and before `mark_direct_connected(cid)` must leave the host Offline (never Connected).
        update_direct_host_state("box", DirectHostPhase::Connecting, None, None, None);
        let early_cid = 7777;
        register_direct_connection("box", early_cid);
        direct_disconnected("box", early_cid);
        assert_eq!(
            MANAGER.lock().as_ref().unwrap().direct_hosts["box"].phase,
            DirectHostPhase::Offline
        );
        mark_direct_connected("box", early_cid);
        assert_eq!(
            MANAGER.lock().as_ref().unwrap().direct_hosts["box"].phase,
            DirectHostPhase::Offline,
            "mark_direct_connected must not overwrite an earlier disconnect for the same connection_id"
        );

        // 5. InvalidConfig / InvalidAddress map to `"invalid_config"` + `NeedsAttention`.
        for err_val in [
            thurm_remote::direct::DirectResolveError::InvalidConfig("bad config".into()),
            thurm_remote::direct::DirectResolveError::InvalidAddress("bad addr".into()),
        ] {
            let (json_str, is_attn) = map_direct_resolve_error(&err_val);
            assert!(is_attn);
            let (kind, _) = direct_error_kind(&json_str);
            assert_eq!(kind, "invalid_config", "{json_str}");
        }

        thurm_remotes_stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_and_handoff_bundle_calls_parse_and_roundtrip_via_ffi() {
        use std::ffi::{CStr, CString};

        struct EnvGuard(&'static str, Option<std::ffi::OsString>);
        impl EnvGuard {
            fn set(key: &'static str, val: &std::path::Path) -> Self {
                let prev = std::env::var_os(key);
                unsafe { std::env::set_var(key, val) };
                Self(key, prev)
            }
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.1 {
                        Some(v) => std::env::set_var(self.0, v),
                        None => std::env::remove_var(self.0),
                    }
                }
            }
        }

        // 1. Parse all 9 new Call variants directly (both minimal and full payloads).
        for s in [
            r#"{"op":"task_trust_project","path":"/repo"}"#,
            r#"{"op":"task_set_trusted","path":"/repo","sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
            r#"{"op":"task_prepare","host":"local","path":"/repo"}"#,
            r#"{"op":"task_prepare","host":"devbox","path":"/repo","branch":"agent/fix","base":"main","backend":"cow","preset":"codex","prompt":"Check auth","compare_group":"arena-1","trust":true,"no_setup":false}"#,
            r#"{"op":"task_set_pane","id":"local/repo/slug","pane":7}"#,
            r#"{"op":"task_set_pane","id":"local/repo/slug","pane":null}"#,
            r#"{"op":"task_list"}"#,
            r#"{"op":"task_diff","id":"local/repo/slug"}"#,
            r#"{"op":"task_merge","id":"local/repo/slug"}"#,
            r#"{"op":"task_merge","id":"local/repo/slug","strategy":"squash","target_branch":"main","force":true}"#,
            r#"{"op":"task_cleanup","id":"local/repo/slug"}"#,
            r#"{"op":"task_cleanup","id":"local/repo/slug","force":true,"run_teardown":false,"defer_on_offline":true}"#,
            r#"{"op":"handoff_bundle_build","input":{"mode":"review","source_agent":"claude","target_agent":"codex","pane_title":"fix","cwd":"/repo","branch":"main","instruction":"Audit","transcript_items":[{"seq":1,"timestamp_ms":null,"kind":{"User":{"text":"Fix bug"}}}],"todo":{"list":{"pane":1},"groups":[{"title":"Work","progress":null,"items":[{"id":1,"text":"Test","status":"active"}]}],"next_id":2,"rev":1,"updated_at_ms":0},"diff":{"root":"/repo","branch":"main","files":[{"path":".env","old_path":null,"status":"untracked","added":1,"removed":0,"patch":"+SECRET=1","binary":false,"truncated":false},{"path":"src/lib.rs","old_path":null,"status":"modified","added":1,"removed":1,"patch":"@@ -1 +1 @@\n-a\n+b","binary":false,"truncated":false}],"truncated":false},"commits":[{"oid":"abcdef123456","short_oid":"abcdef1","summary":"init","author":"Dev","timestamp":1}]}}"#,
        ] {
            serde_json::from_str::<Call>(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        }

        let _serial = REMOTE_CB_TEST_LOCK.lock();
        let dir = std::env::temp_dir().join(format!("thurm-ffi-task-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_dir = dir.join("state");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let _state_guard = EnvGuard::set("THURM_STATE_DIR", &state_dir);

        let ffi_call = |payload: Value| -> Value {
            let c_in = CString::new(payload.to_string()).unwrap();
            let ptr = unsafe { thurm_remote_call(c_in.as_ptr()) };
            assert!(!ptr.is_null());
            let out = unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned();
            unsafe { crate::thurm_string_free(ptr) };
            serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad JSON {out}: {e}"))
        };

        // 2. handoff_bundle_build round-trip through thurm_remote_call.
        let bundle = ffi_call(json!({
            "op": "handoff_bundle_build",
            "input": {
                "mode": "continue",
                "target_agent": "claude",
                "instruction": "Finish tests",
                "diff": {
                    "root": "/repo",
                    "branch": "main",
                    "files": [
                        {
                            "path": ".env.local",
                            "old_path": null,
                            "status": "untracked",
                            "added": 1,
                            "removed": 0,
                            "patch": "+TOKEN=secret",
                            "binary": false,
                            "truncated": false
                        },
                        {
                            "path": "src/main.rs",
                            "old_path": null,
                            "status": "modified",
                            "added": 1,
                            "removed": 0,
                            "patch": "+fn test() {}",
                            "binary": false,
                            "truncated": false
                        }
                    ],
                    "truncated": false
                }
            }
        }));
        assert_eq!(bundle["omitted_secret_files"], 1, "{bundle}");
        assert!(bundle["prompt"].as_str().unwrap().contains("src/main.rs"));
        assert!(!bundle["prompt"].as_str().unwrap().contains("TOKEN=secret"));

        // 3. Full local task lifecycle via thurm_remote_call on a temp git repo.
        let git = |cwd: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.org")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.org")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Tester"]);
        git(&repo, &["config", "user.email", "tester@example.org"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        std::fs::write(repo.join(".thurm.toml"), "[task]\nsetup = [\"touch .setup-ok\"]\n").unwrap();
        git(&repo, &["add", "README.md", ".thurm.toml"]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let trust_info = ffi_call(json!({ "op": "task_trust_project", "path": repo }));
        assert_eq!(trust_info["has_config"], true, "{trust_info}");
        assert_eq!(trust_info["trusted"], false, "{trust_info}");
        let sha = trust_info["sha256"].as_str().unwrap().to_owned();

        let set_trust = ffi_call(json!({
            "op": "task_set_trusted",
            "path": repo,
            "sha256": sha,
        }));
        assert_eq!(set_trust, json!("Ok"));
        let trust_info2 = ffi_call(json!({ "op": "task_trust_project", "path": repo }));
        assert_eq!(trust_info2["trusted"], true);

        let prepared = ffi_call(json!({
            "op": "task_prepare",
            "host": "local",
            "path": repo,
            "branch": "agent/ffi-test",
            "backend": "git-worktree",
            "preset": "codex",
            "prompt": "Solve it",
            "compare_group": "arena-1",
            "trust": false,
            "no_setup": false,
        }));
        let task_id = prepared["id"].as_str().unwrap().to_owned();
        let wt_path = PathBuf::from(prepared["worktree"].as_str().unwrap());
        assert!(wt_path.join(".setup-ok").exists());

        let updated = ffi_call(json!({
            "op": "task_set_pane",
            "id": task_id,
            "pane": 42,
        }));
        assert_eq!(updated["pane"], 42);

        let listed = ffi_call(json!({ "op": "task_list" }));
        assert_eq!(listed.as_array().unwrap().len(), 1);

        std::fs::remove_file(wt_path.join(".setup-ok")).unwrap();
        std::fs::write(wt_path.join("README.md"), "hello\nffi\n").unwrap();
        git(&wt_path, &["commit", "-qam", "ffi change"]);

        let diffed = ffi_call(json!({ "op": "task_diff", "id": task_id }));
        assert_eq!(diffed["ahead"], 1, "{diffed}");
        assert_eq!(diffed["dirty"], false, "{diffed}");

        let merged = ffi_call(json!({
            "op": "task_merge",
            "id": task_id,
            "strategy": "squash",
            "target_branch": null,
            "force": false,
        }));
        assert_eq!(merged["merged"], true, "{merged}");

        let cleaned = ffi_call(json!({
            "op": "task_cleanup",
            "id": task_id,
            "force": true,
            "run_teardown": true,
        }));
        assert!(cleaned.get("error").is_none(), "{cleaned}");
        assert!(ffi_call(json!({ "op": "task_list" })).as_array().unwrap().is_empty());

        // 4. TaskRegistry::remove_by_handoff_id removes linked RemoteHandoff tasks.
        let linked = thurm_remote::task::TaskRecord {
            id: "devbox/r1/s1".into(),
            host: "devbox".into(),
            repo: repo.display().to_string(),
            repo_id: "r1".into(),
            slug: "s1".into(),
            branch: "agent/s1".into(),
            worktree: "/tmp/wt".into(),
            base: "abc".into(),
            wip: false,
            backend: TaskBackendKind::RemoteHandoff,
            preset: None,
            prompt: None,
            pane: Some(9),
            compare_group: None,
            handoff_id: Some("devbox/r1/s1".into()),
            created: 1,
            status: thurm_remote::task::TaskStatus::Active,
            pending_cleanup: false,
        };
        let reg = TaskRegistry::default();
        reg.put(&linked).unwrap();
        assert!(reg.remove_by_handoff_id("devbox/r1/s1").unwrap());
        assert!(reg.list().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_book_adopt_validates_and_never_overwrites_collisions() {
        let _lock = REMOTE_CB_TEST_LOCK.lock();
        struct EnvGuard {
            cfg: Option<std::ffi::OsString>,
            state: Option<std::ffi::OsString>,
            socket: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.cfg {
                        Some(v) => std::env::set_var("THURM_CONFIG_DIR", v),
                        None => std::env::remove_var("THURM_CONFIG_DIR"),
                    }
                    match &self.state {
                        Some(v) => std::env::set_var("THURM_STATE_DIR", v),
                        None => std::env::remove_var("THURM_STATE_DIR"),
                    }
                    match &self.socket {
                        Some(v) => std::env::set_var("THURM_SOCKET", v),
                        None => std::env::remove_var("THURM_SOCKET"),
                    }
                }
            }
        }
        let _env = EnvGuard {
            cfg: std::env::var_os("THURM_CONFIG_DIR"),
            state: std::env::var_os("THURM_STATE_DIR"),
            socket: std::env::var_os("THURM_SOCKET"),
        };
        let dir = std::env::temp_dir().join(format!("thurm-adopt-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg_dir = dir.join("config");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        unsafe {
            std::env::set_var("THURM_CONFIG_DIR", &cfg_dir);
            std::env::set_var("THURM_STATE_DIR", &state_dir);
            std::env::set_var("THURM_SOCKET", state_dir.join("nonexistent.sock"));
        }
        std::fs::write(
            cfg_dir.join("config.toml"),
            r#"
[[remote]]
name = "existing"
host = "me@existing.example"
daemon_id = "daemon-existing"

[[remote]]
name = "lab"
mode = "direct"
host = "me@lab.example"
"#,
        )
        .unwrap();

        let mk_record = |id: &str, name: &str, url: Option<&str>, did: Option<&str>| {
            thurm_proto::SyncedHostRecord {
                id: id.into(),
                name: name.into(),
                daemon_id: did.map(str::to_owned),
                ssh_host: None,
                ssh_target: None,
                ssh_socket: None,
                ssh_port: None,
                ssh_user: None,
                ssh_host_keys: Vec::new(),
                tailnet_url: url.map(str::to_owned),
                plain_urls: Vec::new(),
                icon: None,
                forward_links: false,
                enabled: true,
                rev: 1,
                updated_at_ms: 100,
                writer_id: "iphone".into(),
                deleted: false,
            }
        };

        // Colliding remote name must be rejected cleanly.
        let err = call(Call::HostBookAdopt {
            record: mk_record(
                "r1",
                "existing",
                Some("wss://other.tail1234.ts.net/v1/connect"),
                None,
            ),
        })
        .unwrap_err();
        assert!(err.contains("exists already"), "{err}");

        // Colliding Direct host name must not be overwritten (including case-insensitively).
        let err = call(Call::HostBookAdopt {
            record: mk_record(
                "r2",
                "lab",
                Some("wss://lab.tail1234.ts.net/v1/connect"),
                None,
            ),
        })
        .unwrap_err();
        assert!(err.contains("direct host"), "{err}");

        let err = call(Call::HostBookAdopt {
            record: mk_record(
                "r2-case",
                "Lab",
                Some("wss://lab-upper.tail1234.ts.net/v1/connect"),
                None,
            ),
        })
        .unwrap_err();
        assert!(err.contains("direct host"), "{err}");
        assert!(err.contains("lab"), "{err}");

        let err = call(Call::HostBookAdopt {
            record: mk_record(
                "r2-local",
                "Local",
                Some("wss://local-box.tail1234.ts.net/v1/connect"),
                None,
            ),
        })
        .unwrap_err();
        assert!(err.contains("reserved"), "{err}");

        // Colliding daemon_id under a different name must be rejected.
        let err = call(Call::HostBookAdopt {
            record: mk_record(
                "r3",
                "renamed",
                Some("wss://existing.tail1234.ts.net/v1/connect"),
                Some("daemon-existing"),
            ),
        })
        .unwrap_err();
        assert!(err.contains("existing"), "{err}");

        // Valid new tailnet record is adopted and persisted.
        let res = call(Call::HostBookAdopt {
            record: mk_record(
                "r4",
                "studio",
                Some("wss://studio.tail1234.ts.net/v1/connect"),
                Some("daemon-studio"),
            ),
        })
        .unwrap();
        assert_eq!(res["name"], "studio");
        assert_eq!(res["adopted"], true);
        let _ = thurm_config::take_remote_added("studio");

        let cfg = Config::load().unwrap();
        let studio = cfg.remote("studio").unwrap();
        assert_eq!(
            studio.tailnet.as_deref(),
            Some("wss://studio.tail1234.ts.net/v1/connect")
        );
        assert_eq!(studio.daemon_id.as_deref(), Some("daemon-studio"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn iroh_add_set_pairing_hosts_and_admin_authorization_guards() {
        use std::os::unix::net::UnixListener;

        let _lock = REMOTE_CB_TEST_LOCK.lock();
        struct EnvGuard {
            cfg: Option<std::ffi::OsString>,
            state: Option<std::ffi::OsString>,
            socket: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.cfg {
                        Some(v) => std::env::set_var("THURM_CONFIG_DIR", v),
                        None => std::env::remove_var("THURM_CONFIG_DIR"),
                    }
                    match &self.state {
                        Some(v) => std::env::set_var("THURM_STATE_DIR", v),
                        None => std::env::remove_var("THURM_STATE_DIR"),
                    }
                    match &self.socket {
                        Some(v) => std::env::set_var("THURM_SOCKET", v),
                        None => std::env::remove_var("THURM_SOCKET"),
                    }
                }
            }
        }
        let _env = EnvGuard {
            cfg: std::env::var_os("THURM_CONFIG_DIR"),
            state: std::env::var_os("THURM_STATE_DIR"),
            socket: std::env::var_os("THURM_SOCKET"),
        };

        let dir = std::env::temp_dir().join(format!("thurm-iroh-ffi-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg_dir = dir.join("config");
        let state_dir = dir.join("state");
        let remotes_dir = state_dir.join("remotes");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::create_dir_all(&remotes_dir).unwrap();
        unsafe {
            std::env::set_var("THURM_CONFIG_DIR", &cfg_dir);
            std::env::set_var("THURM_STATE_DIR", &state_dir);
            std::env::set_var("THURM_SOCKET", state_dir.join("nonexistent.sock"));
        }
        std::fs::write(cfg_dir.join("config.toml"), "").unwrap();

        let id_a = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        let id_b = "1b4b2c3d4e5f60718293a4b5c6d7e8f90123456789abcdef0123456789abcdef";
        let phone_id = "2222222222222222222222222222222222222222222222222222222222222222";

        // 1. Add first Iroh host.
        call(Call::AddIroh {
            name: "studio".into(),
            endpoint_id: id_a.into(),
            relay_url: Some("https://relay-a.example.com".into()),
            host: None,
        })
        .unwrap();
        let _ = thurm_config::take_remote_added("studio");

        // 2. Reject adding the same Iroh endpoint under a different name (even with a different relay).
        let err = call(Call::AddIroh {
            name: "studio-dup".into(),
            endpoint_id: id_a.into(),
            relay_url: Some("https://relay-b.example.com".into()),
            host: None,
        })
        .unwrap_err();
        assert!(err.contains("studio"), "{err}");

        // 3. Add a second distinct Iroh host (with an SSH target).
        call(Call::AddIroh {
            name: "devbox".into(),
            endpoint_id: id_b.into(),
            relay_url: None,
            host: Some("me@devbox.example".into()),
        })
        .unwrap();
        let _ = thurm_config::take_remote_added("devbox");

        // 4. Call::Set rejects pointing devbox at studio's Iroh endpoint.
        let err = call(Call::Set {
            name: "devbox".into(),
            key: "iroh".into(),
            value: json!({ "endpoint_id": id_a }),
        })
        .unwrap_err();
        assert!(err.contains("studio"), "{err}");

        // 5. Call::Set allows updating relay_url for the SAME host's endpoint_id.
        call(Call::Set {
            name: "devbox".into(),
            key: "iroh".into(),
            value: json!({
                "endpoint_id": id_b,
                "relay_url": "https://relay-devbox.example.com"
            }),
        })
        .unwrap();
        let cfg = Config::load().unwrap();
        assert_eq!(
            cfg.remote("devbox")
                .unwrap()
                .iroh
                .as_ref()
                .and_then(|i| i.relay_url.as_deref()),
            Some("https://relay-devbox.example.com")
        );

        // 6. Call::Set rejects adding Iroh to a tailnet remote and leaves its config intact.
        let ts_toml = thurm_config::with_remote_added(
            &std::fs::read_to_string(cfg_dir.join("config.toml")).unwrap(),
            &thurm_config::RemoteConfig {
                name: "tsbox".into(),
                tailnet: Some("tsbox.tail1234.ts.net".into()),
                ..Default::default()
            },
        )
        .unwrap();
        std::fs::write(cfg_dir.join("config.toml"), &ts_toml).unwrap();
        let err = call(Call::Set {
            name: "tsbox".into(),
            key: "iroh".into(),
            value: json!({ "endpoint_id": phone_id }),
        })
        .unwrap_err();
        assert!(err.contains("cannot combine tailnet and iroh"), "{err}");
        let cfg_after = Config::load().unwrap();
        assert!(cfg_after.remote("tsbox").unwrap().iroh.is_none());

        // 7. PairingHosts does NOT block on a stalled remote socket and reports can_manage_iroh.
        let stalled_sock = remotes_dir.join("studio.sock");
        let _stalled_listener = UnixListener::bind(&stalled_sock).unwrap();
        let started = std::time::Instant::now();
        let hosts = call(Call::PairingHosts).unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "PairingHosts blocked on stalled socket: {elapsed:?}"
        );
        let arr = hosts.as_array().unwrap();
        let studio_entry = arr.iter().find(|v| v["name"] == "studio").unwrap();
        assert_eq!(studio_entry["can_manage_iroh"], false);
        assert_eq!(studio_entry["iroh"]["endpoint_id"], id_a);
        let devbox_entry = arr.iter().find(|v| v["name"] == "devbox").unwrap();
        assert_eq!(devbox_entry["can_manage_iroh"], true);
        assert_eq!(devbox_entry["iroh"]["endpoint_id"], id_b);

        // 8. AuthorizeIrohPeer fails closed with manual instructions on Iroh-only remote without SSH.
        let err = call(Call::AuthorizeIrohPeer {
            name: "studio".into(),
            device: "iPhone".into(),
            endpoint_id: phone_id.into(),
            expected_daemon_endpoint_id: Some(id_a.into()),
        })
        .unwrap_err();
        assert!(err.contains("thurm iroh authorize"), "{err}");

        // 9. AuthorizeIrohPeer fails closed when expected_daemon_endpoint_id mismatches configured iroh.
        let err = call(Call::AuthorizeIrohPeer {
            name: "devbox".into(),
            device: "iPhone".into(),
            endpoint_id: phone_id.into(),
            expected_daemon_endpoint_id: Some(id_a.into()),
        })
        .unwrap_err();
        assert!(err.contains("mismatch"), "{err}");

        // 10. RemoteIrohStatus fails closed on Iroh-only remote without SSH management route.
        let err = call(Call::RemoteIrohStatus {
            name: "studio".into(),
            expected_daemon_id: None,
            expected_daemon_endpoint_id: Some(id_a.into()),
        })
        .unwrap_err();
        assert!(err.contains("no SSH management route"), "{err}");

        // 11. RevokeRemotePhone fails closed when expected_daemon_id or expected_remote_socket is
        //     missing/blank.
        let err = call(Call::RevokeRemotePhone {
            name: "devbox".into(),
            device: "iPhone".into(),
            expected_daemon_id: None,
            expected_daemon_endpoint_id: Some(id_b.into()),
            expected_journal_host_key: None,
            expected_remote_socket: Some("/run/user/1000/thurm.sock".into()),
        })
        .unwrap_err();
        assert!(err.contains("expected_daemon_id is required"), "{err}");

        let err = call(Call::RevokeRemotePhone {
            name: "devbox".into(),
            device: "iPhone".into(),
            expected_daemon_id: Some("   ".into()),
            expected_daemon_endpoint_id: Some(id_b.into()),
            expected_journal_host_key: None,
            expected_remote_socket: Some("/run/user/1000/thurm.sock".into()),
        })
        .unwrap_err();
        assert!(err.contains("expected_daemon_id is required"), "{err}");

        let err = call(Call::RevokeRemotePhone {
            name: "devbox".into(),
            device: "iPhone".into(),
            expected_daemon_id: Some("daemon-1".into()),
            expected_daemon_endpoint_id: Some(id_b.into()),
            expected_journal_host_key: None,
            expected_remote_socket: None,
        })
        .unwrap_err();
        assert!(err.contains("expected_remote_socket is required"), "{err}");

        let err = call(Call::RevokeRemotePhone {
            name: "devbox".into(),
            device: "iPhone".into(),
            expected_daemon_id: Some("daemon-1".into()),
            expected_daemon_endpoint_id: Some(id_b.into()),
            expected_journal_host_key: None,
            expected_remote_socket: Some("   ".into()),
        })
        .unwrap_err();
        assert!(err.contains("expected_remote_socket is required"), "{err}");

        // 12. RemoteDaemonIdentity fails closed on Iroh-only remote without SSH management route.
        let err = call(Call::RemoteDaemonIdentity {
            name: "studio".into(),
        })
        .unwrap_err();
        assert!(err.contains("no SSH management route"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pairing_hosts_wireguard_management_key_uses_resolved_profile_for_inline_whitespace_and_config_file()
    {
        use std::os::unix::fs::PermissionsExt;

        let _lock = REMOTE_CB_TEST_LOCK.lock();
        struct EnvGuard {
            cfg: Option<std::ffi::OsString>,
            state: Option<std::ffi::OsString>,
            socket: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.cfg {
                        Some(v) => std::env::set_var("THURM_CONFIG_DIR", v),
                        None => std::env::remove_var("THURM_CONFIG_DIR"),
                    }
                    match &self.state {
                        Some(v) => std::env::set_var("THURM_STATE_DIR", v),
                        None => std::env::remove_var("THURM_STATE_DIR"),
                    }
                    match &self.socket {
                        Some(v) => std::env::set_var("THURM_SOCKET", v),
                        None => std::env::remove_var("THURM_SOCKET"),
                    }
                }
            }
        }
        let _env = EnvGuard {
            cfg: std::env::var_os("THURM_CONFIG_DIR"),
            state: std::env::var_os("THURM_STATE_DIR"),
            socket: std::env::var_os("THURM_SOCKET"),
        };

        let dir = std::env::temp_dir().join(format!(
            "thurm-wg-mkey-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg_dir = dir.join("config");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        unsafe {
            std::env::set_var("THURM_CONFIG_DIR", &cfg_dir);
            std::env::set_var("THURM_STATE_DIR", &state_dir);
            std::env::set_var("THURM_SOCKET", state_dir.join("nonexistent.sock"));
        }

        let client_sk = thurm_wg::PublicKey::from_bytes([7u8; 32])
            .unwrap()
            .to_base64();
        let server_pk_inline = thurm_wg::SecretKey::from_bytes([9u8; 32])
            .unwrap()
            .public_key()
            .to_base64();
        let server_pk_file = thurm_wg::SecretKey::from_bytes([11u8; 32])
            .unwrap()
            .public_key()
            .to_base64();

        let wg_conf_path = dir.join("home.conf");
        std::fs::write(
            &wg_conf_path,
            format!(
                "[Interface]\n\
                 PrivateKey = {client_sk}\n\
                 Address = 10.66.66.2/32\n\n\
                 [Peer]\n\
                 PublicKey =   {server_pk_file}  \n\
                 Endpoint = 203.0.113.10:51820\n\
                 AllowedIPs = 10.66.66.0/24\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wg_conf_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let toml = format!(
            "[wireguard.inline-ws]\n\
             private_key = \"{client_sk}\"\n\
             server_public_key = \"  {server_pk_inline}  \"\n\
             endpoint = \"203.0.113.9:51820\"\n\
             address = \"10.66.66.2/32\"\n\n\
             [wireguard.file-backed]\n\
             config_file = \"{}\"\n\n\
             [[remote]]\n\
             name = \"wg-inline\"\n\
             host = \"me@10.66.66.1\"\n\
             wireguard = \"inline-ws\"\n\n\
             [[remote]]\n\
             name = \"wg-file\"\n\
             host = \"me@10.66.66.3\"\n\
             wireguard = \"file-backed\"\n",
            wg_conf_path.display()
        );
        std::fs::write(cfg_dir.join("config.toml"), toml).unwrap();

        let cfg = Config::load().unwrap();
        let hosts = call(Call::PairingHosts).unwrap();
        let arr = hosts.as_array().unwrap();

        // 1. Inline profile with surrounding whitespace normalizes to resolved canonical base64.
        let inline_entry = arr.iter().find(|v| v["name"] == "wg-inline").unwrap();
        let inline_ssh = thurm_remote::ssh_for(cfg.remote("wg-inline").unwrap()).unwrap();
        let expected_inline_key = pairing::journal_host_key_for_wireguard(
            "wg-inline",
            &inline_ssh,
            "inline-ws",
            &server_pk_inline,
        )
        .unwrap();
        assert_eq!(
            inline_entry["management_key"].as_str(),
            Some(expected_inline_key.as_str())
        );

        // 2. config_file-backed profile (no inline server_public_key) resolves PublicKey from file.
        let file_entry = arr.iter().find(|v| v["name"] == "wg-file").unwrap();
        let file_ssh = thurm_remote::ssh_for(cfg.remote("wg-file").unwrap()).unwrap();
        let expected_file_key = pairing::journal_host_key_for_wireguard(
            "wg-file",
            &file_ssh,
            "file-backed",
            &server_pk_file,
        )
        .unwrap();
        assert_eq!(
            file_entry["management_key"].as_str(),
            Some(expected_file_key.as_str())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
