//! OS-native filesystem watcher for active subscribed agent transcripts.
//!
//! Uses `kqueue` (`EVFILT_VNODE`) on macOS/BSD and `inotify` on Linux directly via `libc` with
//! no extra crates. Watches only panes with active `agent_subscribers`, enforces a strict
//! descriptor cap, rejects symlinks and non-regular targets via `O_NOFOLLOW` + `fstat`, and shuts
//! down cleanly through a non-blocking wake pipe.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use thurm_proto::PaneId;

/// Default hard cap on open watch descriptors (FDs on kqueue, watch descriptors on inotify).
pub const DEFAULT_MAX_WATCH_FDS: usize = 128;

/// Maximum parent-directory hops upward when a transcript's parent directory does not exist yet.
const MAX_ANCESTOR_WALK: usize = 4;

/// Maximum time `watch_sync` waits for the watcher thread to finish registering a command.
const SYNC_WAIT_TIMEOUT: Duration = Duration::from_millis(100);

type EventCallback = Arc<dyn Fn(PaneId) + Send + Sync>;

/// Validated absolute file target (no `..`, normal file name, no interior NULs).
#[derive(Clone, Debug, PartialEq, Eq)]
struct WatchTarget {
    file_path: PathBuf,
    parent_dir: PathBuf,
    file_name: CString,
}

impl WatchTarget {
    fn new(path: &Path) -> Option<Self> {
        if !path.is_absolute() {
            return None;
        }
        for comp in path.components() {
            if matches!(comp, Component::ParentDir) {
                return None;
            }
        }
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
        Some(Self {
            file_path: path.to_path_buf(),
            parent_dir,
            file_name,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

fn open_dir_nofollow(dir: &Path) -> std::io::Result<OwnedFd> {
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
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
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

enum OpenDirResult {
    /// Opened the exact parent directory (`watching_ancestor = false`) or a nearest existing
    /// ancestor (`watching_ancestor = true`).
    Opened {
        fd: OwnedFd,
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        path: PathBuf,
        watching_ancestor: bool,
    },
    /// Rejected due to symlink (`ELOOP`), non-directory, permission error, or missing ancestor.
    Rejected,
}

fn open_target_dir(parent_dir: &Path) -> OpenDirResult {
    match open_dir_nofollow(parent_dir) {
        Ok(fd) => OpenDirResult::Opened {
            fd,
            path: parent_dir.to_path_buf(),
            watching_ancestor: false,
        },
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut cur = parent_dir;
            for _ in 0..MAX_ANCESTOR_WALK {
                let Some(next) = cur.parent() else {
                    break;
                };
                // Never watch filesystem root `/`.
                if next.parent().is_none() {
                    break;
                }
                match open_dir_nofollow(next) {
                    Ok(fd) => {
                        return OpenDirResult::Opened {
                            fd,
                            path: next.to_path_buf(),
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

fn make_wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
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
    Watch { target: WatchTarget, generation: u64 },
    Unwatch,
}

struct SharedInner {
    desired: HashMap<PaneId, (PathBuf, u64)>,
    pending: HashMap<PaneId, PendingOp>,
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
    max_watches: usize,
    on_event: EventCallback,
}

impl Shared {
    fn clear_evicted_desired(&self, pane: PaneId, generation: u64) {
        let mut inner = self.inner.lock();
        if inner
            .desired
            .get(&pane)
            .is_some_and(|(_, g)| *g == generation)
        {
            inner.desired.remove(&pane);
        }
    }

    fn drain_pending(&self) -> (bool, Vec<(PaneId, PendingOp)>, u64) {
        let mut inner = self.inner.lock();
        let shutdown = inner.shutdown;
        let ops: Vec<(PaneId, PendingOp)> = inner.pending.drain().collect();
        let seq = inner.next_seq;
        (shutdown, ops, seq)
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
                max_watches,
                on_event,
            }),
            thread: Mutex::new(None),
        }
    }

    /// Register or update the watched transcript path for `pane`.
    /// Fast-path no-op when `path` is already watched for `pane`.
    pub fn watch(&self, pane: PaneId, path: PathBuf) {
        let _ = self.watch_inner(pane, path);
    }

    /// Register or update the watched transcript path for `pane` and wait briefly until the
    /// watcher thread has installed the OS watch (bounded by [`SYNC_WAIT_TIMEOUT`]).
    pub fn watch_sync(&self, pane: PaneId, path: PathBuf) {
        if let Some(seq) = self.watch_inner(pane, path) {
            self.wait_for_seq(seq);
        }
    }

    fn watch_inner(&self, pane: PaneId, path: PathBuf) -> Option<u64> {
        if self.shared.max_watches == 0 {
            return None;
        }
        let Some(target) = WatchTarget::new(&path) else {
            self.unwatch(pane);
            return None;
        };
        let (seq, need_spawn) = {
            let mut inner = self.shared.inner.lock();
            if inner.shutdown {
                return None;
            }
            if inner
                .desired
                .get(&pane)
                .is_some_and(|(existing, _)| existing == &path)
            {
                return None;
            }
            inner.next_gen = inner.next_gen.wrapping_add(1);
            let generation = inner.next_gen;
            inner.next_seq = inner.next_seq.wrapping_add(1);
            let seq = inner.next_seq;
            inner.desired.insert(pane, (path, generation));
            inner
                .pending
                .insert(pane, PendingOp::Watch { target, generation });
            let need_spawn = inner.wake_w.is_none();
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

    /// Remove any watch associated with `pane` and close its FDs.
    pub fn unwatch(&self, pane: PaneId) {
        let mut inner = self.shared.inner.lock();
        if inner.shutdown {
            return;
        }
        let removed_desired = inner.desired.remove(&pane).is_some();
        let had_pending = inner.pending.contains_key(&pane);
        if !removed_desired && !had_pending {
            return;
        }
        inner.next_seq = inner.next_seq.wrapping_add(1);
        inner.pending.insert(pane, PendingOp::Unwatch);
        write_wake(inner.wake_w.as_ref());
    }

    /// Stop the watcher thread (if running), release all watched FDs, and close the wake pipe.
    pub fn shutdown(&self) {
        {
            let mut inner = self.shared.inner.lock();
            inner.shutdown = true;
            inner.desired.clear();
            inner.pending.clear();
            write_wake(inner.wake_w.as_ref());
            self.shared.processed_cv.notify_all();
        }
        let handle = self.thread.lock().take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        let mut inner = self.shared.inner.lock();
        inner.wake_w = None;
        self.shared.active_watches.store(0, Ordering::Release);
        self.shared.watched_panes.store(0, Ordering::Release);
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

    /// Wait until all pending watch/unwatch operations submitted so far have been processed.
    #[cfg(test)]
    pub fn flush(&self) {
        let seq = {
            let inner = self.shared.inner.lock();
            if inner.shutdown || inner.wake_w.is_none() {
                return;
            }
            write_wake(inner.wake_w.as_ref());
            inner.next_seq
        };
        self.wait_for_seq(seq);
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
        if guard.is_some() {
            let inner = self.shared.inner.lock();
            write_wake(inner.wake_w.as_ref());
            return true;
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
                        self.0.processed_cv.notify_all();
                    }
                }
                let _guard = RunningGuard(Arc::clone(&shared));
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
        File,
    }

    struct WatchedPane {
        target: WatchTarget,
        generation: u64,
        order: u64,
        dir_fd: Option<OwnedFd>,
        watching_ancestor: bool,
        file_fd: Option<OwnedFd>,
        file_id: Option<FileId>,
    }

    impl WatchedPane {
        fn fd_count(&self) -> usize {
            usize::from(self.dir_fd.is_some()) + usize::from(self.file_fd.is_some())
        }
    }

    struct KqueueState {
        kq: OwnedFd,
        panes: HashMap<PaneId, WatchedPane>,
        fd_index: HashMap<RawFd, (PaneId, WatchRole)>,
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
                next_order: 0,
                max_watches,
            })
        }

        fn total_fds(&self) -> usize {
            self.fd_index.len()
        }

        fn register_vnode(&self, fd: RawFd, fflags: u32) -> std::io::Result<()> {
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

        fn remove_pane(&mut self, pane: PaneId) -> Option<u64> {
            let entry = self.panes.remove(&pane)?;
            if let Some(fd) = entry.dir_fd {
                self.fd_index.remove(&fd.as_raw_fd());
                drop(fd);
            }
            if let Some(fd) = entry.file_fd {
                self.fd_index.remove(&fd.as_raw_fd());
                drop(fd);
            }
            Some(entry.generation)
        }

        fn evict_oldest_other(&mut self, shared: &Shared, keep_pane: PaneId) -> bool {
            let oldest = self
                .panes
                .iter()
                .filter(|&(&id, _)| id != keep_pane)
                .min_by_key(|(_, p)| p.order)
                .map(|(&id, _)| id);
            if let Some(victim) = oldest {
                if let Some(generation) = self.remove_pane(victim) {
                    shared.clear_evicted_desired(victim, generation);
                }
                true
            } else {
                false
            }
        }

        fn ensure_capacity(&mut self, shared: &Shared, keep_pane: PaneId, needed: usize) -> usize {
            if self.max_watches == 0 {
                return 0;
            }
            while self.total_fds() + needed > self.max_watches {
                if !self.evict_oldest_other(shared, keep_pane) {
                    break;
                }
            }
            self.max_watches.saturating_sub(self.total_fds())
        }

        fn install_watch(
            &mut self,
            shared: &Shared,
            pane: PaneId,
            target: WatchTarget,
            generation: u64,
        ) {
            self.remove_pane(pane);
            if self.max_watches == 0 {
                shared.clear_evicted_desired(pane, generation);
                return;
            }
            let OpenDirResult::Opened {
                fd: dir_fd,
                watching_ancestor,
                ..
            } = open_target_dir(&target.parent_dir)
            else {
                shared.clear_evicted_desired(pane, generation);
                return;
            };

            let file_result = if watching_ancestor {
                OpenFileOutcome::Missing
            } else {
                try_open_regular_file(dir_fd.as_raw_fd(), &target.file_name)
            };

            let (file_fd, file_id) = match file_result {
                OpenFileOutcome::Opened(fd, id) => (Some(fd), Some(id)),
                OpenFileOutcome::Missing => (None, None),
                OpenFileOutcome::Rejected => {
                    shared.clear_evicted_desired(pane, generation);
                    return;
                }
            };

            let desired_fds = 1 + usize::from(file_fd.is_some());
            let avail = self.ensure_capacity(shared, pane, desired_fds);
            if avail == 0 {
                shared.clear_evicted_desired(pane, generation);
                return;
            }

            // If cap is 1 and the file already exists, prefer watching the file directly so
            // appends trigger immediately; otherwise watch the directory.
            let (chosen_dir, chosen_file, chosen_id) = if avail == 1 && file_fd.is_some() {
                (None, file_fd, file_id)
            } else if avail == 1 {
                (Some(dir_fd), None, None)
            } else {
                (Some(dir_fd), file_fd, file_id)
            };

            let mut installed_dir = None;
            if let Some(dfd) = chosen_dir {
                let raw = dfd.as_raw_fd();
                if self.register_vnode(raw, DIR_VNODE_FFLAGS).is_ok() {
                    self.fd_index.insert(raw, (pane, WatchRole::Dir));
                    installed_dir = Some(dfd);
                }
            }

            let mut installed_file = None;
            let mut installed_id = None;
            if let Some(ffd) = chosen_file {
                let raw = ffd.as_raw_fd();
                if self.register_vnode(raw, FILE_VNODE_FFLAGS).is_ok() {
                    self.fd_index.insert(raw, (pane, WatchRole::File));
                    installed_file = Some(ffd);
                    installed_id = chosen_id;
                }
            }

            if installed_dir.is_none() && installed_file.is_none() {
                shared.clear_evicted_desired(pane, generation);
                return;
            }

            self.next_order = self.next_order.wrapping_add(1);
            self.panes.insert(
                pane,
                WatchedPane {
                    target,
                    generation,
                    order: self.next_order,
                    dir_fd: installed_dir,
                    watching_ancestor,
                    file_fd: installed_file,
                    file_id: installed_id,
                },
            );
        }

        /// Re-open directory/file FDs after creation, deletion, rotation, or ancestor promotion.
        /// Returns `true` if a newly created or rotated regular file was attached.
        fn reconcile_pane(&mut self, shared: &Shared, pane: PaneId) -> bool {
            let Some(existing) = self.panes.get(&pane) else {
                return false;
            };
            let target = existing.target.clone();
            let generation = existing.generation;
            let prev_file_id = existing.file_id;

            // Drop stale FDs first before reopening.
            if let Some(old) = self.panes.get_mut(&pane) {
                if let Some(ffd) = old.file_fd.take() {
                    self.fd_index.remove(&ffd.as_raw_fd());
                    drop(ffd);
                }
                old.file_id = None;
                // Re-open directory if we were watching an ancestor, lost dir_fd, or dir was
                // deleted/renamed.
                let need_dir_reopen = old.watching_ancestor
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
                    match open_target_dir(&target.parent_dir) {
                        OpenDirResult::Opened {
                            fd: dfd,
                            watching_ancestor,
                            ..
                        } => {
                            let avail = self.ensure_capacity(shared, pane, 1);
                            if avail >= 1 {
                                let raw = dfd.as_raw_fd();
                                if self.register_vnode(raw, DIR_VNODE_FFLAGS).is_ok() {
                                    self.fd_index.insert(raw, (pane, WatchRole::Dir));
                                    if let Some(entry) = self.panes.get_mut(&pane) {
                                        entry.dir_fd = Some(dfd);
                                        entry.watching_ancestor = watching_ancestor;
                                    }
                                }
                            }
                            // If a deeper child directory appeared while we registered the
                            // ancestor, promote immediately so we don't miss its creation.
                            if watching_ancestor && target.parent_dir.exists() {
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
                            shared.clear_evicted_desired(pane, generation);
                            return false;
                        }
                    }
                }
            }

            let dir_raw = match self.panes.get(&pane) {
                Some(entry) if !entry.watching_ancestor => entry.dir_fd.as_ref().map(AsRawFd::as_raw_fd),
                _ => None,
            };

            let mut attached_new_file = false;
            if let Some(dir_raw) = dir_raw {
                match try_open_regular_file(dir_raw, &target.file_name) {
                    OpenFileOutcome::Opened(ffd, new_id) => {
                        let avail = self.ensure_capacity(shared, pane, 1);
                        if avail >= 1 {
                            let raw = ffd.as_raw_fd();
                            if self.register_vnode(raw, FILE_VNODE_FFLAGS).is_ok() {
                                self.fd_index.insert(raw, (pane, WatchRole::File));
                                if let Some(entry) = self.panes.get_mut(&pane) {
                                    entry.file_fd = Some(ffd);
                                    entry.file_id = Some(new_id);
                                    attached_new_file = prev_file_id != Some(new_id);
                                }
                            }
                        }
                    }
                    OpenFileOutcome::Missing => {}
                    OpenFileOutcome::Rejected => {
                        // Target became a symlink or non-regular file: refuse to watch or trigger.
                        return false;
                    }
                }
            }

            if self.panes.get(&pane).is_some_and(|p| p.fd_count() == 0) {
                self.remove_pane(pane);
                shared.clear_evicted_desired(pane, generation);
            }
            attached_new_file
        }

        fn apply_ops(&mut self, shared: &Shared) -> bool {
            let (shutdown, ops, seq) = shared.drain_pending();
            if shutdown {
                return true;
            }
            for (pane, op) in ops {
                match op {
                    PendingOp::Watch { target, generation } => {
                        self.install_watch(shared, pane, target, generation);
                    }
                    PendingOp::Unwatch => {
                        self.remove_pane(pane);
                    }
                }
            }
            shared.mark_processed(seq, self.total_fds(), self.panes.len());
            false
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

        // Drain any commands submitted before the thread finished starting.
        drain_wake(wake_r_fd);
        if state.apply_ops(&shared) {
            return;
        }

        let mut events = [unsafe { std::mem::zeroed::<libc::kevent>() }; 64];
        loop {
            let n = unsafe {
                libc::kevent(
                    state.kq.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    std::ptr::null(),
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
            let mut reconcile_panes: HashSet<PaneId> = HashSet::new();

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
                            reconcile_panes.insert(pane_id);
                        }
                    }
                    WatchRole::Dir => {
                        if ev.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME) != 0 {
                            reconcile_panes.insert(pane_id);
                            continue;
                        }
                        let Some(entry) = state.panes.get(&pane_id) else {
                            continue;
                        };
                        if entry.watching_ancestor {
                            reconcile_panes.insert(pane_id);
                            continue;
                        }
                        let Some(dir_fd) = entry.dir_fd.as_ref() else {
                            continue;
                        };
                        match fstatat_nofollow(dir_fd.as_raw_fd(), &entry.target.file_name) {
                            Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFREG => {
                                let new_id = FileId::from_stat(&st);
                                if entry.file_id != Some(new_id) {
                                    reconcile_panes.insert(pane_id);
                                    triggered_panes.insert(pane_id);
                                }
                            }
                            Ok(_) => {
                                // Became a symlink or non-regular file: drop file watch, do not
                                // trigger.
                                if entry.file_fd.is_some() {
                                    reconcile_panes.insert(pane_id);
                                }
                            }
                            Err(_) => {
                                if entry.file_fd.is_some() {
                                    reconcile_panes.insert(pane_id);
                                }
                            }
                        }
                    }
                }
            }

            for pane_id in reconcile_panes {
                if state.reconcile_pane(&shared, pane_id) {
                    triggered_panes.insert(pane_id);
                }
            }

            if saw_wake {
                drain_wake(wake_r_fd);
                if state.apply_ops(&shared) {
                    break;
                }
            } else {
                shared
                    .active_watches
                    .store(state.total_fds(), Ordering::Release);
                shared
                    .watched_panes
                    .store(state.panes.len(), Ordering::Release);
            }

            for pane_id in triggered_panes {
                if state.panes.contains_key(&pane_id) {
                    (shared.on_event)(pane_id);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod backend {
    use super::*;

    const FILE_INOTIFY_MASK: u32 = libc::IN_MODIFY
        | libc::IN_ATTRIB
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_DONT_FOLLOW;

    const DIR_INOTIFY_MASK: u32 = libc::IN_CREATE
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM
        | libc::IN_DELETE
        | libc::IN_MODIFY
        | libc::IN_CLOSE_WRITE
        | libc::IN_ATTRIB
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_DONT_FOLLOW
        | libc::IN_ONLYDIR;

    struct WdEntry {
        is_dir: bool,
        panes: HashSet<PaneId>,
    }

    struct WatchedPane {
        target: WatchTarget,
        generation: u64,
        order: u64,
        dir_wd: Option<i32>,
        watching_ancestor: bool,
        file_wd: Option<i32>,
        file_id: Option<FileId>,
    }

    struct InotifyState {
        ifd: OwnedFd,
        panes: HashMap<PaneId, WatchedPane>,
        wds: HashMap<i32, WdEntry>,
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
                next_order: 0,
                max_watches,
            })
        }

        fn total_wds(&self) -> usize {
            self.wds.len()
        }

        fn detach_wd(&mut self, wd: i32, pane: PaneId) {
            let remove_entry = if let Some(entry) = self.wds.get_mut(&wd) {
                entry.panes.remove(&pane);
                entry.panes.is_empty()
            } else {
                false
            };
            if remove_entry {
                self.wds.remove(&wd);
                unsafe {
                    libc::inotify_rm_watch(self.ifd.as_raw_fd(), wd);
                }
            }
        }

        fn remove_pane(&mut self, pane: PaneId) -> Option<u64> {
            let entry = self.panes.remove(&pane)?;
            if let Some(wd) = entry.dir_wd {
                self.detach_wd(wd, pane);
            }
            if let Some(wd) = entry.file_wd {
                self.detach_wd(wd, pane);
            }
            Some(entry.generation)
        }

        fn evict_oldest_other(&mut self, shared: &Shared, keep_pane: PaneId) -> bool {
            let oldest = self
                .panes
                .iter()
                .filter(|&(&id, _)| id != keep_pane)
                .min_by_key(|(_, p)| p.order)
                .map(|(&id, _)| id);
            if let Some(victim) = oldest {
                if let Some(generation) = self.remove_pane(victim) {
                    shared.clear_evicted_desired(victim, generation);
                }
                true
            } else {
                false
            }
        }

        fn ensure_capacity(&mut self, shared: &Shared, keep_pane: PaneId, needed: usize) -> usize {
            if self.max_watches == 0 {
                return 0;
            }
            while self.total_wds() + needed > self.max_watches {
                if !self.evict_oldest_other(shared, keep_pane) {
                    break;
                }
            }
            self.max_watches.saturating_sub(self.total_wds())
        }

        fn add_wd(&mut self, path: &Path, mask: u32, is_dir: bool, pane: PaneId) -> Option<i32> {
            let c = path_to_cstring(path)?;
            let wd = unsafe { libc::inotify_add_watch(self.ifd.as_raw_fd(), c.as_ptr(), mask) };
            if wd < 0 {
                return None;
            }
            let entry = self.wds.entry(wd).or_insert_with(|| WdEntry {
                is_dir,
                panes: HashSet::new(),
            });
            entry.panes.insert(pane);
            Some(wd)
        }

        fn install_watch(
            &mut self,
            shared: &Shared,
            pane: PaneId,
            target: WatchTarget,
            generation: u64,
        ) {
            self.remove_pane(pane);
            if self.max_watches == 0 {
                shared.clear_evicted_desired(pane, generation);
                return;
            }
            let OpenDirResult::Opened {
                fd: dir_fd,
                path: watched_dir,
                watching_ancestor,
            } = open_target_dir(&target.parent_dir)
            else {
                shared.clear_evicted_desired(pane, generation);
                return;
            };

            let file_id = if watching_ancestor {
                None
            } else {
                match try_open_regular_file(dir_fd.as_raw_fd(), &target.file_name) {
                    OpenFileOutcome::Opened(_fd, id) => Some(id),
                    OpenFileOutcome::Missing => None,
                    OpenFileOutcome::Rejected => {
                        shared.clear_evicted_desired(pane, generation);
                        return;
                    }
                }
            };
            drop(dir_fd);

            let desired = 1 + usize::from(file_id.is_some());
            let avail = self.ensure_capacity(shared, pane, desired);
            if avail == 0 {
                shared.clear_evicted_desired(pane, generation);
                return;
            }

            let mut dir_wd = None;
            let mut file_wd = None;
            let mut installed_file_id = None;

            if avail == 1 && file_id.is_some() {
                if let Some(wd) = self.add_wd(&target.file_path, FILE_INOTIFY_MASK, false, pane) {
                    file_wd = Some(wd);
                    installed_file_id = file_id;
                }
            } else {
                dir_wd = self.add_wd(&watched_dir, DIR_INOTIFY_MASK, true, pane);
                if let Some(id) = file_id
                    && self.total_wds() < self.max_watches
                    && let Some(wd) = self.add_wd(&target.file_path, FILE_INOTIFY_MASK, false, pane)
                {
                    file_wd = Some(wd);
                    installed_file_id = Some(id);
                }
            }

            if dir_wd.is_none() && file_wd.is_none() {
                shared.clear_evicted_desired(pane, generation);
                return;
            }

            self.next_order = self.next_order.wrapping_add(1);
            self.panes.insert(
                pane,
                WatchedPane {
                    target,
                    generation,
                    order: self.next_order,
                    dir_wd,
                    watching_ancestor,
                    file_wd,
                    file_id: installed_file_id,
                },
            );
        }

        fn reconcile_pane(&mut self, shared: &Shared, pane: PaneId) -> bool {
            let Some(existing) = self.panes.get(&pane) else {
                return false;
            };
            let target = existing.target.clone();
            let generation = existing.generation;
            let prev_file_id = existing.file_id;

            let old_file_wd = self.panes.get_mut(&pane).and_then(|p| {
                p.file_id = None;
                p.file_wd.take()
            });
            if let Some(wd) = old_file_wd {
                self.detach_wd(wd, pane);
            }

            let need_dir = self
                .panes
                .get(&pane)
                .is_some_and(|p| p.watching_ancestor || p.dir_wd.is_none());
            if need_dir {
                if let Some(old_dir_wd) = self.panes.get_mut(&pane).and_then(|p| p.dir_wd.take()) {
                    self.detach_wd(old_dir_wd, pane);
                }
                match open_target_dir(&target.parent_dir) {
                    OpenDirResult::Opened {
                        path: watched_dir,
                        watching_ancestor,
                        ..
                    } => {
                        if self.ensure_capacity(shared, pane, 1) >= 1
                            && let Some(wd) =
                                self.add_wd(&watched_dir, DIR_INOTIFY_MASK, true, pane)
                            && let Some(entry) = self.panes.get_mut(&pane)
                        {
                            entry.dir_wd = Some(wd);
                            entry.watching_ancestor = watching_ancestor;
                        }
                    }
                    OpenDirResult::Rejected => {
                        self.remove_pane(pane);
                        shared.clear_evicted_desired(pane, generation);
                        return false;
                    }
                }
            }

            let mut attached_new_file = false;
            if self
                .panes
                .get(&pane)
                .is_some_and(|p| !p.watching_ancestor)
                && let Ok(dir_fd) = open_dir_nofollow(&target.parent_dir)
            {
                match try_open_regular_file(dir_fd.as_raw_fd(), &target.file_name) {
                    OpenFileOutcome::Opened(_fd, new_id) => {
                        if self.ensure_capacity(shared, pane, 1) >= 1
                            && let Some(wd) =
                                self.add_wd(&target.file_path, FILE_INOTIFY_MASK, false, pane)
                            && let Some(entry) = self.panes.get_mut(&pane)
                        {
                            entry.file_wd = Some(wd);
                            entry.file_id = Some(new_id);
                            attached_new_file = prev_file_id != Some(new_id);
                        }
                    }
                    OpenFileOutcome::Missing => {}
                    OpenFileOutcome::Rejected => return false,
                }
            }

            if self
                .panes
                .get(&pane)
                .is_some_and(|p| p.dir_wd.is_none() && p.file_wd.is_none())
            {
                self.remove_pane(pane);
                shared.clear_evicted_desired(pane, generation);
            }
            attached_new_file
        }

        fn apply_ops(&mut self, shared: &Shared) -> bool {
            let (shutdown, ops, seq) = shared.drain_pending();
            if shutdown {
                return true;
            }
            for (pane, op) in ops {
                match op {
                    PendingOp::Watch { target, generation } => {
                        self.install_watch(shared, pane, target, generation);
                    }
                    PendingOp::Unwatch => {
                        self.remove_pane(pane);
                    }
                }
            }
            shared.mark_processed(seq, self.total_wds(), self.panes.len());
            false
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
        if state.apply_ops(&shared) {
            return;
        }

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
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                log::warn!("transcript watcher: poll error: {err}");
                break;
            }

            let mut triggered_panes: HashSet<PaneId> = HashSet::new();
            let mut reconcile_panes: HashSet<PaneId> = HashSet::new();

            if pfds[0].revents & libc::POLLIN != 0 {
                loop {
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
                                reconcile_panes.insert(pid);
                            }
                            continue;
                        }

                        if ev.mask & libc::IN_IGNORED != 0 {
                            if let Some(entry) = state.wds.remove(&ev.wd) {
                                for pid in entry.panes {
                                    if let Some(p) = state.panes.get_mut(&pid) {
                                        if p.dir_wd == Some(ev.wd) {
                                            p.dir_wd = None;
                                        }
                                        if p.file_wd == Some(ev.wd) {
                                            p.file_wd = None;
                                            p.file_id = None;
                                        }
                                        reconcile_panes.insert(pid);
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
                                    reconcile_panes.insert(pid);
                                }
                            }
                        } else if ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                            for pid in panes_for_wd {
                                if let Some(p) = state.panes.get_mut(&pid) {
                                    p.dir_wd = None;
                                }
                                reconcile_panes.insert(pid);
                            }
                        } else {
                            for pid in panes_for_wd {
                                let Some(p) = state.panes.get(&pid) else {
                                    continue;
                                };
                                if p.watching_ancestor {
                                    reconcile_panes.insert(pid);
                                    continue;
                                }
                                let matches_name = name_bytes
                                    .is_none_or(|nm| nm == p.target.file_name.as_bytes());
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
                                    if let Ok(dir_fd) = open_dir_nofollow(&p.target.parent_dir)
                                        && let Ok(st) = fstatat_nofollow(
                                            dir_fd.as_raw_fd(),
                                            &p.target.file_name,
                                        )
                                        && (st.st_mode & libc::S_IFMT) == libc::S_IFREG
                                    {
                                        let new_id = FileId::from_stat(&st);
                                        if p.file_id != Some(new_id) {
                                            reconcile_panes.insert(pid);
                                        }
                                        triggered_panes.insert(pid);
                                    } else {
                                        reconcile_panes.insert(pid);
                                    }
                                } else if ev.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0 {
                                    reconcile_panes.insert(pid);
                                }
                            }
                        }
                    }
                }
            }

            for pid in reconcile_panes {
                if state.reconcile_pane(&shared, pid) {
                    triggered_panes.insert(pid);
                }
            }

            if pfds[1].revents & libc::POLLIN != 0 {
                drain_wake(wake_r_fd);
                if state.apply_ops(&shared) {
                    break;
                }
            } else {
                shared
                    .active_watches
                    .store(state.total_wds(), Ordering::Release);
                shared
                    .watched_panes
                    .store(state.panes.len(), Ordering::Release);
            }

            for pid in triggered_panes {
                if state.panes.contains_key(&pid) {
                    (shared.on_event)(pid);
                }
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
    fn watches_appends_creation_and_rotation_under_50ms() {
        let dir = temp_dir("lifecycle");
        let file_path = dir.join("session.jsonl");
        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = TranscriptWatcher::new(
            16,
            Arc::new(move |pane_id| {
                let _ = tx.send((pane_id, Instant::now()));
            }),
        );

        // File does not exist yet: watcher watches parent dir.
        watcher.watch_sync(1, file_path.clone());
        assert_eq!(watcher.watched_pane_count(), 1);
        assert_eq!(watcher.active_watch_count(), 1);

        // Create file and write initial line.
        let t0 = Instant::now();
        std::fs::write(&file_path, "{\"line\":1}\n").unwrap();
        let (pane, seen) = rx
            .recv_timeout(Duration::from_millis(250))
            .expect("creation event");
        assert_eq!(pane, 1);
        assert!(
            seen.duration_since(t0) < Duration::from_millis(50),
            "creation latency exceeded 50ms: {:?}",
            seen.duration_since(t0)
        );
        while rx.try_recv().is_ok() {}

        // File FD is now also watched (dir + file = 2).
        watcher.flush();
        assert_eq!(watcher.active_watch_count(), 2);

        // Append line directly to file.
        let t1 = Instant::now();
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&file_path)
                .unwrap();
            writeln!(f, "{{\"line\":2}}").unwrap();
        }
        let (pane, seen) = rx
            .recv_timeout(Duration::from_millis(250))
            .expect("append event");
        assert_eq!(pane, 1);
        assert!(
            seen.duration_since(t1) < Duration::from_millis(50),
            "append latency exceeded 50ms: {:?}",
            seen.duration_since(t1)
        );
        while rx.try_recv().is_ok() {}

        // Atomic rotation via rename(tmp, file_path).
        let tmp_path = dir.join("session.jsonl.tmp");
        std::fs::write(&tmp_path, "{\"line\":3}\n").unwrap();
        let t2 = Instant::now();
        std::fs::rename(&tmp_path, &file_path).unwrap();
        let (pane, seen) = rx
            .recv_timeout(Duration::from_millis(250))
            .expect("rotation event");
        assert_eq!(pane, 1);
        assert!(
            seen.duration_since(t2) < Duration::from_millis(50),
            "rotation latency exceeded 50ms: {:?}",
            seen.duration_since(t2)
        );
        while rx.try_recv().is_ok() {}

        // Append after rotation must still be watched on the new inode.
        watcher.flush();
        let t3 = Instant::now();
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&file_path)
                .unwrap();
            writeln!(f, "{{\"line\":4}}").unwrap();
        }
        let (pane, seen) = rx
            .recv_timeout(Duration::from_millis(250))
            .expect("post-rotation append event");
        assert_eq!(pane, 1);
        assert!(
            seen.duration_since(t3) < Duration::from_millis(50),
            "post-rotation append latency exceeded 50ms: {:?}",
            seen.duration_since(t3)
        );

        // Unwatch releases FDs cleanly.
        watcher.unwatch(1);
        watcher.flush();
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.active_watch_count(), 0);

        watcher.shutdown();
        assert!(!watcher.is_running());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_descriptor_cap_and_evicts_oldest() {
        let dir = temp_dir("cap");
        let (tx, rx) = crossbeam_channel::unbounded();
        // Use separate subdirs so both kqueue and inotify consume 2 descriptors per pane.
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
        watcher.watch_sync(1, f1.clone());
        watcher.watch_sync(2, f2.clone());
        assert_eq!(watcher.watched_pane_count(), 2);
        assert_eq!(watcher.active_watch_count(), 4);

        // Adding pane 3 must evict oldest (pane 1) and keep descriptors <= 4.
        watcher.watch_sync(3, f3.clone());
        assert_eq!(watcher.watched_pane_count(), 2);
        assert!(watcher.active_watch_count() <= 4);

        while rx.try_recv().is_ok() {}
        // Writing to evicted pane 1 must NOT produce a watcher event.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&f1).unwrap();
            writeln!(f, "evicted").unwrap();
        }
        assert!(rx.recv_timeout(Duration::from_millis(60)).is_err());

        // Writing to pane 3 MUST produce a watcher event.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&f3).unwrap();
            writeln!(f, "active").unwrap();
        }
        assert_eq!(rx.recv_timeout(Duration::from_millis(200)).unwrap(), 3);

        watcher.shutdown();
        assert!(!watcher.is_running());
        assert_eq!(watcher.active_watch_count(), 0);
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

        // 1) Symlink file must be rejected.
        watcher.watch_sync(10, link_file);
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.active_watch_count(), 0);

        // 2) Symlink parent directory must be rejected.
        watcher.watch_sync(11, link_dir.join("nested.jsonl"));
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.active_watch_count(), 0);

        // 3) Relative and `..` paths must be rejected.
        watcher.watch_sync(12, PathBuf::from("relative/transcript.jsonl"));
        watcher.watch_sync(13, dir.join("../escape.jsonl"));
        assert_eq!(watcher.watched_pane_count(), 0);
        assert_eq!(watcher.active_watch_count(), 0);

        // Modifying underlying real files must not emit any events.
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

        // Unused watcher never spawns a thread.
        let idle = TranscriptWatcher::new(8, Arc::new(|_| {}));
        assert!(!idle.is_running());
        idle.shutdown();
        assert!(!idle.is_running());

        // Active watcher spawns lazily and exits cleanly on shutdown.
        let active = TranscriptWatcher::new(8, Arc::new(|_| {}));
        active.watch_sync(1, file);
        assert!(active.is_running());
        assert_eq!(active.active_watch_count(), 2);
        active.shutdown();
        assert!(!active.is_running());
        assert_eq!(active.active_watch_count(), 0);
        assert_eq!(active.watched_pane_count(), 0);

        // Subsequent watch after shutdown is a safe no-op.
        active.watch_sync(2, dir.join("after.jsonl"));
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

        // Neither `brain` nor `logs` exists yet: watcher attaches to `dir` ancestor.
        watcher.watch_sync(7, target_file.clone());
        assert_eq!(watcher.watched_pane_count(), 1);
        assert_eq!(watcher.active_watch_count(), 1);

        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::write(&target_file, "{\"line\":1}\n").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_millis(250)).unwrap(), 7);
        while rx.try_recv().is_ok() {}

        // Replace regular file with a symlink to `secret_file`: watcher drops file watch and
        // must NOT trigger when `secret_file` is appended.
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
}
