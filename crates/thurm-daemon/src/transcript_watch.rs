//! OS-native filesystem watcher for active subscribed agent transcripts.
//!
//! Uses `kqueue` (`EVFILT_VNODE`) on macOS/BSD and `inotify` on Linux directly via `libc` with
//! no extra crates. Watches only panes with active `agent_subscribers`, enforces a strict
//! descriptor cap, rejects symlinks and non-regular targets via `O_NOFOLLOW` + `fstat`, orders
//! per-pane mutations by monotonic lifecycle revision, and shuts down cleanly through a
//! non-blocking wake pipe.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use thurm_proto::PaneId;

/// Default hard cap on open watch descriptors (FDs on kqueue, watch descriptors on inotify).
pub const DEFAULT_MAX_WATCH_FDS: usize = 128;

/// Maximum parent-directory hops upward when a transcript's parent directory does not exist yet.
const MAX_ANCESTOR_WALK: usize = 4;

/// Maximum depth walked downward when locating the newest subdirectory chain inside a discovery root.
const MAX_DISCOVERY_DEPTH: usize = 3;

/// Maximum bounded reattach passes when a discovery date chain changes during setup.
const MAX_DISCOVERY_ATTACH_RETRIES: usize = 3;

/// Maximum time `watch_sync` waits for the watcher thread to finish registering a command.
const SYNC_WAIT_TIMEOUT: Duration = Duration::from_millis(100);

type EventCallback = Arc<dyn Fn(PaneId) + Send + Sync>;

#[cfg(test)]
type InstallHook = Arc<dyn Fn(PaneId) + Send + Sync>;

/// Per-pane shared lifecycle coordinator for OS transcript watch operations.
///
/// Stored on each `Pane` as `Arc<WatchLifecycle>` and passed into [`TranscriptWatcher`] via
/// [`WatchToken`] so out-of-order workers are rejected without retaining a daemon-wide per-pane
/// revision map after panes close.
///
/// State encoding:
/// - `u64::MAX` (`RETIRED`): pane is permanently closed/exited; no future watch can register.
/// - Even values (`bit 0 == 0`): watch is currently inactive (unsubscribed or quarantined).
/// - Odd values (`bit 0 == 1`): watch is currently active (subscribed or pending subscribe).
pub struct WatchLifecycle {
    state: AtomicU64,
}

impl WatchLifecycle {
    const RETIRED: u64 = u64::MAX;

    pub fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
        }
    }

    /// Returns `true` if `retire()` has permanently closed this pane's lifecycle.
    pub fn is_retired(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::RETIRED
    }

    /// Snapshot a token at the current lifecycle state without advancing it.
    pub fn token(self: &Arc<Self>) -> WatchToken {
        WatchToken {
            lifecycle: Arc::clone(self),
            rev: self.state.load(Ordering::Acquire),
        }
    }

    /// Transition into an active watch epoch (odd revision) unless permanently retired.
    /// If already active, returns the current active token without invalidating in-flight watches
    /// of the same active epoch.
    pub fn activate(self: &Arc<Self>) -> WatchToken {
        let mut cur = self.state.load(Ordering::Acquire);
        let rev = loop {
            if cur == Self::RETIRED || (cur & 1) == 1 {
                break cur;
            }
            let next = match cur.checked_add(1) {
                Some(n) if n < Self::RETIRED => n,
                _ => break cur,
            };
            match self
                .state
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break next,
                Err(actual) => cur = actual,
            }
        };
        WatchToken {
            lifecycle: Arc::clone(self),
            rev,
        }
    }

    /// Transition into an inactive epoch (even revision), invalidating all prior active watch
    /// tokens while still allowing future `activate()` calls (e.g. after unsubscribe or undo-close).
    pub fn deactivate(self: &Arc<Self>) -> WatchToken {
        let mut cur = self.state.load(Ordering::Acquire);
        let rev = loop {
            if cur == Self::RETIRED {
                break cur;
            }
            let delta = if (cur & 1) == 1 { 1 } else { 2 };
            let next = match cur.checked_add(delta) {
                Some(n) if n < Self::RETIRED => n,
                _ => break cur,
            };
            match self
                .state
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break next,
                Err(actual) => cur = actual,
            }
        };
        WatchToken {
            lifecycle: Arc::clone(self),
            rev,
        }
    }

    /// Permanently retire this pane's watch lifecycle so no delayed watch command can ever
    /// re-register a watch for it, while letting [`TranscriptWatcher`] drop all state for it.
    pub fn retire(self: &Arc<Self>) -> WatchToken {
        self.state.store(Self::RETIRED, Ordering::Release);
        WatchToken {
            lifecycle: Arc::clone(self),
            rev: Self::RETIRED,
        }
    }
}

impl Default for WatchLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

/// Snapshot of a pane's [`WatchLifecycle`] epoch paired with its shared coordinator.
#[derive(Clone)]
pub struct WatchToken {
    lifecycle: Arc<WatchLifecycle>,
    rev: u64,
}

impl WatchToken {
    fn same_epoch(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.lifecycle, &other.lifecycle) && self.rev == other.rev
    }

    fn is_valid_watch(&self) -> bool {
        self.rev != WatchLifecycle::RETIRED
            && (self.rev & 1) == 1
            && self.lifecycle.state.load(Ordering::Acquire) == self.rev
    }

    fn is_valid_unwatch(&self) -> bool {
        let cur = self.lifecycle.state.load(Ordering::Acquire);
        cur == self.rev || cur == WatchLifecycle::RETIRED
    }
}

/// Caller-requested watch target for a pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchSpec {
    /// Watch a specific transcript file and its parent directory (or nearest existing ancestor).
    File(PathBuf),
    /// Watch a discovery directory (and its newest existing non-symlink subdirectory) until
    /// an exact transcript file resolves (e.g., Codex rollout creation before file exists).
    DiscoveryDir(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileWatchTarget {
    file_path: PathBuf,
    parent_dir: PathBuf,
    file_name: CString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ValidatedTarget {
    File(FileWatchTarget),
    DiscoveryDir(PathBuf),
}

impl ValidatedTarget {
    fn from_spec(spec: &WatchSpec) -> Option<Self> {
        match spec {
            WatchSpec::File(path) => {
                validate_abs_no_parent_dir(path)?;
                let file_name_os = path.file_name()?;
                if file_name_os.is_empty() {
                    return None;
                }
                let parent_dir = path.parent()?.to_path_buf();
                if parent_dir.as_os_str().is_empty() {
                    return None;
                }
                let _ = path_to_cstring(path)?;
                let _ = path_to_cstring(&parent_dir)?;
                let file_name = CString::new(file_name_os.as_bytes()).ok()?;
                Some(Self::File(FileWatchTarget {
                    file_path: path.clone(),
                    parent_dir,
                    file_name,
                }))
            }
            WatchSpec::DiscoveryDir(dir) => {
                validate_abs_no_parent_dir(dir)?;
                // Never watch filesystem root `/`.
                dir.parent()?;
                let _ = path_to_cstring(dir)?;
                Some(Self::DiscoveryDir(dir.clone()))
            }
        }
    }

    fn base_dir(&self) -> &Path {
        match self {
            Self::File(t) => &t.parent_dir,
            Self::DiscoveryDir(d) => d,
        }
    }
}

fn validate_abs_no_parent_dir(path: &Path) -> Option<()> {
    if !path.is_absolute() {
        return None;
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return None;
        }
    }
    Some(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct FileId {
    dev: u64,
    ino: u64,
}

impl FileId {
    #[allow(clippy::unnecessary_cast)]
    fn from_stat(st: &libc::stat) -> Self {
        Self {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
        }
    }
}

fn path_to_cstring(p: &Path) -> Option<CString> {
    CString::new(p.as_os_str().as_bytes()).ok()
}

fn open_dir_nofollow(dir: &Path) -> std::io::Result<(OwnedFd, FileId)> {
    let c = path_to_cstring(dir)
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "invalid directory path"))?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let st = fstat_fd(owned.as_raw_fd())?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a directory",
        ));
    }
    Ok((owned, FileId::from_stat(&st)))
}

fn fstat_fd(fd: RawFd) -> std::io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

fn fstatat_nofollow(dir_fd: RawFd, name: &CStr) -> std::io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

#[cfg(not(target_os = "linux"))]
fn lstat_path(path: &Path) -> std::io::Result<libc::stat> {
    let c = path_to_cstring(path)
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "invalid path"))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

#[cfg(not(target_os = "linux"))]
fn open_regular_file_path_nofollow(path: &Path) -> std::io::Result<(OwnedFd, FileId)> {
    let c = path_to_cstring(path)
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "invalid file path"))?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let st = fstat_fd(owned.as_raw_fd())?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok((owned, FileId::from_stat(&st)))
}

fn open_regular_file_at(dir_fd: RawFd, name: &CStr) -> std::io::Result<(OwnedFd, FileId)> {
    let fd = unsafe {
        libc::openat(
            dir_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let st = fstat_fd(owned.as_raw_fd())?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok((owned, FileId::from_stat(&st)))
}

/// Walk up to [`MAX_DISCOVERY_DEPTH`] levels downward from `root`, collecting every existing
/// non-symlink directory along the lexicographically greatest branch (e.g. `[YYYY, YYYY/MM,
/// YYYY/MM/DD]` under Codex `sessions/`). Watching every intermediate directory ensures sibling
/// day/month/year rollovers emit a directory event immediately.
fn newest_discovery_chain(root: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::with_capacity(MAX_DISCOVERY_DEPTH);
    let mut cur = root.to_path_buf();
    for _ in 0..MAX_DISCOVERY_DEPTH {
        let Ok(rd) = std::fs::read_dir(&cur) else {
            break;
        };
        let mut best: Option<(std::ffi::OsString, PathBuf)> = None;
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if best.as_ref().is_none_or(|(b, _)| &name > b) {
                best = Some((name, entry.path()));
            }
        }
        let Some((_, next)) = best else {
            break;
        };
        chain.push(next.clone());
        cur = next;
    }
    chain
}

enum OpenDirResult {
    /// Opened the exact target directory (`watching_ancestor = false`) or a nearest existing
    /// ancestor (`watching_ancestor = true`).
    Opened {
        fd: OwnedFd,
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        id: FileId,
        watching_ancestor: bool,
    },
    /// Rejected due to symlink (`ELOOP`), non-directory, permission error, or missing ancestor.
    Rejected,
}

fn open_target_dir(parent_dir: &Path) -> OpenDirResult {
    match open_dir_nofollow(parent_dir) {
        Ok((fd, id)) => OpenDirResult::Opened {
            fd,
            id,
            watching_ancestor: false,
        },
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut cur = parent_dir;
            for _ in 0..MAX_ANCESTOR_WALK {
                let Some(next) = cur.parent() else {
                    break;
                };
                if next.parent().is_none() {
                    break;
                }
                match open_dir_nofollow(next) {
                    Ok((fd, id)) => {
                        return OpenDirResult::Opened {
                            fd,
                            id,
                            watching_ancestor: true,
                        };
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {
                        cur = next;
                    }
                    Err(_) => return OpenDirResult::Rejected,
                }
            }
            OpenDirResult::Rejected
        }
        Err(_) => OpenDirResult::Rejected,
    }
}

enum OpenFileOutcome {
    Opened(OwnedFd, FileId),
    Missing,
    Rejected,
}

fn try_open_regular_file(dir_fd: RawFd, name: &CStr) -> OpenFileOutcome {
    match open_regular_file_at(dir_fd, name) {
        Ok((fd, id)) => OpenFileOutcome::Opened(fd, id),
        Err(e) if e.kind() == ErrorKind::NotFound => OpenFileOutcome::Missing,
        Err(_) => OpenFileOutcome::Rejected,
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn make_wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((r, w))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
fn make_wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    // Hold `SPAWN_LOCK` across `pipe()` and both `FD_CLOEXEC` updates so a concurrent
    // `Pty::spawn` child cannot inherit either pipe descriptor.
    let _spawning = crate::pty::SPAWN_LOCK.lock();
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for fd in [r.as_raw_fd(), w.as_raw_fd()] {
        crate::pty::set_cloexec(fd, true)?;
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok((r, w))
}

fn write_wake(wake_w: Option<&OwnedFd>) {
    if let Some(fd) = wake_w {
        let byte = [1u8; 1];
        let _ = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
    }
}

fn drain_wake(wake_r: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(wake_r, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

enum PendingOp {
    Watch {
        spec: WatchSpec,
        target: ValidatedTarget,
        generation: u64,
        allow_evict: bool,
        token: WatchToken,
    },
    Unwatch,
}

#[derive(Clone)]
struct DesiredEntry {
    spec: WatchSpec,
    token: WatchToken,
    generation: u64,
    seq: u64,
}

#[derive(Clone)]
struct EvictedEntry {
    spec: WatchSpec,
    token: WatchToken,
}

struct SharedInner {
    /// Active or pending watched targets per pane.
    desired: HashMap<PaneId, DesiredEntry>,
    /// Panes evicted due to the descriptor cap; kept here so periodic same-path `watch_refresh`
    /// polls stay on the 500 ms fallback instead of thrashing already-admitted watches.
    evicted: HashMap<PaneId, EvictedEntry>,
    /// Coalesced per-pane pending operations paired with their enqueue sequence for ordered apply.
    pending: HashMap<PaneId, (u64, PendingOp)>,
    next_gen: u64,
    next_seq: u64,
    processed_seq: u64,
    shutdown: bool,
    wake_w: Option<OwnedFd>,
}

struct Shared {
    inner: Mutex<SharedInner>,
    processed_cv: Condvar,
    active_watches: AtomicUsize,
    watched_panes: AtomicUsize,
    running: AtomicBool,
    has_pending_reconcile: AtomicBool,
    max_watches: usize,
    on_event: EventCallback,
    #[cfg(test)]
    fail_next_init: AtomicBool,
    #[cfg(test)]
    fail_next_add_watch: AtomicBool,
    #[cfg(test)]
    before_dir_register_hook: Mutex<Option<InstallHook>>,
    #[cfg(test)]
    after_discovery_scan_hook: Mutex<Option<InstallHook>>,
}

impl Shared {
    /// Record that `pane` was evicted specifically due to the descriptor cap (not an error).
    fn mark_capacity_evicted(&self, pane: PaneId, generation: u64, spec: WatchSpec) {
        let mut inner = self.inner.lock();
        if inner
            .desired
            .get(&pane)
            .is_some_and(|e| e.generation == generation)
            && let Some(entry) = inner.desired.remove(&pane)
        {
            inner.evicted.insert(
                pane,
                EvictedEntry {
                    spec,
                    token: entry.token,
                },
            );
        }
    }

    /// Clear `desired` when installation was rejected (e.g. symlink, invalid path, missing
    /// ancestor) without placing the pane in `evicted`.
    fn clear_failed_desired(&self, pane: PaneId, generation: u64) {
        let mut inner = self.inner.lock();
        if inner
            .desired
            .get(&pane)
            .is_some_and(|e| e.generation == generation)
        {
            inner.desired.remove(&pane);
        }
    }

    /// Free capacity opened (e.g., an active pane unwatched): allow evicted panes to be
    /// reconsidered on their next refresh or subscribe.
    fn clear_evicted_on_capacity_freed(&self) {
        self.inner.lock().evicted.clear();
    }

    fn drain_pending(&self) -> (bool, Vec<(PaneId, PendingOp)>, u64) {
        let mut inner = self.inner.lock();
        let shutdown = inner.shutdown;
        let mut ops: Vec<(PaneId, u64, PendingOp)> = inner
            .pending
            .drain()
            .map(|(pane, (seq, op))| (pane, seq, op))
            .collect();
        ops.sort_by_key(|(_, seq, _)| *seq);
        let seq = inner.next_seq;
        (
            shutdown,
            ops.into_iter().map(|(p, _, op)| (p, op)).collect(),
            seq,
        )
    }

    #[cfg(target_os = "linux")]
    fn has_pending_or_shutdown(&self) -> bool {
        let inner = self.inner.lock();
        inner.shutdown || !inner.pending.is_empty()
    }

    fn mark_processed(&self, seq: u64, active_watches: usize, watched_panes: usize) {
        self.active_watches.store(active_watches, Ordering::Release);
        self.watched_panes.store(watched_panes, Ordering::Release);
        let mut inner = self.inner.lock();
        if seq > inner.processed_seq {
            inner.processed_seq = seq;
            self.processed_cv.notify_all();
        }
    }

    #[cfg(test)]
    fn fire_before_dir_register_hook(&self, pane: PaneId) {
        let hook = self.before_dir_register_hook.lock().clone();
        if let Some(h) = hook {
            h(pane);
        }
    }

    #[cfg(test)]
    fn fire_after_discovery_scan_hook(&self, pane: PaneId) {
        let hook = self.after_discovery_scan_hook.lock().clone();
        if let Some(h) = hook {
            h(pane);
        }
    }
}

/// Manages OS-native filesystem watches for panes with active `agent_subscribers`.
pub struct TranscriptWatcher {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl TranscriptWatcher {
    /// Create a watcher bounded to `max_watches` open descriptors / watch entries.
    /// The background watcher thread starts lazily on the first `watch` call.
    pub fn new(max_watches: usize, on_event: EventCallback) -> Self {
        Self {
            shared: Arc::new(Shared {
                inner: Mutex::new(SharedInner {
                    desired: HashMap::new(),
                    evicted: HashMap::new(),
                    pending: HashMap::new(),
                    next_gen: 0,
                    next_seq: 0,
                    processed_seq: 0,
                    shutdown: false,
                    wake_w: None,
                }),
                processed_cv: Condvar::new(),
                active_watches: AtomicUsize::new(0),
                watched_panes: AtomicUsize::new(0),
                running: AtomicBool::new(false),
                has_pending_reconcile: AtomicBool::new(false),
                max_watches,
                on_event,
                #[cfg(test)]
                fail_next_init: AtomicBool::new(false),
                #[cfg(test)]
                fail_next_add_watch: AtomicBool::new(false),
                #[cfg(test)]
                before_dir_register_hook: Mutex::new(None),
                #[cfg(test)]
                after_discovery_scan_hook: Mutex::new(None),
            }),
            thread: Mutex::new(None),
        }
    }

    /// Explicit watch admission (e.g. subscribe, prompt, or path change); may evict the oldest
    /// watched pane when at capacity.
    pub fn watch(&self, pane: PaneId, spec: WatchSpec, token: &WatchToken) {
        let _ = self.watch_inner(pane, spec, token, true);
    }

    /// Explicit watch admission that waits briefly until the watcher thread has processed this
    /// registration (including waiting on an already-pending identical registration).
    pub fn watch_sync(&self, pane: PaneId, spec: WatchSpec, token: &WatchToken) {
        if let Some(seq) = self.watch_inner(pane, spec, token, true) {
            self.wait_for_seq(seq);
        }
    }

    /// Background/polling refresh admission: deduplicates both active watches and capacity-evicted
    /// panes for the same target so monitor ticks do not churn the watch cap.
    pub fn watch_refresh(&self, pane: PaneId, spec: WatchSpec, token: &WatchToken) {
        let _ = self.watch_inner(pane, spec, token, false);
    }

    fn watch_inner(
        &self,
        pane: PaneId,
        spec: WatchSpec,
        token: &WatchToken,
        allow_evict: bool,
    ) -> Option<u64> {
        if self.shared.max_watches == 0 || !token.is_valid_watch() {
            return None;
        }
        let Some(target) = ValidatedTarget::from_spec(&spec) else {
            self.unwatch(pane, token);
            return None;
        };
        let (seq, need_spawn) = {
            let mut inner = self.shared.inner.lock();
            if inner.shutdown || !token.is_valid_watch() {
                return None;
            }
            if let Some(existing) = inner.desired.get(&pane)
                && existing.spec == spec
                && existing.token.same_epoch(token)
                && existing.token.is_valid_watch()
            {
                // Return the existing registration sequence only within the exact same active
                // lifecycle epoch so a new subscription epoch always replaces an older backend
                // watch token (even for the same transcript path).
                return Some(existing.seq);
            }
            if !allow_evict
                && inner.evicted.get(&pane).is_some_and(|evicted| {
                    evicted.spec == spec
                        && evicted.token.same_epoch(token)
                        && evicted.token.is_valid_watch()
                })
            {
                return None;
            }
            inner.evicted.remove(&pane);
            inner.next_gen = inner.next_gen.wrapping_add(1);
            let generation = inner.next_gen;
            inner.next_seq = inner.next_seq.wrapping_add(1);
            let seq = inner.next_seq;
            inner.desired.insert(
                pane,
                DesiredEntry {
                    spec: spec.clone(),
                    token: token.clone(),
                    generation,
                    seq,
                },
            );
            inner.pending.insert(
                pane,
                (
                    seq,
                    PendingOp::Watch {
                        spec,
                        target,
                        generation,
                        allow_evict,
                        token: token.clone(),
                    },
                ),
            );
            let need_spawn =
                inner.wake_w.is_none() || !self.shared.running.load(Ordering::Acquire);
            if !need_spawn {
                write_wake(inner.wake_w.as_ref());
            }
            (seq, need_spawn)
        };
        if need_spawn && !self.ensure_started() {
            return None;
        }
        Some(seq)
    }

    /// Remove any watch associated with `pane` when `token` matches the pane's current lifecycle
    /// revision (or the pane has been permanently retired). Retains zero state for unwatched panes.
    pub fn unwatch(&self, pane: PaneId, token: &WatchToken) {
        if !token.is_valid_unwatch() {
            return;
        }
        let mut inner = self.shared.inner.lock();
        if inner.shutdown || !token.is_valid_unwatch() {
            return;
        }
        let removed_desired = inner.desired.remove(&pane).is_some();
        let removed_evicted = inner.evicted.remove(&pane).is_some();
        let had_pending = inner.pending.contains_key(&pane);
        if !removed_desired && !removed_evicted && !had_pending {
            return;
        }
        if removed_desired || had_pending {
            inner.next_seq = inner.next_seq.wrapping_add(1);
            let seq = inner.next_seq;
            inner.pending.insert(pane, (seq, PendingOp::Unwatch));
            write_wake(inner.wake_w.as_ref());
        }
    }

    /// Stop the watcher thread (if running), release all watched FDs, and close the wake pipe.
    /// Safe to call even if invoked indirectly from inside the watcher's own callback thread.
    pub fn shutdown(&self) {
        {
            let mut inner = self.shared.inner.lock();
            inner.shutdown = true;
            inner.desired.clear();
            inner.evicted.clear();
            inner.pending.clear();
            write_wake(inner.wake_w.as_ref());
            self.shared.processed_cv.notify_all();
        }
        let handle = self.thread.lock().take();
        let self_thread = handle
            .as_ref()
            .is_some_and(|h| h.thread().id() == std::thread::current().id());
        if let Some(h) = handle
            && !self_thread
        {
            let _ = h.join();
        }
        if !self_thread {
            let mut inner = self.shared.inner.lock();
            inner.wake_w = None;
            self.shared.active_watches.store(0, Ordering::Release);
            self.shared.watched_panes.store(0, Ordering::Release);
            self.shared
                .has_pending_reconcile
                .store(false, Ordering::Release);
        }
    }

    /// Number of currently open OS watch descriptors (FDs on kqueue, WDs on inotify).
    #[cfg(test)]
    pub fn active_watch_count(&self) -> usize {
        self.shared.active_watches.load(Ordering::Acquire)
    }

    /// Number of panes currently tracked by the OS watcher.
    #[cfg(test)]
    pub fn watched_pane_count(&self) -> usize {
        self.shared.watched_panes.load(Ordering::Acquire)
    }

    /// Whether the watcher background thread is currently running.
    #[cfg(test)]
    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }

    /// Wait until all pending watch/unwatch operations, queued OS events, reconciliations, and
    /// their `on_event` callbacks submitted prior to this call have completed on the watcher thread.
    #[cfg(test)]
    pub fn flush(&self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let seq = {
                let mut inner = self.shared.inner.lock();
                if inner.shutdown || inner.wake_w.is_none() {
                    return;
                }
                inner.next_seq = inner.next_seq.wrapping_add(1);
                let seq = inner.next_seq;
                write_wake(inner.wake_w.as_ref());
                seq
            };
            self.wait_for_seq(seq);
            if !self.shared.has_pending_reconcile.load(Ordering::Acquire)
                || Instant::now() >= deadline
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Total map entries currently retained across `desired`, `evicted`, and `pending`.
    #[cfg(test)]
    pub fn tracked_state_count(&self) -> usize {
        let inner = self.shared.inner.lock();
        inner.desired.len() + inner.evicted.len() + inner.pending.len()
    }

    /// Inject a one-shot backend initialization failure (tests recovery on next watch).
    #[cfg(test)]
    pub fn inject_init_failure_once(&self) {
        self.shared.fail_next_init.store(true, Ordering::Release);
    }

    /// Inject a one-shot kernel watch-registration error (`kevent` / `inotify_add_watch`).
    #[cfg(test)]
    pub fn inject_add_watch_failure_once(&self) {
        self.shared
            .fail_next_add_watch
            .store(true, Ordering::Release);
    }

    /// Install a test hook invoked right before registering a directory watch in `install_watch`.
    #[cfg(test)]
    pub fn set_before_dir_register_hook(&self, hook: Option<InstallHook>) {
        *self.shared.before_dir_register_hook.lock() = hook;
    }

    /// Install a test hook invoked right after scanning `newest_discovery_chain` and before
    /// registering its directory watches.
    #[cfg(test)]
    pub fn set_after_discovery_scan_hook(&self, hook: Option<InstallHook>) {
        *self.shared.after_discovery_scan_hook.lock() = hook;
    }

    fn wait_for_seq(&self, seq: u64) {
        let deadline = Instant::now() + SYNC_WAIT_TIMEOUT;
        let mut inner = self.shared.inner.lock();
        while !inner.shutdown
            && inner.processed_seq < seq
            && (self.shared.running.load(Ordering::Acquire) || inner.wake_w.is_some())
        {
            if self
                .shared
                .processed_cv
                .wait_until(&mut inner, deadline)
                .timed_out()
            {
                break;
            }
        }
    }

    fn ensure_started(&self) -> bool {
        let mut guard = self.thread.lock();
        if let Some(existing) = guard.as_ref() {
            if !existing.is_finished() && self.shared.running.load(Ordering::Acquire) {
                let inner = self.shared.inner.lock();
                if inner.wake_w.is_some() {
                    write_wake(inner.wake_w.as_ref());
                    return true;
                }
            }
            if let Some(dead) = guard.take()
                && dead.thread().id() != std::thread::current().id()
            {
                let _ = dead.join();
            }
        }
        {
            let inner = self.shared.inner.lock();
            if inner.shutdown {
                return false;
            }
        }
        let (wake_r, wake_w) = match make_wake_pipe() {
            Ok(pair) => pair,
            Err(e) => {
                log::warn!("transcript watcher: failed to create wake pipe: {e}");
                self.clear_pending_on_start_failure();
                return false;
            }
        };
        {
            let mut inner = self.shared.inner.lock();
            if inner.shutdown {
                return false;
            }
            inner.wake_w = Some(wake_w);
        }
        let shared = Arc::clone(&self.shared);
        shared.running.store(true, Ordering::Release);
        match std::thread::Builder::new()
            .name("transcript-watch".into())
            .spawn(move || {
                struct RunningGuard(Arc<Shared>);
                impl Drop for RunningGuard {
                    fn drop(&mut self) {
                        self.0.running.store(false, Ordering::Release);
                        self.0.active_watches.store(0, Ordering::Release);
                        self.0.watched_panes.store(0, Ordering::Release);
                        self.0.has_pending_reconcile.store(false, Ordering::Release);
                        let mut inner = self.0.inner.lock();
                        if !inner.shutdown {
                            inner.wake_w = None;
                            inner.desired.clear();
                            inner.evicted.clear();
                            inner.pending.clear();
                        }
                        self.0.processed_cv.notify_all();
                    }
                }
                let _guard = RunningGuard(Arc::clone(&shared));
                #[cfg(test)]
                if shared.fail_next_init.swap(false, Ordering::AcqRel) {
                    return;
                }
                backend::run(shared, wake_r);
            }) {
            Ok(handle) => {
                *guard = Some(handle);
                let inner = self.shared.inner.lock();
                write_wake(inner.wake_w.as_ref());
                true
            }
            Err(e) => {
                log::warn!("transcript watcher: failed to spawn thread: {e}");
                self.shared.running.store(false, Ordering::Release);
                self.clear_pending_on_start_failure();
                false
            }
        }
    }

    fn clear_pending_on_start_failure(&self) {
        let mut inner = self.shared.inner.lock();
        inner.wake_w = None;
        inner.desired.clear();
        inner.evicted.clear();
        inner.pending.clear();
        self.shared.processed_cv.notify_all();
    }
}

impl Drop for TranscriptWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
mod backend {
    use super::*;

    const FILE_VNODE_FFLAGS: u32 = libc::NOTE_WRITE
        | libc::NOTE_EXTEND
        | libc::NOTE_DELETE
        | libc::NOTE_RENAME
        | libc::NOTE_ATTRIB;

    const DIR_VNODE_FFLAGS: u32 = libc::NOTE_WRITE
        | libc::NOTE_EXTEND
        | libc::NOTE_DELETE
        | libc::NOTE_RENAME
        | libc::NOTE_LINK;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum WatchRole {
        Dir,
        DiscoveryDir,
        File,
    }

    struct WatchedPane {
        spec: WatchSpec,
        target: ValidatedTarget,
        generation: u64,
        token: WatchToken,
        order: u64,
        dir_fd: Option<OwnedFd>,
        watching_ancestor: bool,
        discovery_dir_fds: Vec<OwnedFd>,
        file_fd: Option<OwnedFd>,
        file_id: Option<FileId>,
    }

    impl WatchedPane {
        fn fd_count(&self) -> usize {
            usize::from(self.dir_fd.is_some())
                + self.discovery_dir_fds.len()
                + usize::from(self.file_fd.is_some())
        }
    }

    struct KqueueState {
        kq: OwnedFd,
        panes: HashMap<PaneId, WatchedPane>,
        fd_index: HashMap<RawFd, (PaneId, WatchRole)>,
        pending_discovery_reconcile: HashSet<PaneId>,
        next_order: u64,
        max_watches: usize,
    }

    impl KqueueState {
        fn new(wake_r_fd: RawFd, max_watches: usize) -> std::io::Result<Self> {
            let raw = unsafe { libc::kqueue() };
            if raw < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let kq = unsafe { OwnedFd::from_raw_fd(raw) };
            crate::pty::set_cloexec(kq.as_raw_fd(), true)?;

            let wake_ev = libc::kevent {
                ident: wake_r_fd as libc::uintptr_t,
                filter: libc::EVFILT_READ,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            let rc = unsafe {
                libc::kevent(
                    kq.as_raw_fd(),
                    &wake_ev,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            if rc < 0 {
                return Err(std::io::Error::last_os_error());
            }

            Ok(Self {
                kq,
                panes: HashMap::new(),
                fd_index: HashMap::new(),
                pending_discovery_reconcile: HashSet::new(),
                next_order: 0,
                max_watches,
            })
        }

        fn total_fds(&self) -> usize {
            self.fd_index.len()
        }

        fn register_vnode(&self, shared: &Shared, fd: RawFd, fflags: u32) -> std::io::Result<()> {
            #[cfg(test)]
            if shared.fail_next_add_watch.swap(false, Ordering::AcqRel) {
                return Err(std::io::Error::from_raw_os_error(libc::ENOMEM));
            }
            #[cfg(not(test))]
            let _ = shared;
            let ev = libc::kevent {
                ident: fd as libc::uintptr_t,
                filter: libc::EVFILT_VNODE,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            let rc = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    &ev,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            if rc < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }

        fn remove_pane(&mut self, pane: PaneId) -> Option<(u64, WatchSpec)> {
            self.pending_discovery_reconcile.remove(&pane);
            let entry = self.panes.remove(&pane)?;
            if let Some(fd) = entry.dir_fd {
                self.fd_index.remove(&fd.as_raw_fd());
                drop(fd);
            }
            for fd in entry.discovery_dir_fds {
                self.fd_index.remove(&fd.as_raw_fd());
                drop(fd);
            }
            if let Some(fd) = entry.file_fd {
                self.fd_index.remove(&fd.as_raw_fd());
                drop(fd);
            }
            Some((entry.generation, entry.spec))
        }

        fn evict_oldest_other(&mut self, shared: &Shared, keep_pane: PaneId) -> bool {
            let oldest = self
                .panes
                .iter()
                .filter(|&(&id, _)| id != keep_pane)
                .min_by_key(|(_, p)| p.order)
                .map(|(&id, _)| id);
            if let Some(victim) = oldest {
                if let Some((generation, spec)) = self.remove_pane(victim) {
                    shared.mark_capacity_evicted(victim, generation, spec);
                }
                true
            } else {
                false
            }
        }

        /// Reserve `needed` open-FD slots BEFORE opening watch descriptors, accounting for
        /// `in_flight_fds` already opened for `keep_pane` but not yet in `fd_index`.
        fn reserve_capacity(
            &mut self,
            shared: &Shared,
            keep_pane: PaneId,
            in_flight_fds: usize,
            needed: usize,
            allow_evict: bool,
        ) -> usize {
            if self.max_watches == 0 {
                return 0;
            }
            while self.total_fds() + in_flight_fds + needed > self.max_watches {
                if !allow_evict || !self.evict_oldest_other(shared, keep_pane) {
                    break;
                }
            }
            self.max_watches
                .saturating_sub(self.total_fds() + in_flight_fds)
        }

        /// Install watch for `pane`. Returns `true` if post-registration recheck discovered a
        /// file/directory change that occurred during setup and needs an immediate callback.
        #[allow(clippy::too_many_arguments)]
        fn install_watch(
            &mut self,
            shared: &Shared,
            pane: PaneId,
            spec: WatchSpec,
            target: ValidatedTarget,
            generation: u64,
            token: WatchToken,
            allow_evict: bool,
        ) -> bool {
            self.remove_pane(pane);
            if self.max_watches == 0 {
                shared.mark_capacity_evicted(pane, generation, spec);
                return false;
            }

            // Reserve only the 1 slot needed for the initial watch target BEFORE opening any
            // descriptor so missing files or empty discovery roots never evict an existing pane
            // when one free slot is already available.
            let avail = self.reserve_capacity(shared, pane, 0, 1, allow_evict);
            if avail == 0 {
                shared.mark_capacity_evicted(pane, generation, spec);
                return false;
            }

            // One-slot budget (global cap == 1 or non-evicting refresh with 1 free slot) for an
            // existing regular file: check with lstat (0 FDs) and open the file directly so we
            // never hold 2 target FDs at once.
            if (self.max_watches == 1 || (!allow_evict && avail == 1))
                && let ValidatedTarget::File(ref ft) = target
            {
                match lstat_path(&ft.file_path) {
                    Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFREG => {
                        match open_regular_file_path_nofollow(&ft.file_path) {
                            Ok((ffd, fid)) => {
                                let raw = ffd.as_raw_fd();
                                if self.register_vnode(shared, raw, FILE_VNODE_FFLAGS).is_ok() {
                                    self.fd_index.insert(raw, (pane, WatchRole::File));
                                    self.next_order = self.next_order.wrapping_add(1);
                                    self.panes.insert(
                                        pane,
                                        WatchedPane {
                                            spec,
                                            target,
                                            generation,
                                            token,
                                            order: self.next_order,
                                            dir_fd: None,
                                            watching_ancestor: false,
                                            discovery_dir_fds: Vec::new(),
                                            file_fd: Some(ffd),
                                            file_id: Some(fid),
                                        },
                                    );
                                    return false;
                                }
                                shared.clear_failed_desired(pane, generation);
                                return false;
                            }
                            Err(e) if e.kind() == ErrorKind::NotFound => {}
                            Err(_) => {
                                shared.clear_failed_desired(pane, generation);
                                return false;
                            }
                        }
                    }
                    Ok(_) => {
                        shared.clear_failed_desired(pane, generation);
                        return false;
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(_) => {
                        shared.clear_failed_desired(pane, generation);
                        return false;
                    }
                }
            }

            let OpenDirResult::Opened {
                fd: dir_fd,
                watching_ancestor,
                ..
            } = open_target_dir(target.base_dir())
            else {
                shared.clear_failed_desired(pane, generation);
                return false;
            };

            // Pre-check file existence before registering the directory watch so we can detect
            // whether the file appeared in the probe-to-registration gap.
            let existed_before_dir_reg = match &target {
                ValidatedTarget::File(ft) if !watching_ancestor => {
                    match fstatat_nofollow(dir_fd.as_raw_fd(), &ft.file_name) {
                        Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFREG => true,
                        Ok(_) => {
                            shared.clear_failed_desired(pane, generation);
                            return false;
                        }
                        Err(e) if e.kind() == ErrorKind::NotFound => false,
                        Err(_) => {
                            shared.clear_failed_desired(pane, generation);
                            return false;
                        }
                    }
                }
                _ => false,
            };

            #[cfg(test)]
            shared.fire_before_dir_register_hook(pane);

            // Register directory watch FIRST, then recheck target/ancestor to close the
            // probe-before-registration race window.
            let dir_raw = dir_fd.as_raw_fd();
            if self.register_vnode(shared, dir_raw, DIR_VNODE_FFLAGS).is_err() {
                shared.clear_failed_desired(pane, generation);
                return false;
            }
            self.fd_index.insert(dir_raw, (pane, WatchRole::Dir));
            self.next_order = self.next_order.wrapping_add(1);
            self.panes.insert(
                pane,
                WatchedPane {
                    spec,
                    target: target.clone(),
                    generation,
                    token,
                    order: self.next_order,
                    dir_fd: Some(dir_fd),
                    watching_ancestor,
                    discovery_dir_fds: Vec::new(),
                    file_fd: None,
                    file_id: None,
                },
            );

            // Post-registration recheck:
            // 1) If we started on an ancestor and the real target dir already appeared, promote.
            if watching_ancestor && target.base_dir().exists() {
                return self.reconcile_pane(shared, pane, true, allow_evict);
            }

            // 2) Attach file watch (or discovery subdir chain) after directory watch is live.
            // Probe file existence via `fstatat_nofollow` BEFORE reserving an extra slot so a
            // missing file never evicts another pane.
            match &target {
                ValidatedTarget::File(ft) if !watching_ancestor => {
                    let d_raw = self
                        .panes
                        .get(&pane)
                        .and_then(|p| p.dir_fd.as_ref().map(AsRawFd::as_raw_fd));
                    if let Some(d_raw) = d_raw {
                        match fstatat_nofollow(d_raw, &ft.file_name) {
                            Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFREG => {
                                if self.reserve_capacity(shared, pane, 0, 1, allow_evict) >= 1 {
                                    match try_open_regular_file(d_raw, &ft.file_name) {
                                        OpenFileOutcome::Opened(ffd, fid) => {
                                            let f_raw = ffd.as_raw_fd();
                                            if self
                                                .register_vnode(shared, f_raw, FILE_VNODE_FFLAGS)
                                                .is_ok()
                                            {
                                                self.fd_index
                                                    .insert(f_raw, (pane, WatchRole::File));
                                                if let Some(entry) = self.panes.get_mut(&pane) {
                                                    entry.file_fd = Some(ffd);
                                                    entry.file_id = Some(fid);
                                                }
                                                return !existed_before_dir_reg;
                                            }
                                        }
                                        OpenFileOutcome::Missing => {}
                                        OpenFileOutcome::Rejected => {
                                            if let Some((g, _)) = self.remove_pane(pane) {
                                                shared.clear_failed_desired(pane, g);
                                            }
                                            return false;
                                        }
                                    }
                                }
                            }
                            Ok(_) => {
                                if let Some((g, _)) = self.remove_pane(pane) {
                                    shared.clear_failed_desired(pane, g);
                                }
                                return false;
                            }
                            Err(e) if e.kind() == ErrorKind::NotFound => {}
                            Err(_) => {
                                if let Some((g, _)) = self.remove_pane(pane) {
                                    shared.clear_failed_desired(pane, g);
                                }
                                return false;
                            }
                        }
                    }
                }
                ValidatedTarget::DiscoveryDir(root) if !watching_ancestor => {
                    return self.attach_discovery_chain(shared, pane, root, allow_evict);
                }
                _ => {}
            }
            false
        }

        fn attach_discovery_chain(
            &mut self,
            shared: &Shared,
            pane: PaneId,
            root: &Path,
            allow_evict: bool,
        ) -> bool {
            self.pending_discovery_reconcile.remove(&pane);
            let mut changed = false;
            for _ in 0..MAX_DISCOVERY_ATTACH_RETRIES {
                if let Some(entry) = self.panes.get_mut(&pane) {
                    for old_fd in entry.discovery_dir_fds.drain(..) {
                        self.fd_index.remove(&old_fd.as_raw_fd());
                        drop(old_fd);
                    }
                }
                let chain = newest_discovery_chain(root);
                if chain.is_empty() {
                    return changed;
                }
                #[cfg(test)]
                shared.fire_after_discovery_scan_hook(pane);
                // Attach deepest-to-shallowest so tight watch caps prioritize the active leaf day
                // directory while normal caps watch every intermediate year/month/day directory.
                for dir_path in chain.iter().rev() {
                    if self.reserve_capacity(shared, pane, 0, 1, allow_evict) < 1 {
                        break;
                    }
                    let Ok((dfd, _)) = open_dir_nofollow(dir_path) else {
                        continue;
                    };
                    let raw = dfd.as_raw_fd();
                    if self.register_vnode(shared, raw, DIR_VNODE_FFLAGS).is_ok() {
                        self.fd_index.insert(raw, (pane, WatchRole::DiscoveryDir));
                        if let Some(entry) = self.panes.get_mut(&pane) {
                            entry.discovery_dir_fds.push(dfd);
                        }
                    }
                }
                // Recheck whether a newer sibling directory appeared while attaching the chain;
                // if so, immediately reattach onto the new chain within our bounded retry budget.
                if newest_discovery_chain(root) == chain {
                    return changed;
                }
                changed = true;
            }
            // Still mismatched after the bounded per-iteration budget: schedule a follow-up
            // backend reconciliation pass so the watcher converges onto the final chain without
            // relying on daemon refresh or polling.
            self.pending_discovery_reconcile.insert(pane);
            true
        }

        /// Re-open directory/file FDs after creation, deletion, rotation, directory move, or
        /// ancestor promotion. Returns `true` if a newly created/rotated regular file or newly
        /// promoted discovery directory should trigger a callback.
        fn reconcile_pane(
            &mut self,
            shared: &Shared,
            pane: PaneId,
            force_reopen_dir: bool,
            allow_evict: bool,
        ) -> bool {
            let Some(existing) = self.panes.get(&pane) else {
                return false;
            };
            let target = existing.target.clone();
            let generation = existing.generation;
            let prev_file_id = existing.file_id;
            let was_ancestor = existing.watching_ancestor;

            // Drop stale file/discovery-chain FDs first so capacity accounting is exact before reopening.
            if let Some(old) = self.panes.get_mut(&pane) {
                if let Some(ffd) = old.file_fd.take() {
                    self.fd_index.remove(&ffd.as_raw_fd());
                    drop(ffd);
                }
                old.file_id = None;
                for dfd in old.discovery_dir_fds.drain(..) {
                    self.fd_index.remove(&dfd.as_raw_fd());
                    drop(dfd);
                }
                let need_dir_reopen = force_reopen_dir
                    || old.watching_ancestor
                    || old.dir_fd.is_none()
                    || old
                        .dir_fd
                        .as_ref()
                        .and_then(|d| fstat_fd(d.as_raw_fd()).ok())
                        .is_none_or(|st| st.st_nlink == 0);
                if need_dir_reopen && let Some(dfd) = old.dir_fd.take() {
                    self.fd_index.remove(&dfd.as_raw_fd());
                    drop(dfd);
                }
            }

            let need_dir = self
                .panes
                .get(&pane)
                .is_some_and(|p| p.dir_fd.is_none());
            if need_dir {
                for _ in 0..=MAX_ANCESTOR_WALK {
                    if self.reserve_capacity(shared, pane, 0, 1, allow_evict) < 1 {
                        break;
                    }
                    match open_target_dir(target.base_dir()) {
                        OpenDirResult::Opened {
                            fd: dfd,
                            watching_ancestor,
                            ..
                        } => {
                            let raw = dfd.as_raw_fd();
                            if self.register_vnode(shared, raw, DIR_VNODE_FFLAGS).is_ok() {
                                self.fd_index.insert(raw, (pane, WatchRole::Dir));
                                if let Some(entry) = self.panes.get_mut(&pane) {
                                    entry.dir_fd = Some(dfd);
                                    entry.watching_ancestor = watching_ancestor;
                                }
                            }
                            if watching_ancestor && target.base_dir().exists() {
                                if let Some(prev) =
                                    self.panes.get_mut(&pane).and_then(|e| e.dir_fd.take())
                                {
                                    self.fd_index.remove(&prev.as_raw_fd());
                                    drop(prev);
                                }
                                continue;
                            }
                            break;
                        }
                        OpenDirResult::Rejected => {
                            self.remove_pane(pane);
                            shared.clear_failed_desired(pane, generation);
                            return false;
                        }
                    }
                }
            }

            let mut should_trigger = false;
            match &target {
                ValidatedTarget::File(ft) => {
                    let dir_raw = match self.panes.get(&pane) {
                        Some(entry) if !entry.watching_ancestor => {
                            entry.dir_fd.as_ref().map(AsRawFd::as_raw_fd)
                        }
                        _ => None,
                    };
                    if let Some(dir_raw) = dir_raw {
                        match fstatat_nofollow(dir_raw, &ft.file_name) {
                            Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFREG => {
                                if self.reserve_capacity(shared, pane, 0, 1, allow_evict) >= 1 {
                                    match try_open_regular_file(dir_raw, &ft.file_name) {
                                        OpenFileOutcome::Opened(ffd, new_id) => {
                                            let raw = ffd.as_raw_fd();
                                            if self
                                                .register_vnode(shared, raw, FILE_VNODE_FFLAGS)
                                                .is_ok()
                                            {
                                                self.fd_index
                                                    .insert(raw, (pane, WatchRole::File));
                                                if let Some(entry) = self.panes.get_mut(&pane) {
                                                    entry.file_fd = Some(ffd);
                                                    entry.file_id = Some(new_id);
                                                    should_trigger = prev_file_id != Some(new_id);
                                                }
                                            }
                                        }
                                        OpenFileOutcome::Missing => {}
                                        OpenFileOutcome::Rejected => return false,
                                    }
                                }
                            }
                            Ok(_) | Err(_) => {}
                        }
                    }
                }
                ValidatedTarget::DiscoveryDir(root) => {
                    let is_real_root = self
                        .panes
                        .get(&pane)
                        .is_some_and(|e| !e.watching_ancestor && e.dir_fd.is_some());
                    if is_real_root {
                        let changed = self.attach_discovery_chain(shared, pane, root, allow_evict);
                        should_trigger = was_ancestor || force_reopen_dir || changed;
                    }
                }
            }

            if self.panes.get(&pane).is_some_and(|p| p.fd_count() == 0) {
                self.remove_pane(pane);
                shared.clear_failed_desired(pane, generation);
            }
            should_trigger
        }

        /// Apply pending commands. Returns `None` on shutdown, or `Some(seq)` to acknowledge
        /// once reconciliations and callbacks for this event-loop iteration have finished.
        fn apply_ops(&mut self, shared: &Shared, triggered: &mut HashSet<PaneId>) -> Option<u64> {
            let (shutdown, ops, seq) = shared.drain_pending();
            if shutdown {
                return None;
            }
            let mut freed_any = false;
            for (pane, op) in ops {
                match op {
                    PendingOp::Watch {
                        spec,
                        target,
                        generation,
                        allow_evict,
                        token,
                    } => {
                        if !token.is_valid_watch() {
                            if self.remove_pane(pane).is_some() {
                                freed_any = true;
                            }
                            shared.clear_failed_desired(pane, generation);
                            continue;
                        }
                        if self.install_watch(
                            shared,
                            pane,
                            spec,
                            target,
                            generation,
                            token,
                            allow_evict,
                        ) {
                            triggered.insert(pane);
                        }
                    }
                    PendingOp::Unwatch => {
                        if self.remove_pane(pane).is_some() {
                            freed_any = true;
                        }
                    }
                }
            }
            if freed_any {
                shared.clear_evicted_on_capacity_freed();
            }
            Some(seq)
        }
    }

    pub(super) fn run(shared: Arc<Shared>, wake_r: OwnedFd) {
        let wake_r_fd = wake_r.as_raw_fd();
        let mut state = match KqueueState::new(wake_r_fd, shared.max_watches) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("transcript watcher: kqueue init failed: {e}");
                return;
            }
        };

        drain_wake(wake_r_fd);
        let mut init_triggered = HashSet::new();
        let Some(init_seq) = state.apply_ops(&shared, &mut init_triggered) else {
            return;
        };
        shared
            .active_watches
            .store(state.total_fds(), Ordering::Release);
        shared
            .watched_panes
            .store(state.panes.len(), Ordering::Release);
        shared.has_pending_reconcile.store(
            !state.pending_discovery_reconcile.is_empty(),
            Ordering::Release,
        );
        for pane_id in init_triggered {
            if state
                .panes
                .get(&pane_id)
                .is_some_and(|p| p.token.is_valid_watch())
            {
                (shared.on_event)(pane_id);
            }
        }
        shared.mark_processed(init_seq, state.total_fds(), state.panes.len());

        let mut events = [unsafe { std::mem::zeroed::<libc::kevent>() }; 64];
        loop {
            let retry_timeout = libc::timespec {
                tv_sec: 0,
                tv_nsec: 1_000_000,
            };
            let timeout_ptr = if state.pending_discovery_reconcile.is_empty() {
                std::ptr::null()
            } else {
                &retry_timeout
            };
            let n = unsafe {
                libc::kevent(
                    state.kq.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    timeout_ptr,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                log::warn!("transcript watcher: kevent error: {err}");
                break;
            }

            let mut saw_wake = false;
            let mut triggered_panes: HashSet<PaneId> = HashSet::new();
            let mut reconcile_panes: HashMap<PaneId, bool> = HashMap::new();

            for ev in &events[..n as usize] {
                if ev.filter == libc::EVFILT_READ && ev.ident == wake_r_fd as libc::uintptr_t {
                    saw_wake = true;
                    continue;
                }
                if ev.filter != libc::EVFILT_VNODE {
                    continue;
                }
                let Some(&(pane_id, role)) = state.fd_index.get(&(ev.ident as RawFd)) else {
                    continue;
                };
                match role {
                    WatchRole::File => {
                        triggered_panes.insert(pane_id);
                        if ev.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME) != 0 {
                            reconcile_panes.entry(pane_id).or_insert(false);
                        }
                    }
                    WatchRole::DiscoveryDir => {
                        triggered_panes.insert(pane_id);
                        if ev.fflags
                            & (libc::NOTE_DELETE
                                | libc::NOTE_RENAME
                                | libc::NOTE_WRITE
                                | libc::NOTE_EXTEND
                                | libc::NOTE_LINK)
                            != 0
                        {
                            reconcile_panes.entry(pane_id).or_insert(false);
                        }
                    }
                    WatchRole::Dir => {
                        if ev.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME) != 0 {
                            // Directory moved or deleted: unconditionally reopen at target path.
                            reconcile_panes.insert(pane_id, true);
                            continue;
                        }
                        let Some(entry) = state.panes.get(&pane_id) else {
                            continue;
                        };
                        if entry.watching_ancestor {
                            reconcile_panes.insert(pane_id, true);
                            continue;
                        }
                        match &entry.target {
                            ValidatedTarget::DiscoveryDir(_) => {
                                triggered_panes.insert(pane_id);
                                reconcile_panes.entry(pane_id).or_insert(false);
                            }
                            ValidatedTarget::File(ft) => {
                                let Some(dir_fd) = entry.dir_fd.as_ref() else {
                                    continue;
                                };
                                match fstatat_nofollow(dir_fd.as_raw_fd(), &ft.file_name) {
                                    Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFREG => {
                                        let new_id = FileId::from_stat(&st);
                                        if entry.file_id != Some(new_id) {
                                            reconcile_panes.entry(pane_id).or_insert(false);
                                            triggered_panes.insert(pane_id);
                                        }
                                    }
                                    Ok(_) | Err(_) => {
                                        if entry.file_fd.is_some() {
                                            reconcile_panes.entry(pane_id).or_insert(false);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Apply pending commands (including shutdown/unwatch) before reconciling or firing
            // callbacks so removed panes never trigger or reopen watches.
            let mut processed_seq = None;
            if saw_wake {
                drain_wake(wake_r_fd);
                let Some(seq) = state.apply_ops(&shared, &mut triggered_panes) else {
                    break;
                };
                processed_seq = Some(seq);
            }

            for pane_id in state.pending_discovery_reconcile.drain() {
                reconcile_panes.entry(pane_id).or_insert(false);
                triggered_panes.insert(pane_id);
            }

            for (pane_id, force_reopen_dir) in reconcile_panes {
                if state.reconcile_pane(&shared, pane_id, force_reopen_dir, false) {
                    triggered_panes.insert(pane_id);
                }
            }

            shared
                .active_watches
                .store(state.total_fds(), Ordering::Release);
            shared
                .watched_panes
                .store(state.panes.len(), Ordering::Release);
            shared.has_pending_reconcile.store(
                !state.pending_discovery_reconcile.is_empty(),
                Ordering::Release,
            );

            for pane_id in triggered_panes {
                if state
                    .panes
                    .get(&pane_id)
                    .is_some_and(|p| p.token.is_valid_watch())
                {
                    (shared.on_event)(pane_id);
                }
            }

            // Acknowledge `processed_seq` AFTER all reconciliations and `on_event` callbacks from
            // this batch have executed so `flush()` / `watch_sync()` strictly happen-after them.
            if let Some(seq) = processed_seq {
                shared.mark_processed(seq, state.total_fds(), state.panes.len());
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod backend {
    use super::*;

    /// Maximum `read(ifd)` calls per poll iteration before servicing wake/shutdown commands.
    const MAX_INOTIFY_READS_PER_BATCH: usize = 4;

    // Descriptor-backed `/proc/self/fd/<fd>` registration omits `IN_DONT_FOLLOW` because the
    // procfs entry is a kernel magic link to an already-validated `OwnedFd`.
    const FILE_INOTIFY_MASK: u32 =
        libc::IN_MODIFY | libc::IN_ATTRIB | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;

    const DIR_INOTIFY_MASK: u32 = libc::IN_CREATE
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM
        | libc::IN_DELETE
        | libc::IN_MODIFY
        | libc::IN_CLOSE_WRITE
        | libc::IN_ATTRIB
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_ONLYDIR;

    enum AttachWdResult {
        Attached(i32),
        CapExhausted,
        SyscallError,
    }

    struct WdEntry {
        is_dir: bool,
        id: FileId,
        panes: HashSet<PaneId>,
    }

    struct WatchedPane {
        spec: WatchSpec,
        target: ValidatedTarget,
        generation: u64,
        token: WatchToken,
        order: u64,
        dir_wd: Option<i32>,
        watching_ancestor: bool,
        discovery_dir_wds: Vec<i32>,
        file_wd: Option<i32>,
        file_id: Option<FileId>,
    }

    struct InotifyState {
        ifd: OwnedFd,
        panes: HashMap<PaneId, WatchedPane>,
        wds: HashMap<i32, WdEntry>,
        id_to_wd: HashMap<(FileId, bool), i32>,
        pending_discovery_reconcile: HashSet<PaneId>,
        next_order: u64,
        max_watches: usize,
    }

    impl InotifyState {
        fn new(max_watches: usize) -> std::io::Result<Self> {
            let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if raw < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                ifd: unsafe { OwnedFd::from_raw_fd(raw) },
                panes: HashMap::new(),
                wds: HashMap::new(),
                id_to_wd: HashMap::new(),
                pending_discovery_reconcile: HashSet::new(),
                next_order: 0,
                max_watches,
            })
        }

        fn total_wds(&self) -> usize {
            self.wds.len()
        }

        fn detach_wd(&mut self, wd: i32, pane: PaneId) {
            let remove_key = if let Some(entry) = self.wds.get_mut(&wd) {
                entry.panes.remove(&pane);
                entry.panes.is_empty().then_some((entry.id, entry.is_dir))
            } else {
                None
            };
            if let Some(key) = remove_key {
                self.wds.remove(&wd);
                if self.id_to_wd.get(&key) == Some(&wd) {
                    self.id_to_wd.remove(&key);
                }
                unsafe {
                    libc::inotify_rm_watch(self.ifd.as_raw_fd(), wd);
                }
            }
        }

        fn remove_pane(&mut self, pane: PaneId) -> Option<(u64, WatchSpec)> {
            self.pending_discovery_reconcile.remove(&pane);
            let entry = self.panes.remove(&pane)?;
            if let Some(wd) = entry.dir_wd {
                self.detach_wd(wd, pane);
            }
            for wd in entry.discovery_dir_wds {
                self.detach_wd(wd, pane);
            }
            if let Some(wd) = entry.file_wd {
                self.detach_wd(wd, pane);
            }
            Some((entry.generation, entry.spec))
        }

        fn evict_oldest_other(&mut self, shared: &Shared, keep_pane: PaneId) -> bool {
            let oldest = self
                .panes
                .iter()
                .filter(|&(&id, _)| id != keep_pane)
                .min_by_key(|(_, p)| p.order)
                .map(|(&id, _)| id);
            if let Some(victim) = oldest {
                if let Some((generation, spec)) = self.remove_pane(victim) {
                    shared.mark_capacity_evicted(victim, generation, spec);
                }
                true
            } else {
                false
            }
        }

        fn ensure_capacity(
            &mut self,
            shared: &Shared,
            keep_pane: PaneId,
            needed_new: usize,
            allow_evict: bool,
        ) -> usize {
            if self.max_watches == 0 {
                return 0;
            }
            while self.total_wds() + needed_new > self.max_watches {
                if !allow_evict || !self.evict_oldest_other(shared, keep_pane) {
                    break;
                }
            }
            self.max_watches.saturating_sub(self.total_wds())
        }

        /// Attach `pane` to an existing WD for `(id, is_dir)` if present (consuming zero new
        /// slots), or register a new WD directly on the validated descriptor via `/proc/self/fd`.
        #[allow(clippy::too_many_arguments)]
        fn attach_or_add_fd(
            &mut self,
            shared: &Shared,
            fd: RawFd,
            id: FileId,
            mask: u32,
            is_dir: bool,
            pane: PaneId,
            allow_evict: bool,
        ) -> AttachWdResult {
            if let Some(&existing_wd) = self.id_to_wd.get(&(id, is_dir))
                && let Some(entry) = self.wds.get_mut(&existing_wd)
            {
                entry.panes.insert(pane);
                return AttachWdResult::Attached(existing_wd);
            }
            if self.ensure_capacity(shared, pane, 1, allow_evict) < 1 {
                return AttachWdResult::CapExhausted;
            }
            #[cfg(test)]
            if shared.fail_next_add_watch.swap(false, Ordering::AcqRel) {
                return AttachWdResult::SyscallError;
            }
            let Ok(proc_path) = CString::new(format!("/proc/self/fd/{fd}")) else {
                return AttachWdResult::SyscallError;
            };
            let wd =
                unsafe { libc::inotify_add_watch(self.ifd.as_raw_fd(), proc_path.as_ptr(), mask) };
            if wd < 0 {
                return AttachWdResult::SyscallError;
            }
            let entry = self.wds.entry(wd).or_insert_with(|| WdEntry {
                is_dir,
                id,
                panes: HashSet::new(),
            });
            entry.is_dir = is_dir;
            entry.id = id;
            entry.panes.insert(pane);
            self.id_to_wd.insert((id, is_dir), wd);
            AttachWdResult::Attached(wd)
        }

        #[allow(clippy::too_many_arguments)]
        fn install_watch(
            &mut self,
            shared: &Shared,
            pane: PaneId,
            spec: WatchSpec,
            target: ValidatedTarget,
            generation: u64,
            token: WatchToken,
            allow_evict: bool,
        ) -> bool {
            self.remove_pane(pane);
            if self.max_watches == 0 {
                shared.mark_capacity_evicted(pane, generation, spec);
                return false;
            }

            let OpenDirResult::Opened {
                fd: dir_fd,
                id: dir_id,
                watching_ancestor,
            } = open_target_dir(target.base_dir())
            else {
                shared.clear_failed_desired(pane, generation);
                return false;
            };

            let existed_before_dir_reg = match &target {
                ValidatedTarget::File(ft) if !watching_ancestor => {
                    match fstatat_nofollow(dir_fd.as_raw_fd(), &ft.file_name) {
                        Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFREG => true,
                        Ok(_) => {
                            shared.clear_failed_desired(pane, generation);
                            return false;
                        }
                        Err(e) if e.kind() == ErrorKind::NotFound => false,
                        Err(_) => {
                            shared.clear_failed_desired(pane, generation);
                            return false;
                        }
                    }
                }
                _ => false,
            };

            #[cfg(test)]
            shared.fire_before_dir_register_hook(pane);

            // For max_watches == 1 with an already-existing regular file, prefer watching the
            // file itself if its WD is not already shared with the directory.
            if self.max_watches == 1
                && let ValidatedTarget::File(ref ft) = target
                && !watching_ancestor
                && existed_before_dir_reg
                && !self.id_to_wd.contains_key(&(dir_id, true))
            {
                if let OpenFileOutcome::Opened(file_fd, file_id) =
                    try_open_regular_file(dir_fd.as_raw_fd(), &ft.file_name)
                {
                    match self.attach_or_add_fd(
                        shared,
                        file_fd.as_raw_fd(),
                        file_id,
                        FILE_INOTIFY_MASK,
                        false,
                        pane,
                        allow_evict,
                    ) {
                        AttachWdResult::Attached(fwd) => {
                            self.next_order = self.next_order.wrapping_add(1);
                            self.panes.insert(
                                pane,
                                WatchedPane {
                                    spec,
                                    target,
                                    generation,
                                    token,
                                    order: self.next_order,
                                    dir_wd: None,
                                    watching_ancestor: false,
                                    discovery_dir_wds: Vec::new(),
                                    file_wd: Some(fwd),
                                    file_id: Some(file_id),
                                },
                            );
                            return false;
                        }
                        AttachWdResult::CapExhausted => {
                            shared.mark_capacity_evicted(pane, generation, spec);
                            return false;
                        }
                        AttachWdResult::SyscallError => {
                            shared.clear_failed_desired(pane, generation);
                            return false;
                        }
                    }
                }
            }

            // Register directory watch FIRST using the validated `dir_fd` (reusing shared WD
            // without evicting any pane), then probe file/ancestor to close registration gaps.
            let dir_wd = match self.attach_or_add_fd(
                shared,
                dir_fd.as_raw_fd(),
                dir_id,
                DIR_INOTIFY_MASK,
                true,
                pane,
                allow_evict,
            ) {
                AttachWdResult::Attached(wd) => wd,
                AttachWdResult::CapExhausted => {
                    shared.mark_capacity_evicted(pane, generation, spec);
                    return false;
                }
                AttachWdResult::SyscallError => {
                    shared.clear_failed_desired(pane, generation);
                    return false;
                }
            };

            self.next_order = self.next_order.wrapping_add(1);
            self.panes.insert(
                pane,
                WatchedPane {
                    spec,
                    target: target.clone(),
                    generation,
                    token,
                    order: self.next_order,
                    dir_wd: Some(dir_wd),
                    watching_ancestor,
                    discovery_dir_wds: Vec::new(),
                    file_wd: None,
                    file_id: None,
                },
            );

            if watching_ancestor && target.base_dir().exists() {
                drop(dir_fd);
                return self.reconcile_pane(shared, pane, true, allow_evict);
            }

            match &target {
                ValidatedTarget::File(ft) if !watching_ancestor => {
                    match try_open_regular_file(dir_fd.as_raw_fd(), &ft.file_name) {
                        OpenFileOutcome::Opened(file_fd, file_id) => {
                            if let AttachWdResult::Attached(fwd) = self.attach_or_add_fd(
                                shared,
                                file_fd.as_raw_fd(),
                                file_id,
                                FILE_INOTIFY_MASK,
                                false,
                                pane,
                                allow_evict,
                            ) {
                                if let Some(entry) = self.panes.get_mut(&pane) {
                                    entry.file_wd = Some(fwd);
                                    entry.file_id = Some(file_id);
                                }
                                return !existed_before_dir_reg;
                            }
                        }
                        OpenFileOutcome::Missing => {}
                        OpenFileOutcome::Rejected => {
                            if let Some((g, _)) = self.remove_pane(pane) {
                                shared.clear_failed_desired(pane, g);
                            }
                            return false;
                        }
                    }
                }
                ValidatedTarget::DiscoveryDir(root) if !watching_ancestor => {
                    return self.attach_discovery_chain(shared, pane, root, allow_evict);
                }
                _ => {}
            }
            false
        }

        fn attach_discovery_chain(
            &mut self,
            shared: &Shared,
            pane: PaneId,
            root: &Path,
            allow_evict: bool,
        ) -> bool {
            self.pending_discovery_reconcile.remove(&pane);
            let mut changed = false;
            for _ in 0..MAX_DISCOVERY_ATTACH_RETRIES {
                let old_wds: Vec<i32> = self
                    .panes
                    .get_mut(&pane)
                    .map(|entry| entry.discovery_dir_wds.drain(..).collect())
                    .unwrap_or_default();
                for old_wd in old_wds {
                    self.detach_wd(old_wd, pane);
                }
                let chain = newest_discovery_chain(root);
                if chain.is_empty() {
                    return changed;
                }
                #[cfg(test)]
                shared.fire_after_discovery_scan_hook(pane);
                for dir_path in chain.iter().rev() {
                    let Ok((dfd, dir_id)) = open_dir_nofollow(dir_path) else {
                        continue;
                    };
                    if let AttachWdResult::Attached(wd) = self.attach_or_add_fd(
                        shared,
                        dfd.as_raw_fd(),
                        dir_id,
                        DIR_INOTIFY_MASK,
                        true,
                        pane,
                        allow_evict,
                    ) && let Some(entry) = self.panes.get_mut(&pane)
                        && entry.dir_wd != Some(wd)
                        && !entry.discovery_dir_wds.contains(&wd)
                    {
                        entry.discovery_dir_wds.push(wd);
                    }
                }
                if newest_discovery_chain(root) == chain {
                    return changed;
                }
                changed = true;
            }
            self.pending_discovery_reconcile.insert(pane);
            true
        }

        fn reconcile_pane(
            &mut self,
            shared: &Shared,
            pane: PaneId,
            force_reopen_dir: bool,
            allow_evict: bool,
        ) -> bool {
            let Some(existing) = self.panes.get(&pane) else {
                return false;
            };
            let target = existing.target.clone();
            let generation = existing.generation;
            let prev_file_id = existing.file_id;
            let was_ancestor = existing.watching_ancestor;

            let old_file_wd = self.panes.get_mut(&pane).and_then(|p| {
                p.file_id = None;
                p.file_wd.take()
            });
            if let Some(wd) = old_file_wd {
                self.detach_wd(wd, pane);
            }
            let old_discovery_wds: Vec<i32> = self
                .panes
                .get_mut(&pane)
                .map(|p| p.discovery_dir_wds.drain(..).collect())
                .unwrap_or_default();
            for old_wd in old_discovery_wds {
                self.detach_wd(old_wd, pane);
            }

            let need_dir = force_reopen_dir
                || self
                    .panes
                    .get(&pane)
                    .is_some_and(|p| p.watching_ancestor || p.dir_wd.is_none());
            if need_dir {
                if let Some(old_dir_wd) = self.panes.get_mut(&pane).and_then(|p| p.dir_wd.take()) {
                    self.detach_wd(old_dir_wd, pane);
                }
                for _ in 0..=MAX_ANCESTOR_WALK {
                    match open_target_dir(target.base_dir()) {
                        OpenDirResult::Opened {
                            fd: dir_fd,
                            id: dir_id,
                            watching_ancestor,
                        } => {
                            let attached = self.attach_or_add_fd(
                                shared,
                                dir_fd.as_raw_fd(),
                                dir_id,
                                DIR_INOTIFY_MASK,
                                true,
                                pane,
                                allow_evict,
                            );
                            if let AttachWdResult::Attached(wd) = attached
                                && let Some(entry) = self.panes.get_mut(&pane)
                            {
                                entry.dir_wd = Some(wd);
                                entry.watching_ancestor = watching_ancestor;
                            }
                            drop(dir_fd);
                            if watching_ancestor && target.base_dir().exists() {
                                if let Some(prev) =
                                    self.panes.get_mut(&pane).and_then(|e| e.dir_wd.take())
                                {
                                    self.detach_wd(prev, pane);
                                }
                                continue;
                            }
                            break;
                        }
                        OpenDirResult::Rejected => {
                            self.remove_pane(pane);
                            shared.clear_failed_desired(pane, generation);
                            return false;
                        }
                    }
                }
            }

            let mut should_trigger = false;
            match &target {
                ValidatedTarget::File(ft) => {
                    if self
                        .panes
                        .get(&pane)
                        .is_some_and(|p| !p.watching_ancestor)
                        && let Ok((dir_fd, _)) = open_dir_nofollow(&ft.parent_dir)
                    {
                        match try_open_regular_file(dir_fd.as_raw_fd(), &ft.file_name) {
                            OpenFileOutcome::Opened(file_fd, new_id) => {
                                if let AttachWdResult::Attached(wd) = self.attach_or_add_fd(
                                    shared,
                                    file_fd.as_raw_fd(),
                                    new_id,
                                    FILE_INOTIFY_MASK,
                                    false,
                                    pane,
                                    allow_evict,
                                ) && let Some(entry) = self.panes.get_mut(&pane)
                                {
                                    entry.file_wd = Some(wd);
                                    entry.file_id = Some(new_id);
                                    should_trigger = prev_file_id != Some(new_id);
                                }
                            }
                            OpenFileOutcome::Missing => {}
                            OpenFileOutcome::Rejected => return false,
                        }
                    }
                }
                ValidatedTarget::DiscoveryDir(root) => {
                    let is_real_root = self
                        .panes
                        .get(&pane)
                        .is_some_and(|e| !e.watching_ancestor && e.dir_wd.is_some());
                    if is_real_root {
                        let changed = self.attach_discovery_chain(shared, pane, root, allow_evict);
                        should_trigger = was_ancestor || force_reopen_dir || changed;
                    }
                }
            }

            if self.panes.get(&pane).is_some_and(|p| {
                p.dir_wd.is_none() && p.discovery_dir_wds.is_empty() && p.file_wd.is_none()
            }) {
                self.remove_pane(pane);
                shared.clear_failed_desired(pane, generation);
            }
            should_trigger
        }

        /// Apply pending commands. Returns `None` on shutdown, or `Some(seq)` to acknowledge
        /// once reconciliations and callbacks for this event-loop iteration have finished.
        fn apply_ops(&mut self, shared: &Shared, triggered: &mut HashSet<PaneId>) -> Option<u64> {
            let (shutdown, ops, seq) = shared.drain_pending();
            if shutdown {
                return None;
            }
            let mut freed_any = false;
            for (pane, op) in ops {
                match op {
                    PendingOp::Watch {
                        spec,
                        target,
                        generation,
                        allow_evict,
                        token,
                    } => {
                        if !token.is_valid_watch() {
                            if self.remove_pane(pane).is_some() {
                                freed_any = true;
                            }
                            shared.clear_failed_desired(pane, generation);
                            continue;
                        }
                        if self.install_watch(
                            shared,
                            pane,
                            spec,
                            target,
                            generation,
                            token,
                            allow_evict,
                        ) {
                            triggered.insert(pane);
                        }
                    }
                    PendingOp::Unwatch => {
                        if self.remove_pane(pane).is_some() {
                            freed_any = true;
                        }
                    }
                }
            }
            if freed_any {
                shared.clear_evicted_on_capacity_freed();
            }
            Some(seq)
        }
    }

    pub(super) fn run(shared: Arc<Shared>, wake_r: OwnedFd) {
        let wake_r_fd = wake_r.as_raw_fd();
        let mut state = match InotifyState::new(shared.max_watches) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("transcript watcher: inotify_init1 failed: {e}");
                return;
            }
        };

        drain_wake(wake_r_fd);
        let mut init_triggered = HashSet::new();
        let Some(init_seq) = state.apply_ops(&shared, &mut init_triggered) else {
            return;
        };
        shared
            .active_watches
            .store(state.total_wds(), Ordering::Release);
        shared
            .watched_panes
            .store(state.panes.len(), Ordering::Release);
        shared.has_pending_reconcile.store(
            !state.pending_discovery_reconcile.is_empty(),
            Ordering::Release,
        );
        for pid in init_triggered {
            if state
                .panes
                .get(&pid)
                .is_some_and(|p| p.token.is_valid_watch())
            {
                (shared.on_event)(pid);
            }
        }
        shared.mark_processed(init_seq, state.total_wds(), state.panes.len());

        let mut buf = [0u64; 512];
        loop {
            let mut pfds = [
                libc::pollfd {
                    fd: state.ifd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_r_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let poll_timeout_ms: libc::c_int = if state.pending_discovery_reconcile.is_empty() {
                -1
            } else {
                1
            };
            let rc = unsafe {
                libc::poll(
                    pfds.as_mut_ptr(),
                    pfds.len() as libc::nfds_t,
                    poll_timeout_ms,
                )
            };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                log::warn!("transcript watcher: poll error: {err}");
                break;
            }

            let mut triggered_panes: HashSet<PaneId> = HashSet::new();
            let mut reconcile_panes: HashMap<PaneId, bool> = HashMap::new();
            let mut processed_seq: Option<u64> = None;

            // Service wake/shutdown commands with priority before reading inotify events.
            if pfds[1].revents & libc::POLLIN != 0 || shared.has_pending_or_shutdown() {
                drain_wake(wake_r_fd);
                let Some(seq) = state.apply_ops(&shared, &mut triggered_panes) else {
                    break;
                };
                processed_seq = Some(processed_seq.map_or(seq, |prev| prev.max(seq)));
            }

            if pfds[0].revents & libc::POLLIN != 0 {
                for _ in 0..MAX_INOTIFY_READS_PER_BATCH {
                    let bytes = unsafe {
                        std::slice::from_raw_parts_mut(
                            buf.as_mut_ptr().cast::<u8>(),
                            std::mem::size_of_val(&buf),
                        )
                    };
                    let n = unsafe {
                        libc::read(state.ifd.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len())
                    };
                    if n <= 0 {
                        break;
                    }
                    let n = n as usize;
                    let mut offset = 0usize;
                    let hdr_size = std::mem::size_of::<libc::inotify_event>();
                    while offset + hdr_size <= n {
                        let ev = unsafe {
                            std::ptr::read_unaligned(
                                bytes.as_ptr().add(offset).cast::<libc::inotify_event>(),
                            )
                        };
                        let name_len = ev.len as usize;
                        let total = hdr_size.saturating_add(name_len);
                        if offset + total > n {
                            break;
                        }
                        let name_bytes = if name_len > 0 {
                            let raw = &bytes[offset + hdr_size..offset + total];
                            let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                            Some(&raw[..nul])
                        } else {
                            None
                        };
                        offset += total;

                        if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                            for &pid in state.panes.keys() {
                                triggered_panes.insert(pid);
                                reconcile_panes.entry(pid).or_insert(false);
                            }
                            continue;
                        }

                        if ev.mask & libc::IN_IGNORED != 0 {
                            if let Some(entry) = state.wds.remove(&ev.wd) {
                                let key = (entry.id, entry.is_dir);
                                if state.id_to_wd.get(&key) == Some(&ev.wd) {
                                    state.id_to_wd.remove(&key);
                                }
                                for pid in entry.panes {
                                    if let Some(p) = state.panes.get_mut(&pid) {
                                        if p.dir_wd == Some(ev.wd) {
                                            p.dir_wd = None;
                                        }
                                        p.discovery_dir_wds.retain(|&wd| wd != ev.wd);
                                        if p.file_wd == Some(ev.wd) {
                                            p.file_wd = None;
                                            p.file_id = None;
                                        }
                                        reconcile_panes.insert(pid, true);
                                    }
                                }
                            }
                            continue;
                        }

                        let Some(wd_entry) = state.wds.get(&ev.wd) else {
                            continue;
                        };
                        let is_dir = wd_entry.is_dir;
                        let panes_for_wd: Vec<PaneId> = wd_entry.panes.iter().copied().collect();

                        if !is_dir {
                            for pid in panes_for_wd {
                                triggered_panes.insert(pid);
                                if ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                                    state.detach_wd(ev.wd, pid);
                                    if let Some(p) = state.panes.get_mut(&pid) {
                                        p.file_wd = None;
                                        p.file_id = None;
                                    }
                                    reconcile_panes.entry(pid).or_insert(false);
                                }
                            }
                        } else if ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                            // Properly detach the moved/deleted directory WD from every pane so
                            // the stale kernel watch is released once no pane references it.
                            for pid in panes_for_wd {
                                state.detach_wd(ev.wd, pid);
                                let mut reopen_root = false;
                                if let Some(p) = state.panes.get_mut(&pid) {
                                    if p.dir_wd == Some(ev.wd) {
                                        p.dir_wd = None;
                                        reopen_root = true;
                                    }
                                    p.discovery_dir_wds.retain(|&wd| wd != ev.wd);
                                }
                                let entry = reconcile_panes.entry(pid).or_insert(false);
                                *entry |= reopen_root;
                            }
                        } else {
                            for pid in panes_for_wd {
                                let Some(p) = state.panes.get(&pid) else {
                                    continue;
                                };
                                if p.watching_ancestor {
                                    reconcile_panes.insert(pid, true);
                                    continue;
                                }
                                match &p.target {
                                    ValidatedTarget::DiscoveryDir(_) => {
                                        triggered_panes.insert(pid);
                                        reconcile_panes.entry(pid).or_insert(false);
                                    }
                                    ValidatedTarget::File(ft) => {
                                        let matches_name = name_bytes
                                            .is_none_or(|nm| nm == ft.file_name.as_bytes());
                                        if !matches_name {
                                            continue;
                                        }
                                        if ev.mask
                                            & (libc::IN_CREATE
                                                | libc::IN_MOVED_TO
                                                | libc::IN_MODIFY
                                                | libc::IN_CLOSE_WRITE
                                                | libc::IN_ATTRIB)
                                            != 0
                                        {
                                            if let Ok((dir_fd, _)) =
                                                open_dir_nofollow(&ft.parent_dir)
                                                && let Ok(st) = fstatat_nofollow(
                                                    dir_fd.as_raw_fd(),
                                                    &ft.file_name,
                                                )
                                                && (st.st_mode & libc::S_IFMT) == libc::S_IFREG
                                            {
                                                let new_id = FileId::from_stat(&st);
                                                if p.file_id != Some(new_id) {
                                                    reconcile_panes.entry(pid).or_insert(false);
                                                }
                                                triggered_panes.insert(pid);
                                            } else {
                                                reconcile_panes.entry(pid).or_insert(false);
                                            }
                                        } else if ev.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM)
                                            != 0
                                        {
                                            reconcile_panes.entry(pid).or_insert(false);
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Re-check shutdown/pending between reads so event storms never delay exit.
                    if shared.has_pending_or_shutdown() {
                        break;
                    }
                }
            }

            if shared.has_pending_or_shutdown() {
                drain_wake(wake_r_fd);
                let Some(seq) = state.apply_ops(&shared, &mut triggered_panes) else {
                    break;
                };
                processed_seq = Some(processed_seq.map_or(seq, |prev| prev.max(seq)));
            }

            for pid in state.pending_discovery_reconcile.drain() {
                reconcile_panes.entry(pid).or_insert(false);
                triggered_panes.insert(pid);
            }

            for (pid, force_reopen_dir) in reconcile_panes {
                if state.reconcile_pane(&shared, pid, force_reopen_dir, false) {
                    triggered_panes.insert(pid);
                }
            }

            shared
                .active_watches
                .store(state.total_wds(), Ordering::Release);
            shared
                .watched_panes
                .store(state.panes.len(), Ordering::Release);
            shared.has_pending_reconcile.store(
                !state.pending_discovery_reconcile.is_empty(),
                Ordering::Release,
            );

            for pid in triggered_panes {
                if state
                    .panes
                    .get(&pid)
                    .is_some_and(|p| p.token.is_valid_watch())
                {
                    (shared.on_event)(pid);
                }
            }

            // Acknowledge `processed_seq` AFTER all reconciliations and `on_event` callbacks from
            // this batch have executed so `flush()` / `watch_sync()` strictly happen-after them.
            if let Some(seq) = processed_seq {
                shared.mark_processed(seq, state.total_wds(), state.panes.len());
            }
        }
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
mod backend {
    use super::*;

    pub(super) fn run(shared: Arc<Shared>, wake_r: OwnedFd) {
        let wake_r_fd = wake_r.as_raw_fd();
        loop {
            let (shutdown, _ops, seq) = shared.drain_pending();
            shared.mark_processed(seq, 0, 0);
            if shutdown {
                break;
            }
            let mut pfd = libc::pollfd {
                fd: wake_r_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let _ = unsafe { libc::poll(&mut pfd, 1, -1) };
            drain_wake(wake_r_fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::symlink;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "thurm-twatch-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn watches_creation_of_missing_file() {
        let dir = temp_dir("lifecycle-create");
        let file_path = dir.join("session.jsonl");
        let cb_path = file_path.clone();
        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let contents = std::fs::read_to_string(&cb_path).unwrap_or_default();
                let _ = tx.send((pane_id, contents));
            }),
        );

        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();
        watcher.watch_sync(1, WatchSpec::File(file_path.clone()), &tok);
        assert_eq!(watcher.watched_pane_count(), 1);
        assert_eq!(watcher.active_watch_count(), 1);

        std::fs::write(&file_path, "{\"line\":1}\n").unwrap();
        let (pid, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(pid, 1);
        assert!(body.contains("\"line\":1"));

        watcher.flush();
        assert_eq!(watcher.active_watch_count(), 2);

        let off = lc.deactivate();
        watcher.unwatch(1, &off);
        watcher.flush();
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.active_watch_count(), 0);
        assert_eq!(watcher.tracked_state_count(), 0);

        watcher.shutdown();
        assert!(!watcher.is_running());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watches_in_place_append() {
        let dir = temp_dir("lifecycle-append");
        let file_path = dir.join("session.jsonl");
        std::fs::write(&file_path, "{\"line\":1}\n").unwrap();

        let cb_path = file_path.clone();
        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let contents = std::fs::read_to_string(&cb_path).unwrap_or_default();
                let _ = tx.send((pane_id, contents));
            }),
        );

        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();
        watcher.watch_sync(1, WatchSpec::File(file_path.clone()), &tok);
        assert_eq!(watcher.active_watch_count(), 2);

        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&file_path)
                .unwrap();
            writeln!(f, "{{\"line\":2}}").unwrap();
        }
        let (pid, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(pid, 1);
        assert!(body.contains("\"line\":2"));

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watches_atomic_rotation_and_post_rotation_append() {
        let dir = temp_dir("lifecycle-rotate");
        let file_path = dir.join("session.jsonl");
        let tmp_path = dir.join("session.jsonl.tmp");
        std::fs::write(&file_path, "{\"line\":1}\n").unwrap();
        std::fs::write(&tmp_path, "{\"line\":3}\n").unwrap();

        let cb_path = file_path.clone();
        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let contents = std::fs::read_to_string(&cb_path).unwrap_or_default();
                let _ = tx.send((pane_id, contents));
            }),
        );

        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();
        watcher.watch_sync(1, WatchSpec::File(file_path.clone()), &tok);
        assert_eq!(watcher.active_watch_count(), 2);

        // Atomic rotation via rename(tmp, file_path) with zero prior writes on this watcher.
        std::fs::rename(&tmp_path, &file_path).unwrap();
        let (pid, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(pid, 1);
        assert!(body.contains("\"line\":3"));

        // `flush()` performs two wake round-trips, guaranteeing every kernel event, inode
        // reconciliation, and callback from the rotation has completed before returning.
        watcher.flush();
        while rx.try_recv().is_ok() {}
        assert!(rx.try_recv().is_err());

        // Append on the rotated replacement inode must produce a fresh native callback.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&file_path)
                .unwrap();
            writeln!(f, "{{\"line\":4}}").unwrap();
        }
        let (pid, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(pid, 1);
        assert!(body.contains("\"line\":4"));

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reinstalls_same_path_watch_when_lifecycle_advances_before_unwatch() {
        let dir = temp_dir("epoch-resub");
        let file_path = dir.join("session.jsonl");
        std::fs::write(&file_path, "init\n").unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );

        // Epoch 1: install initial watch on `file_path`.
        let lc = Arc::new(WatchLifecycle::new());
        let tok1 = lc.activate();
        watcher.watch_sync(1, WatchSpec::File(file_path.clone()), &tok1);
        assert_eq!(watcher.watched_pane_count(), 1);

        // Departing subscriber deactivates the lifecycle, and a new subscriber activates a fresh
        // epoch and calls `watch_sync` for the EXACT same path BEFORE the old `unwatch` arrives.
        let tok_off = lc.deactivate();
        let tok2 = lc.activate();
        watcher.watch_sync(1, WatchSpec::File(file_path.clone()), &tok2);

        // Delayed stale `unwatch` from the departing subscriber must be ignored.
        watcher.unwatch(1, &tok_off);
        watcher.flush();
        while rx.try_recv().is_ok() {}

        // Append must fire a native callback under epoch 2 (not be suppressed by stale epoch 1).
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&file_path)
                .unwrap();
            writeln!(f, "epoch-2-write").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        // Same invariant holds for `watch_refresh`: advancing to epoch 3 without unwatch must
        // replace the backend token rather than deduplicating on path alone.
        let tok_off2 = lc.deactivate();
        let tok3 = lc.activate();
        watcher.watch_refresh(1, WatchSpec::File(file_path.clone()), &tok3);
        watcher.unwatch(1, &tok_off2);
        watcher.flush();
        while rx.try_recv().is_ok() {}
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&file_path)
                .unwrap();
            writeln!(f, "epoch-3-write").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reattaches_discovery_chain_when_sibling_day_appears_during_setup() {
        let dir = temp_dir("discovery-setup-race");
        let sessions = dir.join("sessions");
        let yesterday = sessions.join("2026").join("04").join("09");
        let today = sessions.join("2026").join("04").join("10");
        std::fs::create_dir_all(&yesterday).unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );

        // Inject sibling day directory creation RIGHT AFTER the initial `newest_discovery_chain`
        // scan and BEFORE `2026/04` is registered on kqueue/inotify.
        let today_for_hook = today.clone();
        let created_once = Arc::new(AtomicBool::new(false));
        watcher.set_after_discovery_scan_hook(Some(Arc::new(move |_| {
            if !created_once.swap(true, Ordering::AcqRel) {
                std::fs::create_dir_all(&today_for_hook).unwrap();
            }
        })));

        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();
        watcher.watch_sync(1, WatchSpec::DiscoveryDir(sessions.clone()), &tok);
        watcher.set_after_discovery_scan_hook(None);

        // Setup must detect the chain change, fire the initial callback, AND reattach its watches
        // onto `2026/04/10`.
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        watcher.flush();
        while rx.try_recv().is_ok() {}

        // Without calling `watch_refresh` or touching the watcher, create a rollout file inside
        // the already-existing `2026/04/10` directory: native watch must fire immediately.
        let rollout = today.join("rollout-late.jsonl");
        std::fs::write(&rollout, "{\"ok\":true}\n").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retries_discovery_chain_across_iterations_after_final_mismatch() {
        let dir = temp_dir("discovery-final-mismatch");
        let sessions = dir.join("sessions");
        let month = sessions.join("2026").join("04");
        std::fs::create_dir_all(month.join("09")).unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );

        // Create a newer day directory on EACH of the first `MAX_DISCOVERY_ATTACH_RETRIES + 1`
        // scans (10, 11, 12, 13) so the final inline retry STILL observes a mismatch and must
        // schedule a follow-up backend reconciliation iteration to converge onto day 13.
        let month_for_hook = month.clone();
        let step = Arc::new(AtomicUsize::new(0));
        watcher.set_after_discovery_scan_hook(Some(Arc::new(move |_| {
            let n = step.fetch_add(1, Ordering::AcqRel);
            if n <= MAX_DISCOVERY_ATTACH_RETRIES {
                let day = format!("{:02}", 10 + n);
                std::fs::create_dir_all(month_for_hook.join(day)).unwrap();
            }
        })));

        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();
        watcher.watch_sync(1, WatchSpec::DiscoveryDir(sessions.clone()), &tok);
        // Wait for the follow-up backend reconciliation iteration to converge onto day 13 and
        // complete all setup callbacks.
        watcher.flush();
        watcher.set_after_discovery_scan_hook(None);
        assert_eq!(rx.try_recv().unwrap(), 1);
        while rx.try_recv().is_ok() {}

        // Without calling `watch_refresh`, write a rollout inside the final day directory (13):
        // the converged native watch must fire immediately.
        let final_day = month.join(format!("{:02}", 10 + MAX_DISCOVERY_ATTACH_RETRIES));
        let rollout = final_day.join("rollout-converged.jsonl");
        std::fs::write(&rollout, "{\"ok\":true}\n").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_descriptor_cap_and_keeps_evicted_on_refresh_fallback() {
        let dir = temp_dir("cap");
        let (tx, rx) = crossbeam_channel::unbounded();
        let d1 = dir.join("d1");
        let d2 = dir.join("d2");
        let d3 = dir.join("d3");
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();
        std::fs::create_dir_all(&d3).unwrap();
        let f1 = d1.join("t.jsonl");
        let f2 = d2.join("t.jsonl");
        let f3 = d3.join("t.jsonl");
        std::fs::write(&f1, "1\n").unwrap();
        std::fs::write(&f2, "2\n").unwrap();
        std::fs::write(&f3, "3\n").unwrap();

        let watcher = TranscriptWatcher::new(
            4,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );
        let lc1 = Arc::new(WatchLifecycle::new());
        let lc2 = Arc::new(WatchLifecycle::new());
        let lc3 = Arc::new(WatchLifecycle::new());
        let t1 = lc1.activate();
        let t2 = lc2.activate();
        let t3 = lc3.activate();
        watcher.watch_sync(1, WatchSpec::File(f1.clone()), &t1);
        watcher.watch_sync(2, WatchSpec::File(f2.clone()), &t2);
        assert_eq!(watcher.watched_pane_count(), 2);
        assert_eq!(watcher.active_watch_count(), 4);

        // Explicit admission for pane 3 evicts oldest (pane 1).
        watcher.watch_sync(3, WatchSpec::File(f3.clone()), &t3);
        assert_eq!(watcher.watched_pane_count(), 2);
        assert!(watcher.active_watch_count() <= 4);

        // Repeated monitor-style refreshes for evicted pane 1 must NOT thrash panes 2 & 3.
        for _ in 0..5 {
            watcher.watch_refresh(1, WatchSpec::File(f1.clone()), &t1);
        }
        watcher.flush();

        while rx.try_recv().is_ok() {}
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&f1).unwrap();
            writeln!(f, "evicted").unwrap();
        }
        assert!(rx.recv_timeout(Duration::from_millis(60)).is_err());

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&f2).unwrap();
            writeln!(f, "still-watched-2").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&f3).unwrap();
            writeln!(f, "still-watched-3").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 3);

        // Once pane 2 unwatches and opens capacity, pane 1 can be promoted on refresh.
        let t2_off = lc2.deactivate();
        watcher.unwatch(2, &t2_off);
        watcher.flush();
        watcher.watch_refresh(1, WatchSpec::File(f1.clone()), &t1);
        watcher.flush();
        assert_eq!(watcher.watched_pane_count(), 2);
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&f1).unwrap();
            writeln!(f, "re-admitted").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        watcher.shutdown();
        assert!(!watcher.is_running());
        assert_eq!(watcher.active_watch_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batched_registrations_apply_in_request_order() {
        let dir = temp_dir("batch-order");
        let mut files = Vec::new();
        for i in 1..=6u64 {
            let sub = dir.join(format!("p{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            let f = sub.join("t.jsonl");
            std::fs::write(&f, "init\n").unwrap();
            files.push((i, f, Arc::new(WatchLifecycle::new())));
        }

        let (tx, rx) = crossbeam_channel::unbounded();
        // Cap = 2 FDs (1 pane). Pause watcher thread before draining by holding a hook on pane 1.
        let watcher = TranscriptWatcher::new(
            2,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        watcher.set_before_dir_register_hook(Some(Arc::new(move |pid| {
            if pid == 1 {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
        })));

        let tok1 = files[0].2.activate();
        watcher.watch(1, WatchSpec::File(files[0].1.clone()), &tok1);
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Batch panes 2..=6 while worker is paused on pane 1; pane 6 (newest) must survive!
        for (pid, path, lc) in &files[1..] {
            let tok = lc.activate();
            watcher.watch(*pid, WatchSpec::File(path.clone()), &tok);
        }
        let _ = release_tx.send(());
        watcher.flush();
        watcher.set_before_dir_register_hook(None);

        assert_eq!(watcher.watched_pane_count(), 1);
        while rx.try_recv().is_ok() {}
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&files[5].1)
                .unwrap();
            writeln!(f, "newest-wins").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 6);

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_sync_waits_for_pending_same_path_watch() {
        let dir = temp_dir("sync-same");
        let file = dir.join("t.jsonl");
        std::fs::write(&file, "init\n").unwrap();
        let watcher = Arc::new(TranscriptWatcher::new(8, Arc::new(|_| {})));
        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();

        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        watcher.set_before_dir_register_hook(Some(Arc::new(move |_| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        })));

        // Async watch starts installation and pauses inside the worker.
        watcher.watch(1, WatchSpec::File(file.clone()), &tok);
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // A concurrent watch_sync for the EXACT same path must wait until installation finishes.
        let w2 = Arc::clone(&watcher);
        let f2 = file.clone();
        let tok2 = tok.clone();
        let done = Arc::new(AtomicBool::new(false));
        let done2 = Arc::clone(&done);
        let t = std::thread::spawn(move || {
            w2.watch_sync(1, WatchSpec::File(f2), &tok2);
            done2.store(true, Ordering::Release);
        });

        std::thread::sleep(Duration::from_millis(20));
        assert!(
            !done.load(Ordering::Acquire),
            "watch_sync must wait for pending identical watch instead of returning early"
        );
        let _ = release_tx.send(());
        t.join().unwrap();
        assert!(done.load(Ordering::Acquire));
        assert_eq!(watcher.watched_pane_count(), 1);

        watcher.set_before_dir_register_hook(None);
        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovers_after_backend_init_failure() {
        let dir = temp_dir("recover");
        let file = dir.join("t.jsonl");
        std::fs::write(&file, "init\n").unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            8,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );
        watcher.inject_init_failure_once();
        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();

        // First registration hits the injected backend init failure and worker exits.
        watcher.watch_sync(1, WatchSpec::File(file.clone()), &tok);
        let deadline = Instant::now() + Duration::from_secs(2);
        while watcher.is_running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!watcher.is_running());

        // Subsequent registration for the SAME pane and path must restart the worker and watch.
        watcher.watch_sync(1, WatchSpec::File(file.clone()), &tok);
        assert!(watcher.is_running());
        assert_eq!(watcher.watched_pane_count(), 1);

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
            writeln!(f, "recovered").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        watcher.shutdown();
        assert!(!watcher.is_running());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopens_dir_watch_when_parent_moves() {
        let dir = temp_dir("dir-move");
        let parent = dir.join("active");
        let moved = dir.join("moved");
        std::fs::create_dir_all(&parent).unwrap();
        let file = parent.join("session.jsonl");
        std::fs::write(&file, "old\n").unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );
        let lc = Arc::new(WatchLifecycle::new());
        let tok1 = lc.activate();
        watcher.watch_sync(1, WatchSpec::File(file.clone()), &tok1);
        while rx.try_recv().is_ok() {}

        // Move parent directory away (keeping links > 0) and recreate it at the same path.
        std::fs::rename(&parent, &moved).unwrap();
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::write(&file, "new-dir-line-1\n").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        while rx.try_recv().is_ok() {}

        // A later append in the recreated directory must still fire an event.
        watcher.flush();
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
            writeln!(f, "new-dir-line-2").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        // Unwatch must release every watch descriptor cleanly (including on Linux IN_MOVE_SELF).
        let tok2 = lc.deactivate();
        watcher.unwatch(1, &tok2);
        watcher.flush();
        assert_eq!(watcher.active_watch_count(), 0);
        assert_eq!(watcher.watched_pane_count(), 0);

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catches_file_created_between_probe_and_dir_registration() {
        let dir = temp_dir("install-gap");
        let file = dir.join("gap.jsonl");
        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );
        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();

        let file_for_hook = file.clone();
        watcher.set_before_dir_register_hook(Some(Arc::new(move |_| {
            std::fs::write(&file_for_hook, "{\"created\":\"in-gap\"}\n").unwrap();
        })));

        // File does not exist before watch_sync, and is created by the hook right before
        // dir watch registration: post-registration recheck must attach the file watch and fire.
        watcher.watch_sync(1, WatchSpec::File(file.clone()), &tok);
        watcher.set_before_dir_register_hook(None);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        assert_eq!(watcher.active_watch_count(), 2);

        // Subsequent append must also fire on the newly attached file watch.
        while rx.try_recv().is_ok() {}
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
            writeln!(f, "{{\"line\":2}}").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ordered_revisions_reject_stale_watch_after_unwatch() {
        let dir = temp_dir("rev-order");
        let file = dir.join("rev.jsonl");
        std::fs::write(&file, "init\n").unwrap();
        let watcher = TranscriptWatcher::new(8, Arc::new(|_| {}));
        let lc = Arc::new(WatchLifecycle::new());

        let tok_watch = lc.activate();
        watcher.watch_sync(1, WatchSpec::File(file.clone()), &tok_watch);
        assert_eq!(watcher.watched_pane_count(), 1);

        // Newer unwatch removes the watch.
        let tok_unwatch = lc.deactivate();
        watcher.unwatch(1, &tok_unwatch);
        watcher.flush();
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.tracked_state_count(), 0);

        // Stale watch token must be ignored without installing or retaining state.
        watcher.watch_sync(1, WatchSpec::File(file.clone()), &tok_watch);
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.active_watch_count(), 0);
        assert_eq!(watcher.tracked_state_count(), 0);

        // Fresh subscribe succeeds, and stale unwatch is ignored.
        let tok_resub = lc.activate();
        watcher.watch_sync(1, WatchSpec::File(file.clone()), &tok_resub);
        assert_eq!(watcher.watched_pane_count(), 1);
        watcher.unwatch(1, &tok_unwatch);
        watcher.flush();
        assert_eq!(watcher.watched_pane_count(), 1);

        // Permanent retirement reclaims all watcher state and rejects delayed watches.
        let tok_retired = lc.retire();
        watcher.unwatch(1, &tok_retired);
        watcher.flush();
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.tracked_state_count(), 0);
        watcher.watch_sync(1, WatchSpec::File(file), &tok_resub);
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.tracked_state_count(), 0);

        // Unwatching a never-watched pane inserts zero state into the watcher.
        let never_watched_lc = Arc::new(WatchLifecycle::new());
        let never_retired = never_watched_lc.retire();
        watcher.unwatch(999, &never_retired);
        assert_eq!(watcher.tracked_state_count(), 0);

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_watch_uses_single_slot_without_evicting_existing_pane() {
        let dir = temp_dir("single-slot");
        let d1 = dir.join("p1");
        let d2 = dir.join("p2");
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();
        let existing = d1.join("existing.jsonl");
        std::fs::write(&existing, "init\n").unwrap();
        let missing = d2.join("not-yet-created.jsonl");

        let (tx, rx) = crossbeam_channel::unbounded();
        // Cap = 3: pane 1 takes 2 slots (dir + file), leaving 1 slot for pane 2's missing file.
        let watcher = TranscriptWatcher::new(
            3,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );
        let lc1 = Arc::new(WatchLifecycle::new());
        let lc2 = Arc::new(WatchLifecycle::new());
        let t1 = lc1.activate();
        let t2 = lc2.activate();

        watcher.watch_sync(1, WatchSpec::File(existing.clone()), &t1);
        assert_eq!(watcher.watched_pane_count(), 1);
        assert_eq!(watcher.active_watch_count(), 2);

        watcher.watch_sync(2, WatchSpec::File(missing.clone()), &t2);
        assert_eq!(
            watcher.watched_pane_count(),
            2,
            "missing-file watch needs only 1 dir slot and must not evict pane 1"
        );
        assert_eq!(watcher.active_watch_count(), 3);

        // Pane 1's existing file must still emit events.
        while rx.try_recv().is_ok() {}
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&existing)
                .unwrap();
            writeln!(f, "still-alive").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        // Pane 2's missing file creation must also emit an event.
        while rx.try_recv().is_ok() {}
        std::fs::write(&missing, "appeared\n").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovery_dir_watches_intermediate_date_chain_for_sibling_day_rollover() {
        let dir = temp_dir("discovery-chain");
        let sessions = dir.join("sessions");
        let yesterday = sessions.join("2026").join("04").join("09");
        std::fs::create_dir_all(&yesterday).unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );
        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();

        watcher.watch_sync(1, WatchSpec::DiscoveryDir(sessions.clone()), &tok);
        assert_eq!(watcher.watched_pane_count(), 1);
        // sessions/, 2026/, 2026/04/, and 2026/04/09/ must all be watched.
        assert_eq!(watcher.active_watch_count(), 4);
        watcher.flush();
        while rx.try_recv().is_ok() {}

        // Creating a new sibling day directory (2026/04/10) modifies intermediate 2026/04/.
        let today = sessions.join("2026").join("04").join("10");
        std::fs::create_dir_all(&today).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        watcher.flush();
        while rx.recv_timeout(Duration::from_millis(25)).is_ok() {}

        // After reconciling onto 2026/04/10, creating a rollout file inside today fires too.
        let rollout = today.join("rollout-new-day.jsonl");
        std::fs::write(&rollout, "{\"ok\":true}\n").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_refresh_retries_after_transient_kernel_watch_error() {
        let dir = temp_dir("transient-err");
        let file = dir.join("retry.jsonl");
        std::fs::write(&file, "init\n").unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            8,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );
        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();

        watcher.inject_add_watch_failure_once();
        watcher.watch_sync(1, WatchSpec::File(file.clone()), &tok);
        assert_eq!(
            watcher.watched_pane_count(),
            0,
            "injected kernel watch failure should not register the pane"
        );
        assert_eq!(
            watcher.tracked_state_count(),
            0,
            "kernel watch failure must clear desired without marking pane capacity-evicted"
        );

        // Next background watch_refresh for the exact same spec must retry and succeed.
        watcher.watch_refresh(1, WatchSpec::File(file.clone()), &tok);
        watcher.flush();
        assert_eq!(watcher.watched_pane_count(), 1);

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
            writeln!(f, "after-retry").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_from_callback_thread_does_not_deadlock() {
        let dir = temp_dir("self-shutdown");
        let file = dir.join("self.jsonl");
        std::fs::write(&file, "init\n").unwrap();

        let holder: Arc<Mutex<Option<Arc<TranscriptWatcher>>>> = Arc::new(Mutex::new(None));
        let holder_cb = Arc::clone(&holder);
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let watcher = Arc::new(TranscriptWatcher::new(
            8,
            Arc::new(move |_| {
                if let Some(w) = holder_cb.lock().take() {
                    w.shutdown();
                    let _ = done_tx.send(());
                }
            }),
        ));
        *holder.lock() = Some(Arc::clone(&watcher));
        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();
        watcher.watch_sync(1, WatchSpec::File(file.clone()), &tok);

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
            writeln!(f, "trigger").unwrap();
        }
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while watcher.is_running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!watcher.is_running());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_symlinks_via_o_nofollow() {
        let dir = temp_dir("symlink");
        let real_file = dir.join("real.jsonl");
        std::fs::write(&real_file, "real\n").unwrap();
        let link_file = dir.join("link.jsonl");
        symlink(&real_file, &link_file).unwrap();

        let real_dir = dir.join("real_sub");
        std::fs::create_dir_all(&real_dir).unwrap();
        let nested_file = real_dir.join("nested.jsonl");
        std::fs::write(&nested_file, "nested\n").unwrap();
        let link_dir = dir.join("link_sub");
        symlink(&real_dir, &link_dir).unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );

        let lc10 = Arc::new(WatchLifecycle::new());
        let lc11 = Arc::new(WatchLifecycle::new());
        let lc12 = Arc::new(WatchLifecycle::new());
        let lc13 = Arc::new(WatchLifecycle::new());
        let t10 = lc10.activate();
        let t11 = lc11.activate();
        let t12 = lc12.activate();
        let t13 = lc13.activate();

        watcher.watch_sync(10, WatchSpec::File(link_file), &t10);
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.active_watch_count(), 0);

        watcher.watch_sync(11, WatchSpec::File(link_dir.join("nested.jsonl")), &t11);
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.active_watch_count(), 0);

        watcher.watch_sync(
            12,
            WatchSpec::File(PathBuf::from("relative/transcript.jsonl")),
            &t12,
        );
        watcher.watch_sync(13, WatchSpec::File(dir.join("../escape.jsonl")), &t13);
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.active_watch_count(), 0);

        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&real_file)
                .unwrap();
            writeln!(f, "update").unwrap();
        }
        assert!(rx.recv_timeout(Duration::from_millis(60)).is_err());

        watcher.shutdown();
        assert!(!watcher.is_running());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_shutdown_without_watches_and_after_active_watches() {
        let dir = temp_dir("shutdown");
        let file = dir.join("t.jsonl");
        std::fs::write(&file, "hello\n").unwrap();

        let idle = TranscriptWatcher::new(8, Arc::new(|_| {}));
        assert!(!idle.is_running());
        idle.shutdown();
        assert!(!idle.is_running());

        let active = TranscriptWatcher::new(8, Arc::new(|_| {}));
        let lc1 = Arc::new(WatchLifecycle::new());
        let lc2 = Arc::new(WatchLifecycle::new());
        let t1 = lc1.activate();
        let t2 = lc2.activate();
        active.watch_sync(1, WatchSpec::File(file), &t1);
        assert!(active.is_running());
        assert_eq!(active.active_watch_count(), 2);
        active.shutdown();
        assert!(!active.is_running());
        assert_eq!(active.active_watch_count(), 0);
        assert_eq!(active.watched_pane_count(), 0);

        active.watch_sync(2, WatchSpec::File(dir.join("after.jsonl")), &t2);
        assert!(!active.is_running());
        assert_eq!(active.active_watch_count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watches_nested_directory_creation_and_rejects_live_symlink_swap() {
        let dir = temp_dir("nested-swap");
        let nested_dir = dir.join("brain").join("logs");
        let target_file = nested_dir.join("transcript.jsonl");
        let secret_file = dir.join("secret.jsonl");
        std::fs::write(&secret_file, "secret\n").unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );
        let lc = Arc::new(WatchLifecycle::new());
        let tok = lc.activate();

        watcher.watch_sync(7, WatchSpec::File(target_file.clone()), &tok);
        assert_eq!(watcher.watched_pane_count(), 1);
        assert_eq!(watcher.active_watch_count(), 1);

        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::write(&target_file, "{\"line\":1}\n").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 7);
        while rx.try_recv().is_ok() {}

        std::fs::remove_file(&target_file).unwrap();
        symlink(&secret_file, &target_file).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        while rx.try_recv().is_ok() {}
        watcher.flush();
        assert_eq!(watcher.active_watch_count(), 1);

        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&secret_file)
                .unwrap();
            writeln!(f, "leaked").unwrap();
        }
        assert!(rx.recv_timeout(Duration::from_millis(60)).is_err());

        watcher.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_shared_wd_reuse_at_cap_and_bounded_shutdown() {
        let dir = temp_dir("linux-shared");
        let file = dir.join("shared.jsonl");
        std::fs::write(&file, "init\n").unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        // Cap = 2 WDs (dir + file). Two panes watching the exact same transcript must share both
        // WDs without evicting pane 1.
        let watcher = TranscriptWatcher::new(
            2,
            Arc::new(move |pane_id| {
                let _ = tx.send(pane_id);
            }),
        );
        let lc1 = Arc::new(WatchLifecycle::new());
        let lc2 = Arc::new(WatchLifecycle::new());
        let t1 = lc1.activate();
        let t2 = lc2.activate();
        watcher.watch_sync(1, WatchSpec::File(file.clone()), &t1);
        watcher.watch_sync(2, WatchSpec::File(file.clone()), &t2);
        assert_eq!(watcher.watched_pane_count(), 2);
        assert_eq!(watcher.active_watch_count(), 2);

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
            writeln!(f, "both").unwrap();
        }
        let mut seen = HashSet::new();
        for _ in 0..2 {
            seen.insert(rx.recv_timeout(Duration::from_secs(2)).unwrap());
        }
        assert!(seen.contains(&1) && seen.contains(&2));

        // Continuous event storm must not block shutdown.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let dir_bg = dir.clone();
        let storm = std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop_bg.load(Ordering::Acquire) {
                let _ = std::fs::write(dir_bg.join(format!("noise-{}.tmp", i % 4)), "x");
                i = i.wrapping_add(1);
            }
        });
        let t0 = Instant::now();
        watcher.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(2));
        stop.store(true, Ordering::Release);
        let _ = storm.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
