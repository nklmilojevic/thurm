//! Serving over Tailscale (see `thurm_proto::tailnet`): runs the `thurm-tailnet` helper, tells it
//! what to serve, and keeps its status.
//!
//! The helper is a child process talking JSON lines over an inherited socket (fd 3). It never
//! outlives the daemon (it stops when that socket closes) and survives an in-place upgrade: the
//! socket and its pid ride along in the handoff.
//!
//! The helper also serves a dial socket (`thurm_config::tailnet_dial_socket_path`): this
//! machine's processes reach other Thurm hosts through the embedded node there, without the
//! node's key leaving the helper.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Sender, bounded};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thurm_config::TailscaleConfig;
use thurm_proto::TailscaleStatus;
use thurm_proto::tailnet::{TailscaleState, valid_hostname, valid_tag};

/// How long a request to the helper may take (a sign-out reaches the coordination server).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(35);
/// The longest wait before restarting a helper that keeps exiting.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// How long a replaced helper gets to stop on its own before it is killed.
const RETIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// What the helper should serve.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
struct NodeWant {
    enabled: bool,
    hostname: String,
    allow_tailnet_members: bool,
    advertise_tags: Vec<String>,
    auth_key: String,
    /// Serve the browser client on the node's HTTPS address.
    web: bool,
    /// Explicit relay/discovery origins permitted in browser CSP `connect-src` for `#iroh=`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    iroh_connect_origins: Vec<String>,
    /// The coordination server to sign in to; empty is Tailscale's.
    control_url: String,
    /// The plain listener's address while HTTPS is off; empty is off.
    plain_listen: String,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
struct HostWant {
    listen: String,
    allow_identified: bool,
    serve: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Want {
    node: NodeWant,
    host: HostWant,
}

impl Want {
    fn any(&self) -> bool {
        self.node.enabled || !self.host.listen.is_empty() || self.host.serve
    }

    fn from_config(cfg: &TailscaleConfig) -> Want {
        let auth_key = if cfg.enabled && !cfg.auth_key_file.is_empty() {
            match std::fs::read_to_string(&cfg.auth_key_file) {
                Ok(k) => k.trim().to_owned(),
                Err(e) => {
                    log::warn!("tailscale: reading the auth key file: {e}");
                    String::new()
                }
            }
        } else {
            String::new()
        };
        Want {
            node: NodeWant {
                enabled: cfg.enabled,
                hostname: cfg.hostname.clone(),
                allow_tailnet_members: cfg.allow_tailnet_members,
                advertise_tags: cfg.advertise_tags.clone(),
                auth_key,
                web: cfg.web,
                iroh_connect_origins: cfg.web_iroh_connect_origins.clone(),
                control_url: cfg.control_url.clone(),
                plain_listen: cfg.plain_listen.clone(),
            },
            host: HostWant {
                listen: cfg.host_listen.clone(),
                allow_identified: cfg.host_allow_identified,
                serve: cfg.serve_socket,
            },
        }
    }
}

#[derive(Deserialize)]
struct Reply {
    id: Option<u64>,
    error: Option<String>,
    status: Option<TailscaleStatus>,
    /// Where the helper dials out; a helper from before dialing out never says.
    #[serde(default)]
    dial_socket: Option<String>,
    /// The sha256 of the helper's executable when it started; older helpers never say.
    #[serde(default)]
    build: Option<String>,
}

type Answer = Result<TailscaleStatus, String>;

enum HelperChild {
    Spawned(std::process::Child),
    Adopted(i32),
    Reaped,
}

/// Coordinates reaping a helper child process between `read()` and `retire()` under a single
/// mutex owner so neither thread can double-reap or signal a recycled PID.
struct ChildReaper {
    state: Mutex<HelperChild>,
}

impl ChildReaper {
    fn spawned(child: std::process::Child) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(HelperChild::Spawned(child)),
        })
    }

    fn adopted(pid: i32) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(HelperChild::Adopted(pid)),
        })
    }

    fn try_reap(&self) -> bool {
        let mut guard = self.state.lock();
        match &mut *guard {
            HelperChild::Reaped => true,
            HelperChild::Spawned(child) => match child.try_wait() {
                Ok(Some(_)) => {
                    *guard = HelperChild::Reaped;
                    true
                }
                Ok(None) => false,
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                    *guard = HelperChild::Reaped;
                    true
                }
                Err(_) => false,
            },
            HelperChild::Adopted(pid) => {
                let pid = *pid;
                if pid <= 0 {
                    *guard = HelperChild::Reaped;
                    return true;
                }
                let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
                if r == pid
                    || (r < 0
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD))
                {
                    *guard = HelperChild::Reaped;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn kill_and_reap(&self) {
        let mut guard = self.state.lock();
        match &mut *guard {
            HelperChild::Reaped => {}
            HelperChild::Spawned(child) => {
                if !matches!(child.try_wait(), Ok(Some(_))) {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                *guard = HelperChild::Reaped;
            }
            HelperChild::Adopted(pid) => {
                let pid = *pid;
                if pid > 0 {
                    let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
                    let already_gone = r == pid
                        || (r < 0
                            && std::io::Error::last_os_error().raw_os_error()
                                == Some(libc::ECHILD));
                    if !already_gone {
                        unsafe {
                            libc::kill(pid, libc::SIGKILL);
                            loop {
                                let w = libc::waitpid(pid, std::ptr::null_mut(), 0);
                                if w >= 0
                                    || std::io::Error::last_os_error().raw_os_error()
                                        != Some(libc::EINTR)
                                {
                                    break;
                                }
                            }
                        }
                    }
                }
                *guard = HelperChild::Reaped;
            }
        }
    }
}

struct Helper {
    /// Our end of the control socket.
    ctl: UnixStream,
    pid: i32,
    reaper: Arc<ChildReaper>,
    /// Tells this helper's reader apart from a later one's.
    generation: u64,
}

#[derive(Default)]
struct Inner {
    want: Want,
    /// The `[tailscale]` section last applied, so a reload that leaves it alone keeps what
    /// requests turned on or off since.
    config: Option<TailscaleConfig>,
    helper: Option<Helper>,
    pending: HashMap<u64, Sender<Answer>>,
    /// The running helper's dial socket, as its last message said.
    dial_socket: Option<String>,
    /// The running helper's build, as its last message said.
    build: Option<String>,
    generation: u64,
    failures: u32,
    shares: Vec<String>,
}

pub struct Tailnet {
    /// The daemon's socket, which the helper connects tailnet callers to.
    socket: PathBuf,
    /// The embedded node's state.
    state_dir: PathBuf,
    inner: Mutex<Inner>,
    /// Held through each change of what is served, until the helper has answered it: changes
    /// take effect in the order they were made (the helper runs commands in order too).
    ops: Mutex<()>,
    status: Mutex<TailscaleStatus>,
    on_change: OnceLock<Arc<dyn Fn(TailscaleStatus) + Send + Sync>>,
    next_id: AtomicU64,
}

impl Tailnet {
    pub fn new(socket: PathBuf, state_dir: PathBuf) -> Arc<Tailnet> {
        Arc::new(Tailnet {
            socket,
            state_dir,
            inner: Mutex::new(Inner::default()),
            ops: Mutex::new(()),
            status: Mutex::new(TailscaleStatus::default()),
            on_change: OnceLock::new(),
            // Request ids start at the clock, so the ids of an image that adopted a helper never
            // meet late answers to the image it replaced.
            next_id: AtomicU64::new(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(1, |d| d.as_nanos() as u64),
            ),
        })
    }

    /// Called with every status change.
    pub fn on_change(&self, f: impl Fn(TailscaleStatus) + Send + Sync + 'static) {
        let _ = self.on_change.set(Arc::new(f));
    }

    pub fn status(&self) -> TailscaleStatus {
        self.status.lock().clone()
    }

    /// Applies the config's `[tailscale]` section when it changed since the last call.
    pub fn configure(self: &Arc<Self>, cfg: &TailscaleConfig) {
        {
            let mut inner = self.inner.lock();
            if inner.config.as_ref() == Some(cfg) {
                return;
            }
            inner.config = Some(cfg.clone());
            inner.want = Want::from_config(cfg);
        }
        let this = self.clone();
        // Off the caller's thread: starting the helper and the node takes a moment.
        if let Err(e) = std::thread::Builder::new()
            .name("tailnet-config".into())
            .spawn(move || {
                let _ops = this.ops.lock();
                if let Err(e) = this.apply() {
                    log::warn!("tailscale: {e}");
                }
            })
        {
            log::warn!("tailscale: spawning config thread: {e}");
        }
    }

    /// Serve as the embedded node (`Request::TailscaleEnable`).
    pub fn enable(
        self: &Arc<Self>,
        hostname: Option<String>,
        allow_tailnet_members: bool,
        advertise_tags: Vec<String>,
        auth_key: Option<String>,
    ) -> Answer {
        if let Some(h) = &hostname
            && !valid_hostname(h)
        {
            return Err(format!(
                "invalid tailnet hostname {h:?}: one DNS label of 1 to 63 letters, digits or hyphens"
            ));
        }
        if let Some(t) = advertise_tags.iter().find(|t| !valid_tag(t)) {
            return Err(format!("invalid tag {t:?}: tags look like tag:name"));
        }
        if !advertise_tags.is_empty() && !allow_tailnet_members {
            return Err(
                "tailscale: advertising tags gives this node a machine identity with no \
                        owner, so owner-only access would admit nobody. Allow tailnet members \
                        or drop the tags."
                    .into(),
            );
        }
        let _ops = self.ops.lock();
        // A node enrolled with tags keeps them: it has no owner, whatever this asks for.
        let tags = self.status().tags;
        if !allow_tailnet_members && !tags.is_empty() {
            return Err(format!(
                "this node is tagged ({}), so it has no owner and owner-only access would admit \
                 nobody. Allow tailnet members, or sign out and enroll without tags.",
                tags.join(", ")
            ));
        }
        let before = {
            let mut inner = self.inner.lock();
            let before = inner.want.node.clone();
            let node = &mut inner.want.node;
            node.enabled = true;
            if let Some(h) = hostname {
                node.hostname = h;
            }
            node.allow_tailnet_members = allow_tailnet_members;
            node.advertise_tags = advertise_tags;
            if let Some(k) = auth_key {
                node.auth_key = k;
            }
            before
        };
        // Refused: what is served stays as it was.
        self.apply()
            .inspect_err(|_| self.inner.lock().want.node = before)
    }

    /// Stop serving as the embedded node; it stays signed in (`Request::TailscaleDisable`).
    pub fn disable(self: &Arc<Self>) -> Answer {
        let _ops = self.ops.lock();
        let before = {
            let mut inner = self.inner.lock();
            let before = inner.want.node.enabled;
            inner.want.node.enabled = false;
            before
        };
        self.apply()
            .inspect_err(|_| self.inner.lock().want.node.enabled = before)
    }

    /// Ask for a sign-in link (`Request::TailscaleLogin`).
    pub fn login(self: &Arc<Self>) -> Answer {
        let _ops = self.ops.lock();
        if !self.inner.lock().want.node.enabled {
            return Err("enable Tailscale before requesting a sign-in link".into());
        }
        self.request(serde_json::json!({"cmd": "login"}))
    }

    /// Sign out and forget the node (`Request::TailscaleLogout`). A node that is off is started,
    /// without serving, to sign it out; nothing is reported done that wasn't.
    pub fn logout(self: &Arc<Self>) -> Answer {
        let _ops = self.ops.lock();
        if self.inner.lock().helper.is_none() {
            self.spawn()?;
        }
        let status = self.request(serde_json::json!({"cmd": "logout"}))?;
        // Signed out: the node is off until enabled (and signed in) again.
        let mut inner = self.inner.lock();
        inner.want.node.enabled = false;
        inner.want.node.auth_key.clear();
        Ok(status)
    }

    /// Rename the node without signing in again (`Request::TailscaleRename`).
    pub fn rename(self: &Arc<Self>, hostname: String) -> Answer {
        if !valid_hostname(&hostname) {
            return Err(format!(
                "invalid tailnet hostname {hostname:?}: one DNS label of 1 to 63 letters, digits or hyphens"
            ));
        }
        let _ops = self.ops.lock();
        let before = {
            let mut inner = self.inner.lock();
            let before = inner.want.node.hostname.clone();
            inner.want.node.hostname = hostname.clone();
            before
        };
        if self.inner.lock().helper.is_none() {
            let mut status = self.status.lock();
            status.hostname = hostname;
            return Ok(status.clone());
        }
        self.request(serde_json::json!({"cmd": "rename", "hostname": hostname}))
            .inspect_err(|_| self.inner.lock().want.node.hostname = before)
    }

    /// Whether `pid` is the currently active `thurm-tailnet` helper process.
    pub fn is_helper_pid(&self, pid: u32) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        pid > 0
            && self
                .inner
                .lock()
                .helper
                .as_ref()
                .is_some_and(|h| h.pid == pid)
    }

    #[cfg(test)]
    pub(crate) fn set_test_helper_pid(&self, pid: i32) {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let mut inner = self.inner.lock();
        inner.generation += 1;
        let generation = inner.generation;
        inner.helper = Some(Helper {
            ctl: ours,
            pid,
            reaper: ChildReaper::adopted(0),
            generation,
        });
    }

    /// The helper's pid and control socket, to carry through an in-place upgrade (cleared of
    /// `FD_CLOEXEC` by the caller).
    pub fn handoff(&self) -> Option<(i32, RawFd)> {
        let inner = self.inner.lock();
        inner.helper.as_ref().map(|h| (h.pid, h.ctl.as_raw_fd()))
    }

    /// Takes over the helper of the image we replaced. One older than the installed helper (the
    /// update that replaced us replaced its executable too) is swapped for the installed one,
    /// so an update reaches the helper as well.
    pub fn adopt(self: &Arc<Self>, pid: i32, fd: RawFd) {
        let ctl = unsafe { UnixStream::from_raw_fd(fd) };
        let _ = crate::pty::set_cloexec(fd, true);
        log::info!("tailscale: adopted helper {pid}");
        let reaper = ChildReaper::adopted(pid);
        if let Err(e) = self.attach(ctl, pid, reaper) {
            log::warn!("tailscale: failed to attach adopted helper {pid}: {e}");
            return;
        }
        self.push_current_shares();
        // Its status before clients reconnect. A helper that fails to answer is replaced below
        // all the same: it said no build.
        if let Err(e) = self.request(serde_json::json!({"cmd": "status"})) {
            log::warn!("tailscale: adopted helper {pid}: {e}");
        }
        let this = self.clone();
        // Off the caller's thread: hashing the helper and replacing it take a moment.
        if let Err(e) = std::thread::Builder::new()
            .name("tailnet-adopt".into())
            .spawn(move || {
                let _ops = this.ops.lock();
                let installed = match Self::helper_path().and_then(|p| {
                    file_build(&p).map_err(|e| format!("reading {}: {e}", p.display()))
                }) {
                    Ok(b) => b,
                    Err(e) => {
                        log::warn!("tailscale: keeping helper {pid}: {e}");
                        return;
                    }
                };
                if !outdated(this.inner.lock().build.as_deref(), &installed) {
                    return;
                }
                log::info!("tailscale: helper {pid} is older than the installed one; replacing it");
                this.retire();
                if let Err(e) = this.apply() {
                    log::warn!("tailscale: {e}");
                }
            })
        {
            log::warn!("tailscale: spawning adopt thread: {e}");
        }
    }

    /// Stops the running helper and waits until it has exited, without starting another: the
    /// node's state must be free before a new helper opens it. Called with `ops` held.
    fn retire(&self) {
        let helper = {
            let mut inner = self.inner.lock();
            for (_, tx) in inner.pending.drain() {
                let _ = tx.send(Err("the Tailscale helper was replaced".into()));
            }
            inner.dial_socket = None;
            inner.build = None;
            // Its reader sees another generation (or none) and leaves the restarting to us.
            inner.helper.take()
        };
        let Some(helper) = helper else { return };
        // A closed control socket stops it, keeping the node signed in.
        let _ = helper.ctl.shutdown(Shutdown::Both);
        let deadline = Instant::now() + RETIRE_TIMEOUT;
        loop {
            if helper.reaper.try_reap() {
                return;
            }
            if Instant::now() >= deadline {
                log::warn!("tailscale: helper {} did not stop; killing it", helper.pid);
                helper.reaper.kill_and_reap();
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Starts the helper when something is to be served, and sends it what to serve. Called
    /// with `ops` held.
    fn apply(self: &Arc<Self>) -> Answer {
        let want = {
            let inner = self.inner.lock();
            if inner.helper.is_none() && !inner.want.any() {
                let status = TailscaleStatus {
                    hostname: inner.want.node.hostname.clone(),
                    ..Default::default()
                };
                drop(inner);
                self.set_status(status.clone());
                return Ok(status);
            }
            inner.want.clone()
        };
        if self.inner.lock().helper.is_none() {
            self.spawn().inspect_err(|e| {
                self.set_status(TailscaleStatus {
                    state: TailscaleState::Error,
                    error: Some(e.clone()),
                    hostname: want.node.hostname.clone(),
                    ..Default::default()
                })
            })?;
        }
        let status = self.request(serde_json::json!({
            "cmd": "apply",
            "node": want.node,
            "host": want.host,
        }))?;
        self.push_current_shares();
        Ok(status)
    }

    pub fn sync_shares(&self, shares: Vec<String>) {
        let mut inner = self.inner.lock();
        if inner.shares == shares {
            return;
        }
        inner.shares = shares;
        self.write_shares_locked(&mut inner);
    }

    fn push_current_shares(&self) {
        let mut inner = self.inner.lock();
        self.write_shares_locked(&mut inner);
    }

    fn write_shares_locked(&self, inner: &mut Inner) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cmd = serde_json::json!({
            "id": id,
            "cmd": "shares",
            "shares": inner.shares,
        });
        let Some(helper) = inner.helper.as_mut() else {
            return;
        };
        let mut line = cmd.to_string();
        line.push('\n');
        if let Err(e) = helper.ctl.write_all(line.as_bytes()) {
            log::debug!("tailscale: syncing shares to helper {}: {e}", helper.pid);
        }
    }

    fn helper_path() -> Result<PathBuf, String> {
        if let Some(p) = std::env::var_os("THURM_TAILNET") {
            return Ok(PathBuf::from(p));
        }
        let exe = std::env::current_exe().map_err(|e| format!("locating thurmd: {e}"))?;
        let path = crate::bundle::helper_path(&exe, "thurm-tailnet")
            .unwrap_or_else(|| exe.with_file_name("thurm-tailnet"));
        if path.exists() {
            Ok(path)
        } else {
            Err(format!(
                "the Tailscale helper is not installed ({} is missing)",
                path.display()
            ))
        }
    }

    fn spawn(self: &Arc<Self>) -> Result<(), String> {
        let exe = Self::helper_path()?;
        thurm_config::ensure_private_dir(&self.state_dir)
            .map_err(|e| format!("creating {}: {e}", self.state_dir.display()))?;
        let serve_socket = self.socket.with_file_name("tailnet-serve.sock");
        let dial_socket = self
            .socket
            .with_file_name(thurm_config::TAILNET_DIAL_SOCKET);
        let (ours, theirs) = UnixStream::pair().map_err(|e| format!("control socket: {e}"))?;
        let fd = theirs.as_raw_fd();
        let mut cmd = Command::new(&exe);
        cmd.arg("--control-fd")
            .arg("3")
            .arg("--socket")
            .arg(&self.socket)
            .arg("--state")
            .arg(&self.state_dir)
            .arg("--serve-socket")
            .arg(&serve_socket)
            .arg("--dial-socket")
            .arg(&dial_socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                if fd == 3 {
                    let flags = libc::fcntl(3, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else if libc::dup2(fd, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = crate::pty::spawn_locked(&mut cmd)
            .map_err(|e| format!("starting {}: {e}", exe.display()))?;
        drop(theirs);
        let pid = child.id() as i32;
        let reaper = ChildReaper::spawned(child);
        log::info!("tailscale: started helper {pid}");
        self.attach(ours, pid, reaper)
    }

    /// Starts reading a helper's control socket.
    fn attach(
        self: &Arc<Self>,
        ctl: UnixStream,
        pid: i32,
        reaper: Arc<ChildReaper>,
    ) -> Result<(), String> {
        let reader = match ctl.try_clone() {
            Ok(r) => r,
            Err(e) => {
                reaper.kill_and_reap();
                return Err(format!("control socket: {e}"));
            }
        };
        let generation = {
            let mut inner = self.inner.lock();
            inner.generation += 1;
            let generation = inner.generation;
            inner.helper = Some(Helper {
                ctl,
                pid,
                reaper: reaper.clone(),
                generation,
            });
            generation
        };
        let this = self.clone();
        let thread_reaper = reaper.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("tailnet".into())
            .spawn(move || this.read(reader, pid, thread_reaper, generation))
        {
            let mut inner = self.inner.lock();
            if inner.helper.as_ref().map(|h| h.generation) == Some(generation) {
                inner.helper = None;
            }
            drop(inner);
            reaper.kill_and_reap();
            return Err(format!("starting tailnet reader thread: {e}"));
        }
        Ok(())
    }

    fn read(self: Arc<Self>, ctl: UnixStream, pid: i32, reaper: Arc<ChildReaper>, generation: u64) {
        for line in BufReader::new(ctl).lines() {
            let Ok(line) = line else { break };
            let reply: Reply = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    log::debug!("tailscale: unreadable helper message: {e}");
                    continue;
                }
            };
            self.take_reply(generation, &reply);
            if let Some(id) = reply.id {
                let waiter = self.inner.lock().pending.remove(&id);
                if let Some(tx) = waiter {
                    let answer = match reply.error {
                        Some(e) => Err(e),
                        None => Ok(reply.status.unwrap_or_else(|| self.status())),
                    };
                    let _ = tx.send(answer);
                }
            }
        }
        // The helper exited (or closed its socket): poll non-blocking until reaped (here or by
        // `retire`), never holding the reaper mutex across a blocking waitpid.
        while !reaper.try_reap() {
            std::thread::sleep(Duration::from_millis(25));
        }
        let (restart, hostname) = {
            let mut inner = self.inner.lock();
            if inner.helper.as_ref().map(|h| h.generation) != Some(generation) {
                return;
            }
            inner.helper = None;
            for (_, tx) in inner.pending.drain() {
                let _ = tx.send(Err("the Tailscale helper exited".into()));
            }
            (inner.want.any(), inner.want.node.hostname.clone())
        };
        log::warn!("tailscale: helper {pid} exited");
        if !restart {
            self.set_status(TailscaleStatus {
                hostname,
                ..Default::default()
            });
            return;
        }
        self.set_status(TailscaleStatus {
            state: TailscaleState::Stopped,
            error: Some("the Tailscale helper stopped; restarting it".into()),
            hostname,
            ..Default::default()
        });
        self.restart();
    }

    /// Starts the helper again after it exited, with growing pauses, until it runs or nothing
    /// is to be served any more.
    fn restart(self: &Arc<Self>) {
        loop {
            let delay = {
                let mut inner = self.inner.lock();
                inner.failures += 1;
                Duration::from_secs(1 << inner.failures.min(6)).min(MAX_BACKOFF)
            };
            std::thread::sleep(delay);
            let _ops = self.ops.lock();
            {
                let inner = self.inner.lock();
                // Turned off meanwhile, or started again by a request.
                if !inner.want.any() || inner.helper.is_some() {
                    return;
                }
            }
            match self.apply() {
                Ok(_) => return,
                Err(e) => {
                    log::warn!("tailscale: restarting the helper: {e}");
                    // A helper that started but exited again restarts through its own reader.
                    if self.inner.lock().helper.is_some() {
                        return;
                    }
                }
            }
        }
    }

    /// Sends a command and waits for its answer.
    fn request(&self, mut cmd: serde_json::Value) -> Answer {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        cmd["id"] = id.into();
        let (tx, rx) = bounded(1);
        {
            let mut inner = self.inner.lock();
            let Some(helper) = inner.helper.as_mut() else {
                return Err("the Tailscale helper is not running".into());
            };
            let mut line = cmd.to_string();
            line.push('\n');
            if let Err(e) = helper.ctl.write_all(line.as_bytes()) {
                return Err(format!("talking to the Tailscale helper: {e}"));
            }
            inner.pending.insert(id, tx);
        }
        match rx.recv_timeout(REQUEST_TIMEOUT) {
            Ok(answer) => {
                if answer.is_ok() {
                    self.inner.lock().failures = 0;
                }
                answer
            }
            Err(_) => {
                self.inner.lock().pending.remove(&id);
                Err("the Tailscale helper did not answer in time".into())
            }
        }
    }

    /// Takes in what a message from helper `generation` says about it, unless that helper was
    /// replaced: a replaced helper's last words don't describe the one that runs now. The check
    /// and the status record happen under `inner` + `status` so an old message can't land after
    /// the new helper's status, while `on_change` is dispatched after ALL locks are dropped.
    fn take_reply(&self, generation: u64, reply: &Reply) {
        let changed = {
            let mut inner = self.inner.lock();
            if inner.helper.as_ref().map(|h| h.generation) != Some(generation) {
                return;
            }
            inner.dial_socket = reply.dial_socket.clone();
            inner.build = reply.build.clone();
            reply
                .status
                .as_ref()
                .and_then(|status| self.record_status(status))
        };
        if let Some(status) = changed {
            self.notify_status(status);
        }
    }

    fn record_status(&self, status: &TailscaleStatus) -> Option<TailscaleStatus> {
        {
            let mut current = self.status.lock();
            if *current == *status {
                return None;
            }
            *current = status.clone();
        }
        // The link signs a device into the account: it goes to clients, not the log.
        if status.state == TailscaleState::NeedsLogin && status.auth_url.is_some() {
            log::info!("tailscale: waiting for sign-in (`thurm tailscale status` shows the link)");
        }
        Some(status.clone())
    }

    fn notify_status(&self, status: TailscaleStatus) {
        if let Some(f) = self.on_change.get().cloned() {
            f(status);
        }
    }

    fn set_status(&self, status: TailscaleStatus) {
        if let Some(changed) = self.record_status(&status) {
            self.notify_status(changed);
        }
    }
}

/// Whether a helper reporting `running` (`None`: too old to say) is older than the installed
/// one.
fn outdated(running: Option<&str>, installed: &str) -> bool {
    running != Some(installed)
}

/// The hex sha256 of a file, as the helper computes it for its own executable.
fn file_build(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut sum = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sum.update(&buf[..n]);
    }
    Ok(sum.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A helper that holds `generation` without running anything (no reader, never waited).
    fn with_helper(tailnet: &Tailnet, generation: u64) -> UnixStream {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut inner = tailnet.inner.lock();
        inner.generation = generation;
        inner.helper = Some(Helper {
            ctl: ours,
            pid: 0,
            reaper: ChildReaper::adopted(0),
            generation,
        });
        theirs
    }

    fn reply(state: TailscaleState, build: &str) -> Reply {
        Reply {
            id: None,
            error: None,
            status: Some(TailscaleStatus {
                state,
                ..Default::default()
            }),
            dial_socket: None,
            build: Some(build.into()),
        }
    }

    #[test]
    fn a_replaced_helpers_message_changes_nothing() {
        let tailnet = Tailnet::new("/nonexistent/d.sock".into(), "/nonexistent".into());
        let _theirs = with_helper(&tailnet, 2);
        tailnet.take_reply(2, &reply(TailscaleState::Running, "new"));
        // Read by the replaced helper's reader before it was retired, taken in after.
        tailnet.take_reply(1, &reply(TailscaleState::Stopped, "old"));
        assert_eq!(tailnet.status().state, TailscaleState::Running);
        assert_eq!(tailnet.inner.lock().build.as_deref(), Some("new"));
    }

    #[test]
    fn a_retired_helpers_message_changes_nothing() {
        let tailnet = Tailnet::new("/nonexistent/d.sock".into(), "/nonexistent".into());
        let _theirs = with_helper(&tailnet, 1);
        tailnet.take_reply(1, &reply(TailscaleState::Running, "old"));
        // Retired, and nothing started yet: its reader's last message is dropped too.
        tailnet.inner.lock().helper = None;
        tailnet.take_reply(1, &reply(TailscaleState::Stopped, "old"));
        assert_eq!(tailnet.status().state, TailscaleState::Running);
    }

    #[test]
    fn a_helper_is_outdated_unless_it_reports_the_installed_build() {
        assert!(!outdated(Some("abc"), "abc"));
        assert!(outdated(Some("abc"), "def"));
        // Too old to say.
        assert!(outdated(None, "abc"));
    }

    #[test]
    fn file_build_is_the_hex_sha256() {
        let path = std::env::temp_dir().join(format!("thurm-build-{}", std::process::id()));
        std::fs::write(&path, "abc").unwrap();
        let build = file_build(&path);
        let _ = std::fs::remove_file(&path);
        // The same digest the helper's test expects of its fileBuild.
        assert_eq!(
            build.unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn want_from_config() {
        let cfg = TailscaleConfig {
            enabled: true,
            hostname: "mac".into(),
            host_listen: ":7297".into(),
            ..Default::default()
        };
        let w = Want::from_config(&cfg);
        assert!(w.any());
        assert_eq!(w.node.hostname, "mac");
        assert_eq!(w.host.listen, ":7297");
        assert!(!Want::from_config(&TailscaleConfig::default()).any());
    }

    #[test]
    fn node_want_carries_the_browser_client_flag() {
        let cfg = TailscaleConfig {
            enabled: true,
            web: true,
            ..Default::default()
        };
        let json = serde_json::to_value(&Want::from_config(&cfg).node).unwrap();
        assert_eq!(json["web"], true);
        let off =
            serde_json::to_value(&Want::from_config(&TailscaleConfig::default()).node).unwrap();
        assert_eq!(off["web"], false);
    }

    #[test]
    fn enable_validates_before_starting_anything() {
        let t = Tailnet::new("/nonexistent/thurmd.sock".into(), "/nonexistent/ts".into());
        assert!(
            t.enable(Some("bad name".into()), false, vec![], None)
                .is_err()
        );
        assert!(t.enable(None, false, vec!["thurm".into()], None).is_err());
        let err = t
            .enable(None, false, vec!["tag:thurm".into()], None)
            .unwrap_err();
        assert!(err.contains("owner-only"), "{err}");
        assert!(t.inner.lock().helper.is_none());
    }

    #[test]
    fn login_needs_the_node_on() {
        let t = Tailnet::new("/nonexistent/thurmd.sock".into(), "/nonexistent/ts".into());
        assert!(t.login().is_err());
    }

    #[test]
    fn on_change_runs_without_inner_or_status_locks_held() {
        let tailnet = Tailnet::new("/nonexistent/d.sock".into(), "/nonexistent".into());
        let _theirs = with_helper(&tailnet, 1);
        let t_cb = tailnet.clone();
        let (tx, rx) = bounded(1);
        tailnet.on_change(move |s| {
            // Re-acquiring both `inner` (via `handoff`) and `status` must not deadlock.
            let handoff = t_cb.handoff();
            let cur = t_cb.status();
            let _ = tx.send((s.state, handoff.is_some(), cur.state));
        });
        tailnet.take_reply(1, &reply(TailscaleState::Running, "b1"));
        let (state, has_handoff, cur_state) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("on_change did not complete");
        assert_eq!(state, TailscaleState::Running);
        assert!(has_handoff);
        assert_eq!(cur_state, TailscaleState::Running);
    }

    #[test]
    fn disable_and_rename_restore_want_on_error() {
        let t = Tailnet::new("/nonexistent/thurmd.sock".into(), "/nonexistent/ts".into());
        {
            let mut inner = t.inner.lock();
            inner.want.node.enabled = true;
            inner.want.node.hostname = "original-host".into();
        }
        // With a helper whose socket has no reader/responder, both `disable()` and `rename()`
        // fail on request and must roll back `want`.
        let theirs = with_helper(&t, 1);
        drop(theirs);
        assert!(t.disable().is_err());
        assert!(t.inner.lock().want.node.enabled);

        assert!(t.rename("new-host".into()).is_err());
        assert_eq!(t.inner.lock().want.node.hostname, "original-host");
    }

    #[test]
    fn child_reaper_reaps_once_and_ignores_after_reaped() {
        let child = crate::pty::spawn_locked(
            Command::new("/bin/sleep")
                .arg("60")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .unwrap();
        let pid = child.id() as i32;
        let reaper = ChildReaper::spawned(child);
        assert!(!reaper.try_reap());
        reaper.kill_and_reap();
        assert!(reaper.try_reap());
        // Calling `kill_and_reap` or `try_reap` again after `Reaped` is a safe no-op.
        reaper.kill_and_reap();
        assert!(reaper.try_reap());
        // Confirm child is no longer a zombie or live process.
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
    }
}
