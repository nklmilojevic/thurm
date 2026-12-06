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
use thurm_remote::add;
use thurm_remote::doctor;
use thurm_remote::forward::{self, Forwards};
use thurm_remote::handoff::{self, Registry, SshHost};
use thurm_remote::install::{self, Method};
use thurm_remote::tunnel::Supervisor;
use thurm_remote::{RemoteExec, Ssh, SshError, pairing, policy};

use crate::{Ctx, into_c, opt_str, thurm_remote_status_cb};

struct ManagedSupervisor {
    supervisor: Supervisor,
    stopped: Arc<AtomicBool>,
}

struct Manager {
    supervisors: HashMap<String, ManagedSupervisor>,
    cb_gen: u64,
    /// Where each `[[remote]]` pointed at the last sync.
    destinations: HashMap<String, Destination>,
}

/// Where a `[[remote]]` reaches its daemon: its ssh target, socket, tailnet address, and
/// WireGuard profile configuration. A host whose destination changes under the same name is another
/// machine to its forwards.
type Destination = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<thurm_config::WireGuardConfig>,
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
    )
}

/// The hosts of `cfg` that point elsewhere than they did in `before`.
fn moved(before: &HashMap<String, Destination>, cfg: &Config) -> Vec<String> {
    cfg.remote
        .iter()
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
/// opened for) or the one it was last opened for, rewritten to it; else its root over http.
fn forward_json(fw: &forward::Forward, url: Option<&str>) -> Value {
    let url = url
        .or(fw.link.as_deref())
        .and_then(|u| forward::rewrite(u, fw.local))
        .unwrap_or_else(|| format!("http://localhost:{}/", fw.local));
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
    // not start reaching the new one.
    for name in moved(destinations, cfg) {
        f.host_moved(&name);
    }
    *destinations = cfg
        .remote
        .iter()
        .map(|r| (r.name.clone(), destination(r, cfg)))
        .collect();
    let enabled: Vec<&str> = cfg
        .remote
        .iter()
        .filter(|r| r.enabled)
        .map(|r| r.name.as_str())
        .collect();
    f.retain_hosts(&enabled);
}

struct SyncResult {
    removed: Vec<ManagedSupervisor>,
    retain_wg: Option<Vec<String>>,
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
    let wanted: HashMap<String, thurm_config::RemoteConfig> = cfg
        .remote
        .iter()
        .map(|r| (r.name.clone(), r.clone()))
        .collect();
    let gone: Vec<String> = m
        .supervisors
        .keys()
        .filter(|name| !wanted.contains_key(*name))
        .cloned()
        .collect();
    let removed: Vec<ManagedSupervisor> = gone
        .iter()
        .filter_map(|n| m.supervisors.remove(n))
        .collect();
    for s in &removed {
        s.stopped.store(true, Ordering::Release);
    }
    let ssh_agent = thurm_remote::SshAgentConfig {
        agent: cfg.ssh_agent,
        custom_socket: cfg.ssh_agent_socket.clone(),
    };
    for (name, r) in wanted {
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
    }
}

fn finish_sync(result: SyncResult) {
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
    if let Some(m) = &taken {
        for s in m.supervisors.values() {
            s.stopped.store(true, Ordering::Release);
        }
    }
    *FORWARD_CB.write() = None;
    drop(taken);
    clear_terminal_bridges();
    thurm_remote::wireguard::WgPool::shared().clear();
}

/// Retry `name` (NULL: every host) now. With `restart`, check a connected tunnel and replace
/// it when it no longer answers (after wake from sleep or a network change).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_remote_kick(name: *const c_char, restart: bool) {
    let name = unsafe { opt_str(name) };
    if let Some(m) = MANAGER.lock().as_ref() {
        for (n, s) in &m.supervisors {
            if name.is_none_or(|x| x == n) {
                s.supervisor.kick(restart);
            }
        }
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
    /// Every enabled `[[remote]]` as the iOS pairing code describes it, or why it can't be in it.
    PairingHosts,
    /// Puts the iOS device key line `key` (`ecdsa-sha2-nistp256 … thurm-ios:<device>`) in
    /// `name`'s authorized_keys.
    AuthorizeDevice {
        name: String,
        key: String,
    },
    RevokeDevice {
        name: String,
        device: String,
    },
    /// The devices with a key on `name`.
    PairedDevices {
        name: String,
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
        /// The local port to listen on; else the remote port's number when free.
        #[serde(default)]
        local: Option<u16>,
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
        ports: Vec<thurm_proto::PortEntry>,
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
    thurm_remote::wireguard::ssh_endpoint_for_config(&cfg, name)
}

fn ssh_for_terminal(name: &str) -> Result<thurm_remote::wireguard::SshEndpoint, String> {
    let cfg = Config::load().map_err(|e| e.to_string())?;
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
                add::check_edit(&name, &candidate, &cfg.remote).map_err(|e| e.to_string())?;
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
        Call::PairingHosts => {
            thurm_remote::ssh::prepare_dir().map_err(|e| e.to_string())?;
            let cfg = Config::load().map_err(|e| e.to_string())?;
            let entries: Vec<_> = cfg
                .remote
                .iter()
                .filter(|r| r.enabled)
                .map(|r| match thurm_remote::ssh_for(r) {
                    Ok(ssh) => pairing::host_entry(r, &ssh),
                    // The phone reaches it over the tailnet, as this Mac does.
                    Err(_) if r.ssh_target().is_none() => pairing::HostEntry {
                        name: r.name.clone(),
                        error: Some(format!(
                            "{} is reached over the tailnet only: the iPhone connects to it there",
                            r.name
                        )),
                        ..Default::default()
                    },
                    Err(e) => pairing::HostEntry {
                        name: r.name.clone(),
                        error: Some(e),
                        ..Default::default()
                    },
                })
                .collect();
            json!(entries)
        }
        Call::AuthorizeDevice { name, key } => {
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
                || pairing::connect_remote_daemon(&ep.ssh, &name, ep.remote.socket.as_deref()),
            ) {
                Ok(replaced) => json!({ "device": key.device, "replaced": replaced }),
                Err(e @ pairing::PairingError::CleanupPending(_)) => json!({
                    "device": key.device, "replaced": false, "warning": e.to_string(),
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
        Call::RevokeDevice { name, device } => {
            let ep = ssh_for(&name)?;
            pairing::revoke(&ep.ssh, &device).map_err(|e| e.to_string())?;
            json!("Ok")
        }
        Call::PairedDevices { name } => {
            let ep = ssh_for(&name)?;
            json!(pairing::devices(&ep.ssh).map_err(|e| e.to_string())?)
        }
        Call::ForwardOpen {
            host,
            port,
            url,
            local,
        } => {
            let f = forwards();
            // Before reading where the host is: if it is pointed elsewhere from here on, this
            // open (checked against the old destination) is refused rather than attached to the
            // new one.
            let since = f.epoch(&host);
            let cfg = Config::load().map_err(|e| e.to_string())?;
            let port = forward_port(&cfg, &host, port, url.as_deref())?;
            f.check(&host)?;
            // With its link from the start: the change it reports lists the URL it opens at.
            let (fw, new) = f.open_since(&host, port, local, url.as_deref(), since)?;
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
        _ => Err(format!("{key} can't be set to {value}")),
    }
}

/// The destination that setting `key` to `value` gives a `[[remote]]`, to check that no other
/// saved host has it: an ssh target or a tailnet address.
fn destination_candidate(key: &str, value: &serde_json::Value) -> Option<add::Candidate> {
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
        daemon_id: host.info.as_ref().and_then(|i| i.daemon_id.clone()),
    };
    add::check_new(name, &candidate, &cfg.remote)?;
    save_added(&thurm_config::RemoteConfig {
        name: name.to_owned(),
        host: target.to_owned(),
        socket: None,
        enabled: true,
        clipboard_read: thurm_config::ClipboardRead::Ask,
        tailnet: None,
        forward_links: true,
        daemon_id: candidate.daemon_id,
        icon: None,
        wireguard: wireguard.map(str::to_owned),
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
        socket: None,
        enabled: true,
        clipboard_read: thurm_config::ClipboardRead::Ask,
        tailnet: Some(checked.url.clone()),
        forward_links: true,
        daemon_id: candidate.daemon_id.clone(),
        icon: None,
        wireguard: None,
    })?;
    Ok(json!({ "name": name, "tailnet": checked }))
}

/// One remote operation: `json` is {"op": "...", ...} (see `Call`); answers the result as
/// JSON or {"error": "..."}. Operations that talk to a host block (ssh); call them off the
/// main thread. Free the result.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_remote_call(json: *const c_char) -> *mut c_char {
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
    thurm_config::validate_wireguard_name(name)?;
    let trimmed_path = conf_path.trim();
    if trimmed_path.is_empty() {
        return Err("WireGuard .conf path cannot be empty".into());
    }
    if trimmed_path.contains('\0') {
        return Err("WireGuard .conf path must not contain NUL bytes".into());
    }

    let profile = if reference_file {
        let contents = thurm_remote::wireguard::read_secret_file(
            trimmed_path,
            thurm_wg::config::MAX_CONF_BYTES,
        )?;
        thurm_wg::WgConfig::from_wg_quick(&contents).map_err(|e| format!("wireguard: {e}"))?;
        let _ = thurm_config::parse_wg_quick_conf(&contents)?;
        thurm_config::WireGuardConfig {
            config_file: Some(trimmed_path.to_owned()),
            ..Default::default()
        }
    } else {
        let contents = thurm_remote::wireguard::read_conf_file_for_import(trimmed_path)?;
        thurm_wg::WgConfig::from_wg_quick(&contents).map_err(|e| format!("wireguard: {e}"))?;
        thurm_config::parse_wg_quick_conf(&contents)?
    };

    thurm_config::upsert_wireguard_profile_with_validator(
        &thurm_config::config_path(),
        name,
        &profile,
        false,
        |resolved| thurm_remote::wireguard::resolve_wg_config(name, resolved).map(|_| ()),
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
            r#"{"op":"authorize_device","name":"pi","key":"ecdsa-sha2-nistp256 AAAA thurm-ios:iPhone"}"#,
            r#"{"op":"revoke_device","name":"pi","device":"iPhone"}"#,
            r#"{"op":"paired_devices","name":"pi"}"#,
            r#"{"op":"local_probe"}"#,
            r#"{"op":"forward_open","host":"pi","port":5173}"#,
            r#"{"op":"forward_open","host":"pi","url":"http://localhost:5173/","local":5174}"#,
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
        let v = call(Call::Link {
            host: Some("devbox".into()),
            url: "file:///etc/hosts".into(),
        })
        .unwrap();
        assert_eq!(v, json!({"action": "copy_path", "path": "/etc/hosts"}));
        let v = call(Call::ClipboardRead { host: None }).unwrap();
        assert_eq!(v, json!("allow"));
        // A bad key is refused before looking for the host.
        let e = call(Call::AuthorizeDevice {
            name: "nowhere".into(),
            key: "ssh-ed25519 AAAA thurm-ios:iPhone".into(),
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
            socket: None,
            // Turned off: its supervisor makes no connection.
            enabled: false,
            clipboard_read: Default::default(),
            tailnet: None,
            forward_links: true,
            daemon_id: None,
            icon: None,
            wireguard: None,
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
            socket: None,
            enabled: false,
            clipboard_read: Default::default(),
            tailnet: None,
            forward_links: true,
            daemon_id: None,
            icon: None,
            wireguard: None,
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
}
