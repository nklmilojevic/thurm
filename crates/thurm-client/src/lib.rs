//! Blocking client for `thurmd`.
//!
//! One reader thread demultiplexes responses (matched by request id) and events (delivered to
//! a callback). One writer thread drains outgoing frames in strict FIFO order so `send()` never
//! blocks the caller on socket I/O.

use std::collections::{HashMap, VecDeque};
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, Sender, bounded};
use parking_lot::{Condvar, Mutex};

pub mod stream;

pub use thurm_config::unix_socket_pair;
pub use thurm_proto as proto;
use thurm_proto::{Envelope, Event, PROTOCOL_VERSION, Request, Response, ServerMessage, codec};

enum PendingReply {
    Channel(Sender<Result<Response, String>>),
    Keepalive(Arc<(Mutex<KeepaliveState>, Condvar)>),
    Callback(Box<dyn FnOnce(Result<Response, String>) + Send>),
}

impl PendingReply {
    fn deliver(self, id: u64, res: Result<Response, String>) {
        match self {
            PendingReply::Channel(tx) => {
                let _ = tx.send(res);
            }
            PendingReply::Keepalive(state) => {
                let (mu, cv) = &*state;
                let mut st = mu.lock();
                st.ping_reply = Some((id, res));
                cv.notify_all();
            }
            PendingReply::Callback(cb) => cb(res),
        }
    }
}

struct KeepaliveState {
    stopped: bool,
    ping_reply: Option<(u64, Result<Response, String>)>,
}

type Pending = Arc<Mutex<HashMap<u64, PendingReply>>>;

const WRITE_QUEUED: u8 = 0;
const WRITE_STARTED: u8 = 1;
const WRITE_CANCELLED: u8 = 2;

/// Maximum total encoded frame bytes allowed in the outgoing normal-priority writer queue (including
/// the frame currently being written) so a stalled peer or tunnel cannot grow client memory
/// without bound.
pub const MAX_QUEUED_WRITE_BYTES: usize = 16 * 1024 * 1024;
const MAX_HIGH_PRI_WRITE_BYTES: usize = 2 * 1024 * 1024;
const HIGH_PRI_MAX_FRAME_BYTES: usize = 16 * 1024;
const MAX_QUEUED_BULK_BYTES: usize = 64 * 1024 * 1024;
const BULK_CLIPBOARD_FRAME_BYTES: usize = 64 * 1024;

/// Maximum time `Client::drop` waits for already accepted writes to drain on a live connection
/// before forcing socket shutdown so a stalled peer cannot hang teardown.
const DROP_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);

/// Releases a queued-byte reservation automatically when a `WriteJob` finishes, is cancelled,
/// or is dropped during teardown.
struct QueueGuard {
    counter: Arc<AtomicUsize>,
    bytes: usize,
}

impl Drop for QueueGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WritePriority {
    High,
    Normal,
    Bulk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteBudget {
    HighPri,
    Normal,
    Bulk,
}

const HIGH_BURST_FRAMES: usize = 16;
const HIGH_BURST_BYTES: usize = 256 * 1024;
const NORMAL_BURST_FRAMES: usize = 8;
const NORMAL_BURST_BYTES: usize = 512 * 1024;
const BULK_BURST_BYTES: usize = 256 * 1024;

fn request_priority(req: &Request, frame_bytes: usize) -> WritePriority {
    match req {
        Request::Input { .. }
        | Request::Key { .. }
        | Request::Resize { .. }
        | Request::Ping
        | Request::Mouse { .. }
        | Request::Wheel { .. }
        | Request::Scroll { .. }
        | Request::Selection { .. }
        | Request::ClearScrollback { .. }
        | Request::ClearScreen { .. }
        | Request::Reset { .. }
        | Request::Focus { .. }
        | Request::OwnPanes { .. }
        | Request::DisownPanes { .. }
        | Request::Subscribe { .. }
        | Request::SubscribeSince { .. }
        | Request::Unsubscribe { .. }
        | Request::AttachTerminal { .. }
        | Request::DetachTerminal { .. }
        | Request::AnswerPermission { .. }
        | Request::AnswerPermissionWith { .. }
        | Request::InterruptAgent { .. }
        | Request::Hello { .. }
        | Request::StreamOpen { .. }
        | Request::Paste { .. }
        | Request::Shutdown { .. } => WritePriority::High,
        Request::ClipboardReply { .. } => {
            if frame_bytes > BULK_CLIPBOARD_FRAME_BYTES {
                WritePriority::Bulk
            } else {
                WritePriority::High
            }
        }
        Request::WriteTempFile { .. }
        | Request::GitDiff { .. }
        | Request::GitDiffScoped { .. }
        | Request::AgentStreamPage { .. }
        | Request::AgentStreamPageV2 { .. }
        | Request::ReadAgentMedia { .. }
        | Request::ApplyLayout { .. }
        | Request::ClipboardSet { .. }
        | Request::ClipboardClear { .. }
        | Request::ClipboardAnswer { .. } => WritePriority::Bulk,
        _ => WritePriority::Normal,
    }
}

fn write_budget(req: &Request, frame_bytes: usize) -> WriteBudget {
    match req {
        Request::ClipboardAnswer { .. }
        | Request::ClipboardSet { .. }
        | Request::WriteTempFile { .. }
        | Request::ClipboardReply { .. }
        | Request::GitDiff { .. }
        | Request::GitDiffScoped { .. }
        | Request::SubscribeAgent { .. }
        | Request::SubscribeAgentV2 { .. }
        | Request::AgentStreamPage { .. }
        | Request::AgentStreamPageV2 { .. }
        | Request::ReadAgentMedia { .. }
        | Request::ApplyLayout { .. } => WriteBudget::Bulk,
        Request::Paste { .. } if frame_bytes > BULK_CLIPBOARD_FRAME_BYTES => WriteBudget::Bulk,
        Request::Input { .. }
        | Request::Key { .. }
        | Request::Mouse { .. }
        | Request::Wheel { .. }
        | Request::Focus { .. }
        | Request::Resize { .. }
        | Request::Ping
        | Request::Subscribe { .. }
        | Request::SubscribeSince { .. }
        | Request::Unsubscribe { .. }
        | Request::OwnPanes { .. }
        | Request::DisownPanes { .. }
        | Request::Selection { .. }
        | Request::Scroll { .. }
        | Request::ClearScrollback { .. }
        | Request::ClearScreen { .. }
        | Request::Reset { .. }
        | Request::AttachTerminal { .. }
        | Request::DetachTerminal { .. }
        | Request::AnswerPermission { .. }
        | Request::AnswerPermissionWith { .. }
        | Request::InterruptAgent { .. }
        | Request::Hello { .. }
        | Request::StreamOpen { .. }
        | Request::Shutdown { .. }
            if frame_bytes <= HIGH_PRI_MAX_FRAME_BYTES =>
        {
            WriteBudget::HighPri
        }
        _ => WriteBudget::Normal,
    }
}

struct WriteJob {
    seq: u64,
    priority: WritePriority,
    buf: Vec<u8>,
    offset: usize,
    started: bool,
    deadline: Option<Instant>,
    /// Present for `request` / `request_timeout` so the caller gets the write result.
    /// `None` for fire-and-forget `send()`.
    done: Option<Sender<Result<(), ClientError>>>,
    /// Coordinates pre-write cancellation when a caller's deadline expires while the job is
    /// still waiting in the queue behind an earlier write.
    state: Option<Arc<AtomicU8>>,
    _guard: QueueGuard,
}

struct FlushBarrier {
    seq: u64,
    shutdown: bool,
    done: Sender<()>,
}

struct Outbox {
    partial_front: Option<WriteJob>,
    high: VecDeque<WriteJob>,
    normal: VecDeque<WriteJob>,
    bulk: VecDeque<WriteJob>,
    flushes: VecDeque<FlushBarrier>,
    next_seq: u64,
    active_direct_seq: Option<u64>,
    high_run_frames: usize,
    high_run_bytes: usize,
    normal_run_frames: usize,
    normal_run_bytes: usize,
    bulk_run_bytes: usize,
    writer_busy: bool,
    closed: bool,
    shutdown_now: bool,
}

impl Outbox {
    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    fn is_completely_empty(&self) -> bool {
        self.partial_front.is_none()
            && self.high.is_empty()
            && self.normal.is_empty()
            && self.bulk.is_empty()
            && self.flushes.is_empty()
    }

    fn clear_all(&mut self) {
        self.partial_front = None;
        self.high.clear();
        self.normal.clear();
        self.bulk.clear();
        self.flushes.clear();
    }

    fn push_job(&mut self, priority: WritePriority, job: WriteJob) {
        match priority {
            WritePriority::High => self.high.push_back(job),
            WritePriority::Normal => self.normal.push_back(job),
            WritePriority::Bulk => self.bulk.push_back(job),
        }
    }

    fn min_pending_seq(&self) -> Option<u64> {
        [
            self.active_direct_seq,
            self.partial_front.as_ref().map(|j| j.seq),
            self.high.front().map(|j| j.seq),
            self.normal.front().map(|j| j.seq),
            self.bulk.front().map(|j| j.seq),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn has_ready_flush(&self) -> bool {
        let Some(barrier) = self.flushes.front() else {
            return false;
        };
        self.min_pending_seq()
            .is_none_or(|min_seq| barrier.seq < min_seq)
    }

    fn pop_ready_flush(&mut self) -> Option<FlushBarrier> {
        if self.has_ready_flush() {
            self.flushes.pop_front()
        } else {
            None
        }
    }

    fn next_lane(&self) -> Option<WritePriority> {
        let has_high = !self.high.is_empty();
        let has_normal = !self.normal.is_empty();
        let has_bulk = !self.bulk.is_empty();
        if has_high
            && ((!has_normal && !has_bulk)
                || (self.high_run_frames < HIGH_BURST_FRAMES
                    && self.high_run_bytes < HIGH_BURST_BYTES))
        {
            Some(WritePriority::High)
        } else if has_normal
            && (!has_bulk
                || (self.normal_run_frames < NORMAL_BURST_FRAMES
                    && self.normal_run_bytes < NORMAL_BURST_BYTES))
        {
            Some(WritePriority::Normal)
        } else if has_bulk {
            Some(WritePriority::Bulk)
        } else {
            None
        }
    }

    fn peek_next_lane_and_job(&self) -> Option<(WritePriority, &WriteJob)> {
        if let Some(job) = &self.partial_front {
            return Some((job.priority, job));
        }
        match self.next_lane()? {
            WritePriority::High => self.high.front().map(|j| (WritePriority::High, j)),
            WritePriority::Normal => self.normal.front().map(|j| (WritePriority::Normal, j)),
            WritePriority::Bulk => self.bulk.front().map(|j| (WritePriority::Bulk, j)),
        }
    }

    fn pop_next_job(&mut self) -> Option<WriteJob> {
        if let Some(job) = self.partial_front.take() {
            return Some(job);
        }
        match self.next_lane()? {
            WritePriority::High => {
                let has_other = !self.normal.is_empty() || !self.bulk.is_empty();
                let job = self.high.pop_front()?;
                if has_other {
                    self.high_run_frames += 1;
                    self.high_run_bytes += job.buf.len();
                } else {
                    self.high_run_frames = 0;
                    self.high_run_bytes = 0;
                }
                Some(job)
            }
            WritePriority::Normal => {
                let has_high = !self.high.is_empty();
                let has_bulk = !self.bulk.is_empty();
                let job = self.normal.pop_front()?;
                if !has_bulk && !has_high {
                    self.high_run_frames = 0;
                    self.high_run_bytes = 0;
                    self.normal_run_frames = 0;
                    self.normal_run_bytes = 0;
                } else {
                    self.normal_run_frames += 1;
                    self.normal_run_bytes += job.buf.len();
                    if !has_bulk
                        && (self.normal.is_empty()
                            || self.normal_run_frames >= NORMAL_BURST_FRAMES
                            || self.normal_run_bytes >= NORMAL_BURST_BYTES)
                    {
                        self.high_run_frames = 0;
                        self.high_run_bytes = 0;
                        self.normal_run_frames = 0;
                        self.normal_run_bytes = 0;
                    }
                }
                Some(job)
            }
            WritePriority::Bulk => {
                let job = self.bulk.pop_front()?;
                self.bulk_run_bytes += job.buf.len();
                if self.bulk.is_empty()
                    || self.bulk_run_bytes >= BULK_BURST_BYTES
                    || !self.high.is_empty()
                    || !self.normal.is_empty()
                {
                    self.high_run_frames = 0;
                    self.high_run_bytes = 0;
                    self.normal_run_frames = 0;
                    self.normal_run_bytes = 0;
                    self.bulk_run_bytes = 0;
                }
                Some(job)
            }
        }
    }

    #[cfg(test)]
    fn total_queued_cmds(&self) -> usize {
        usize::from(self.partial_front.is_some())
            + self.high.len()
            + self.normal.len()
            + self.bulk.len()
            + self.flushes.len()
    }
}

struct OutboxState {
    mu: Mutex<Outbox>,
    cv: Condvar,
}

impl OutboxState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            mu: Mutex::new(Outbox {
                partial_front: None,
                high: VecDeque::new(),
                normal: VecDeque::new(),
                bulk: VecDeque::new(),
                flushes: VecDeque::new(),
                next_seq: 1,
                active_direct_seq: None,
                high_run_frames: 0,
                high_run_bytes: 0,
                normal_run_frames: 0,
                normal_run_bytes: 0,
                bulk_run_bytes: 0,
                writer_busy: false,
                closed: false,
                shutdown_now: false,
            }),
            cv: Condvar::new(),
        })
    }

    fn signal_shutdown(&self, immediate: bool) {
        let mut ob = self.mu.lock();
        ob.closed = true;
        if immediate {
            ob.shutdown_now = true;
            ob.writer_busy = false;
            ob.active_direct_seq = None;
            ob.clear_all();
        }
        self.cv.notify_all();
    }
}

pub struct Client {
    outbox: Arc<OutboxState>,
    direct_stream: UnixStream,
    high_pri_queued_bytes: Arc<AtomicUsize>,
    queued_bytes: Arc<AtomicUsize>,
    bulk_queued_bytes: Arc<AtomicUsize>,
    max_queued_bytes: AtomicUsize,
    closer: UnixStream,
    pending: Pending,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    forced_close: AtomicBool,
    epoch: Instant,
    last_heard_ms: Arc<AtomicU64>,
    keepalive_started: AtomicBool,
    keepalive_stop: Arc<(Mutex<KeepaliveState>, Condvar)>,
    pub hello: Mutex<Option<Response>>,
}

fn elapsed_ms(epoch: Instant) -> u64 {
    epoch.elapsed().as_millis().min(u64::MAX as u128) as u64
}

fn interactive_qos() {
    #[cfg(target_vendor = "apple")]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

fn poll_fd(
    fd: std::os::fd::RawFd,
    events: libc::c_short,
    timeout_ms: libc::c_int,
) -> std::io::Result<()> {
    let mut pfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 {
            return Ok(());
        }
        if rc == 0 {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

struct PollReader(UnixStream);

impl Read for PollReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.0.read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    poll_fd(self.0.as_raw_fd(), libc::POLLIN, -1)?;
                }
                other => return other,
            }
        }
    }
}

struct PollWriter(UnixStream);

impl Write for PollWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        loop {
            match self.0.write(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    poll_fd(self.0.as_raw_fd(), libc::POLLOUT, -1)?;
                }
                other => return other,
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub enum ClientError {
    Connect(String),
    Disconnected,
    Timeout,
    QueueFull,
    Daemon(String),
    Io(std::io::Error),
}

/// The [`ClientError::Daemon`] of a request whose answer this build cannot decode (a daemon of
/// another build).
pub const UNREADABLE_ANSWER: &str = "the daemon's answer could not be read";

/// What a daemon without [`thurm_proto::CAP_TRANSFER`] is told.
pub const NO_TRANSFER: &str =
    "this Thurm daemon cannot take or send files yet; update Thurm on this host";

/// What a daemon without [`thurm_proto::CAP_COPY`] is told.
pub const NO_COPY: &str = "this Thurm daemon cannot copy files yet; update Thurm on this host";

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Connect(e) => write!(f, "cannot connect to thurmd: {e}"),
            ClientError::Disconnected => write!(f, "connection to thurmd lost"),
            ClientError::Timeout => write!(f, "thurmd did not answer in time"),
            ClientError::QueueFull => write!(f, "outgoing write queue to thurmd is full"),
            ClientError::Daemon(e) => write!(f, "{e}"),
            ClientError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<std::io::Error> for ClientError {
    fn from(e: std::io::Error) -> Self {
        ClientError::Io(e)
    }
}

pub struct ConnectOptions<'a> {
    pub socket: PathBuf,
    /// Spawn this daemon executable (with `--daemonize`) when nothing listens on the socket.
    pub spawn_daemon: Option<&'a Path>,
    pub client_name: &'a str,
    pub ui: bool,
}

impl Default for ConnectOptions<'_> {
    fn default() -> Self {
        Self {
            socket: thurm_config::socket_path(),
            spawn_daemon: None,
            client_name: "client",
            ui: false,
        }
    }
}

/// Pid of the process listening on `socket` (the daemon), from the peer credentials.
pub fn daemon_pid(socket: &Path) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let stream = connect_daemon(socket).ok()?;
    let fd = stream.as_raw_fd();
    #[cfg(target_vendor = "apple")]
    {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        (rc == 0 && pid > 0).then_some(pid as u32)
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        (rc == 0 && cred.pid > 0).then_some(cred.pid as u32)
    }
}

/// Validates a PID before passing it to `libc::kill`: rejects `0`, values above
/// `i32::MAX` (which would wrap to negative `pid_t` and signal process groups or `-1`),
/// and our own PID.
fn valid_pid(pid: u32) -> Option<libc::pid_t> {
    if pid == 0 || pid > i32::MAX as u32 || pid == std::process::id() {
        return None;
    }
    Some(pid as libc::pid_t)
}

#[cfg(any(target_os = "macos", test))]
fn bsd_cstr(buf: &[libc::c_char]) -> &[u8] {
    let bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len()) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    &bytes[..end]
}

#[cfg(any(target_os = "macos", test))]
fn is_unlinked_thurmd_names(comm: &[u8], name: &[u8]) -> bool {
    comm == b"thurmd" && (name.is_empty() || name == b"thurmd")
}

/// Verifies that `pid` is a live process owned by our UID whose executable is `thurmd`.
/// Fails closed on lookup failure or unsupported targets.
fn is_thurmd_pid(pid: u32) -> bool {
    let Some(raw_pid) = valid_pid(pid) else {
        return false;
    };
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // Clear errno before proc_pidpath so the ENOENT fallback only triggers when
        // proc_pidpath itself failed because the running executable was unlinked.
        unsafe {
            *libc::__error() = 0;
        }
        let len = unsafe { libc::proc_pidpath(raw_pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        let unlinked = if len > 0 && (len as usize) <= buf.len() {
            false
        } else if len <= 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
            true
        } else {
            return false;
        };

        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as libc::c_int;
        let n = unsafe {
            libc::proc_pidinfo(
                raw_pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if n != size
            || info.pbi_uid != unsafe { libc::getuid() }
            || info.pbi_status == libc::SZOMB
        {
            return false;
        }

        if unlinked {
            // When the running bundle or binary was replaced and unlinked on disk before
            // `thurm daemon upgrade` / `stop` runs, `proc_pidpath` fails with ENOENT
            // (the macOS equivalent of Linux's `/proc/<pid>/exe -> ... (deleted)`).
            // Fall back to the kernel-recorded executable basename in `proc_bsdinfo`
            // (populated by `execve`, unaffected by `argv[0]`).
            is_unlinked_thurmd_names(bsd_cstr(&info.pbi_comm), bsd_cstr(&info.pbi_name))
        } else {
            let path = Path::new(std::ffi::OsStr::from_bytes(&buf[..len as usize]));
            path.file_name().is_some_and(|name| name == "thurmd")
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        let proc_dir = format!("/proc/{raw_pid}");
        let Ok(meta) = std::fs::metadata(&proc_dir) else {
            return false;
        };
        if meta.uid() != unsafe { libc::getuid() } {
            return false;
        }
        let Ok(exe) = std::fs::read_link(format!("{proc_dir}/exe")) else {
            return false;
        };
        let bytes = exe.as_os_str().as_bytes();
        let trimmed = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
        let path = Path::new(std::ffi::OsStr::from_bytes(trimmed));
        path.file_name().is_some_and(|name| name == "thurmd")
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = raw_pid;
        false
    }
}

/// Pid of the daemon serving `socket`: its pid file (`<socket>.pid`), else a `thurmd` process of
/// ours whose command line names the socket (daemons from before pid files), else the socket's
/// peer pid (right for `--foreground` daemons; a daemonized one forked after binding).
fn find_daemon_pid(socket: &Path) -> Option<u32> {
    let alive = |pid: u32| valid_pid(pid).is_some_and(|raw| unsafe { libc::kill(raw, 0) } == 0);
    let verified = |pid: u32| valid_pid(pid).is_some() && is_thurmd_pid(pid) && alive(pid);
    let mut pid_file = socket.as_os_str().to_owned();
    pid_file.push(".pid");
    if let Some(pid) = std::fs::read_to_string(PathBuf::from(pid_file))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&p| verified(p))
    {
        return Some(pid);
    }
    let uid = unsafe { libc::getuid() };
    let sock = socket.display().to_string();
    // Ask ps for the short executable name alongside args so spaces or hyphens in
    // argv[0] (e.g. `.../Thurm - Beta.app/.../Thurm Daemon.app/Contents/MacOS/thurmd`)
    // cannot be confused with options or shell wrappers. On Linux `comm` is the short
    // name; on macOS/BSD `comm` is the full path and `ucomm` is the short name.
    #[cfg(target_os = "linux")]
    let cols = "pid=,uid=,comm=,args=";
    #[cfg(not(target_os = "linux"))]
    let cols = "pid=,uid=,ucomm=,args=";
    let listed = std::process::Command::new("/bin/ps")
        .args(["-A", "-ww", "-o", cols])
        .output()
        .ok()
        .and_then(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .find_map(|line| {
                    parse_ps_daemon_pid(line, uid, &sock, std::process::id())
                        .filter(|&p| verified(p))
                })
        });
    listed.or_else(|| daemon_pid(socket).filter(|&p| verified(p)))
}

fn parse_ps_daemon_pid(line: &str, uid: u32, sock: &str, self_pid: u32) -> Option<u32> {
    let rest = line.trim_start();
    let (pid_str, rest) = rest.split_once(char::is_whitespace)?;
    let pid: u32 = pid_str.parse().ok()?;
    let rest = rest.trim_start();
    let (owner_str, rest) = rest.split_once(char::is_whitespace)?;
    let owner: u32 = owner_str.parse().ok()?;
    let rest = rest.trim_start();
    let (comm, rest) = rest.split_once(char::is_whitespace)?;
    if valid_pid(pid).is_none() || owner != uid || pid == self_pid || comm != "thurmd" {
        return None;
    }
    daemon_cmdline_has_socket(rest.trim_start(), sock).then_some(pid)
}

/// True when `cmdline` is a `thurmd` invocation whose options after the executable path
/// include `--socket <sock>`. Handles spaces and dash-leading words in the executable path
/// while rejecting non-daemon processes whose spaced `ucomm` merely started with `thurmd`.
fn daemon_cmdline_has_socket(cmdline: &str, sock: &str) -> bool {
    if sock.is_empty() {
        return false;
    }
    if let Some(rest) = cmdline.strip_prefix("thurmd")
        && rest.starts_with(char::is_whitespace)
        && opts_have_socket(rest.trim_start(), sock)
    {
        return true;
    }
    let mut search_from = 0;
    while let Some(rel) = cmdline[search_from..].find("/thurmd") {
        let end = search_from + rel + "/thurmd".len();
        search_from = end;
        let exe = &cmdline[..end];
        let rest = &cmdline[end..];
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        // A continuation token starting with `/`, `./`, or `../` indicates a second path
        // argument to another executable rather than a single spaced executable path.
        let single_path = exe
            .split_whitespace()
            .skip(1)
            .all(|t| !t.starts_with('/') && !t.starts_with("./") && !t.starts_with("../"));
        if single_path && opts_have_socket(rest.trim_start(), sock) {
            return true;
        }
    }
    false
}

fn opts_have_socket(opts: &str, sock: &str) -> bool {
    // `thurmd` only accepts options (starting with `-`, length > 1), never positional args.
    let first = opts.split_whitespace().next().unwrap_or("");
    if !first.starts_with('-') || first.len() <= 1 {
        return false;
    }
    let mut s = opts;
    while !s.is_empty() {
        s = s.trim_start();
        let end = s.find(char::is_whitespace).unwrap_or(s.len());
        let tok = &s[..end];
        s = &s[end..];
        if tok == "--socket" && s.starts_with(char::is_whitespace) {
            let after_ws = s.trim_start();
            if let Some(rest) = after_ws.strip_prefix(sock)
                && (rest.is_empty() || rest.starts_with(char::is_whitespace))
            {
                return true;
            }
        }
    }
    false
}

/// Stop the daemon on `socket` whatever protocol it speaks (e.g. one left over from an older
/// Thurm): SIGTERM saves the session and exits. Returns its pid once the socket is gone.
pub fn terminate_daemon(socket: &Path) -> Result<u32, ClientError> {
    let pid = find_daemon_pid(socket)
        .ok_or_else(|| ClientError::Connect("no daemon is running".into()))?;
    let raw_pid = valid_pid(pid)
        .filter(|_| is_thurmd_pid(pid))
        .ok_or_else(|| ClientError::Connect("no daemon is running".into()))?;
    if unsafe { libc::kill(raw_pid, libc::SIGTERM) } != 0 {
        return Err(ClientError::Io(std::io::Error::last_os_error()));
    }
    // Wait for that process to be gone (a new daemon may already own the socket).
    let deadline = Instant::now() + Duration::from_secs(10);
    while unsafe { libc::kill(raw_pid, 0) } == 0 {
        if Instant::now() > deadline {
            return Err(ClientError::Timeout);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(pid)
}

/// The protocol the daemon on `socket` speaks, and its build when it speaks ours.
pub fn probe_daemon(socket: &Path) -> Result<(u32, Option<String>), ClientError> {
    let (version, build, _) = probe_daemon_info(socket)?;
    Ok((version, build))
}

fn probe_daemon_info(socket: &Path) -> Result<(u32, Option<String>, Option<u32>), ClientError> {
    let opts = ConnectOptions {
        socket: socket.to_owned(),
        spawn_daemon: None,
        client_name: "thurm-probe",
        ui: false,
    };
    match Client::connect(opts, |_| {}, || {}) {
        Ok(c) => match c.hello.lock().clone() {
            Some(Response::Hello {
                version,
                build,
                daemon_pid,
                ..
            }) => Ok((version, Some(build), Some(daemon_pid))),
            _ => Ok((PROTOCOL_VERSION, None, None)),
        },
        Err(ClientError::Daemon(e)) => mismatched_protocol(&e)
            .map(|v| (v, None, None))
            .ok_or(ClientError::Daemon(e)),
        Err(e) => Err(e),
    }
}

/// The daemon's version from a refused Hello ("protocol mismatch: daemon 12, client 13").
fn mismatched_protocol(error: &str) -> Option<u32> {
    let rest = error.split("protocol mismatch: daemon ").nth(1)?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

#[derive(Debug)]
pub enum UpgradeError {
    /// The daemon predates in-place upgrades: only a restart (`terminate_daemon`) replaces it.
    TooOld(u32),
    Failed(ClientError),
}

impl std::fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpgradeError::TooOld(v) => write!(
                f,
                "the running thurmd (protocol {v}) can't be upgraded in place; restart it"
            ),
            UpgradeError::Failed(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for UpgradeError {}

/// Replace the daemon on `socket` with `daemon` without stopping any pane: SIGUSR2 makes it
/// exec that binary, handing over its PTYs (see thurmd's `upgrade.rs`). Waits until the daemon
/// answers with our [`thurm_proto::BUILD`] (the caller ships `daemon`, so they match) and
/// returns its pid. Already that build: nothing to do.
pub fn upgrade_daemon(socket: &Path, daemon: &Path) -> Result<u32, UpgradeError> {
    let (version, build, hello_pid) = probe_daemon_info(socket).map_err(UpgradeError::Failed)?;
    if version < thurm_proto::HOT_UPGRADE_PROTOCOL {
        return Err(UpgradeError::TooOld(version));
    }
    let alive = |p: u32| valid_pid(p).is_some_and(|raw| unsafe { libc::kill(raw, 0) } == 0);
    let pid = hello_pid
        .filter(|&p| valid_pid(p).is_some() && is_thurmd_pid(p) && alive(p))
        .or_else(|| find_daemon_pid(socket))
        .ok_or_else(|| UpgradeError::Failed(ClientError::Connect("no daemon is running".into())))?;
    let raw_pid = valid_pid(pid)
        .filter(|_| is_thurmd_pid(pid))
        .ok_or_else(|| UpgradeError::Failed(ClientError::Connect("no daemon is running".into())))?;
    if build.as_deref() == Some(thurm_proto::BUILD) {
        return Ok(pid);
    }
    let mut req = socket.as_os_str().to_owned();
    req.push(".upgrade");
    std::fs::write(PathBuf::from(req), daemon.as_os_str().as_encoded_bytes())
        .map_err(|e| UpgradeError::Failed(e.into()))?;
    if unsafe { libc::kill(raw_pid, libc::SIGUSR2) } != 0 {
        return Err(UpgradeError::Failed(std::io::Error::last_os_error().into()));
    }
    // The daemon checks for the signal every 100 ms, then saves, execs and adopts its panes.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        std::thread::sleep(Duration::from_millis(100));
        if let Ok((_, Some(b))) = probe_daemon(socket)
            && b == thurm_proto::BUILD
        {
            return Ok(pid);
        }
        if Instant::now() > deadline {
            return Err(UpgradeError::Failed(ClientError::Daemon(
                "thurmd did not upgrade (see thurmd.log)".into(),
            )));
        }
    }
}

/// Bundled macOS helper app path for `thurmd` relative to `Contents/Helpers`.
pub const BUNDLED_DAEMON: &str = "Thurm Daemon.app/Contents/MacOS/thurmd";

/// Locate `thurmd` inside `dir`: the macOS helper bundle first, then a flat `thurmd`.
pub fn find_daemon_in(dir: &Path) -> Option<PathBuf> {
    let bundled = dir.join(BUNDLED_DAEMON);
    if bundled.is_file() {
        return Some(bundled);
    }
    let flat = dir.join("thurmd");
    flat.is_file().then_some(flat)
}

/// Locate `thurmd`: next to the current executable (or its symlink target), then on PATH.
pub fn find_daemon() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent()
            && let Some(p) = find_daemon_in(dir)
        {
            return Some(p);
        }
        if let Ok(real) = std::fs::canonicalize(&exe)
            && real != exe
            && let Some(dir) = real.parent()
            && let Some(p) = find_daemon_in(dir)
        {
            return Some(p);
        }
    }
    thurm_config::which("thurmd")
}

/// Connects to the daemon socket at `path`, which must be served by this user: another user
/// who got to a shared directory first must not receive our keystrokes.
pub fn connect_daemon(path: &Path) -> std::io::Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    if !thurm_config::peer_is_same_user(&stream) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is served by another user", path.display()),
        ));
    }
    Ok(stream)
}

fn connect_socket(opts: &ConnectOptions<'_>) -> Result<UnixStream, ClientError> {
    match connect_daemon(&opts.socket) {
        Ok(s) => return Ok(s),
        Err(e) if opts.spawn_daemon.is_none() => return Err(ClientError::Connect(e.to_string())),
        Err(_) => {}
    }
    let daemon = opts.spawn_daemon.expect("checked above");
    // The launcher process exits right after forking the real daemon.
    spawn_launcher(daemon, &opts.socket)
        .map_err(|e| ClientError::Connect(format!("spawning {}: {e}", daemon.display())))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match connect_daemon(&opts.socket) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() > deadline => return Err(ClientError::Connect(e.to_string())),
            Err(_) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

/// Runs `daemon --daemonize --socket SOCKET` and waits for the launcher to exit.
#[cfg(not(target_os = "macos"))]
fn spawn_launcher(daemon: &Path, socket: &Path) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new(daemon);
    cmd.arg("--daemonize").arg("--socket").arg(socket);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn()?.wait().map(|_| ())
}

/// Like the portable version, but the daemon is its own "responsible process". macOS attributes
/// Local Network (and other privacy) access of a process to the app that spawned it; a daemon
/// that outlives that app (every `--install`, update or quit) would then be attributed to a
/// process that no longer exists, and every shell under it gets "No route to host" on the LAN
/// with no prompt. Disclaimed, the daemon is judged by its own bundle (`Thurm Daemon.app`),
/// the same as when launchd starts it at login. It is spawned directly (`--detached`, a new
/// session) rather than through a launcher that forks and exits: the forked daemon would be
/// attributed to that launcher's pid.
#[cfg(target_os = "macos")]
fn spawn_launcher(daemon: &Path, socket: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let args = [
        b"--detached".as_slice(),
        b"--socket",
        socket.as_os_str().as_bytes(),
    ];
    let pid = spawn_disclaimed(daemon, &args)?;
    // The daemon outlives us or not; either way its exit is collected.
    std::thread::spawn(move || {
        let mut status = 0;
        while unsafe { libc::waitpid(pid, &mut status, 0) } < 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {}
    });
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn env_snapshot_from<I, K, V>(vars: I) -> Vec<std::ffi::CString>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<std::ffi::OsStr>,
    V: AsRef<std::ffi::OsStr>,
{
    use std::os::unix::ffi::OsStrExt;
    vars.into_iter()
        .filter_map(|(k, v)| {
            let kb = k.as_ref().as_bytes();
            let vb = v.as_ref().as_bytes();
            if kb.contains(&0) || vb.contains(&0) {
                return None;
            }
            let mut entry = Vec::with_capacity(kb.len() + 1 + vb.len());
            entry.extend_from_slice(kb);
            entry.push(b'=');
            entry.extend_from_slice(vb);
            std::ffi::CString::new(entry).ok()
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn snapshot_env() -> Vec<std::ffi::CString> {
    env_snapshot_from(std::env::vars_os())
}

/// `posix_spawn` of `prog` with `args` and this process's environment, responsibility
/// disclaimed, in a session of its own and with `/dev/null` for stdio.
#[cfg(target_os = "macos")]
fn spawn_disclaimed(prog: &Path, args: &[&[u8]]) -> std::io::Result<libc::pid_t> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        // libSystem, not in the libc crate.
        fn responsibility_spawnattrs_setdisclaim(
            attr: *mut libc::posix_spawnattr_t,
            disclaim: libc::c_int,
        ) -> libc::c_int;
    }

    const POSIX_SPAWN_SETSID: libc::c_short = 0x0400;

    let cstr = |b: &[u8]| CString::new(b).map_err(|_| std::io::Error::other("argument has a NUL"));
    let prog = cstr(prog.as_os_str().as_bytes())?;
    let mut owned = vec![prog.clone()];
    for a in args {
        owned.push(cstr(a)?);
    }
    let mut argv: Vec<*mut libc::c_char> = owned.iter().map(|a| a.as_ptr().cast_mut()).collect();
    argv.push(std::ptr::null_mut());

    let env_owned = snapshot_env();
    let mut envp: Vec<*mut libc::c_char> =
        env_owned.iter().map(|e| e.as_ptr().cast_mut()).collect();
    envp.push(std::ptr::null_mut());

    let check = |rc: libc::c_int| match rc {
        0 => Ok(()),
        e => Err(std::io::Error::from_raw_os_error(e)),
    };

    // SAFETY: the attr and file actions are initialized before use and destroyed on every
    // path; `owned` and `env_owned` outlive `posix_spawn`.
    unsafe {
        let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
        check(libc::posix_spawnattr_init(&mut attr))?;
        let mut actions: libc::posix_spawn_file_actions_t = std::mem::zeroed();
        if let Err(e) = check(libc::posix_spawn_file_actions_init(&mut actions)) {
            libc::posix_spawnattr_destroy(&mut attr);
            return Err(e);
        }
        let spawned = (|| {
            // Best effort: without it the daemon still starts, as it did before.
            let _ = responsibility_spawnattrs_setdisclaim(&mut attr, 1);
            let flags = POSIX_SPAWN_SETSID
                | (libc::POSIX_SPAWN_CLOEXEC_DEFAULT as libc::c_short)
                | (libc::POSIX_SPAWN_SETSIGDEF as libc::c_short)
                | (libc::POSIX_SPAWN_SETSIGMASK as libc::c_short);
            check(libc::posix_spawnattr_setflags(&mut attr, flags))?;
            let mut sigmask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut sigmask);
            check(libc::posix_spawnattr_setsigmask(&mut attr, &sigmask))?;
            let mut sigdefault: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&mut sigdefault);
            check(libc::posix_spawnattr_setsigdefault(&mut attr, &sigdefault))?;
            let devnull = c"/dev/null";
            for (fd, mode) in [
                (0, libc::O_RDONLY),
                (1, libc::O_WRONLY),
                (2, libc::O_WRONLY),
            ] {
                check(libc::posix_spawn_file_actions_addopen(
                    &mut actions,
                    fd,
                    devnull.as_ptr(),
                    mode,
                    0,
                ))?;
            }
            let mut pid: libc::pid_t = 0;
            check(libc::posix_spawn(
                &mut pid,
                prog.as_ptr(),
                &actions,
                &attr,
                argv.as_ptr(),
                envp.as_ptr(),
            ))?;
            Ok(pid)
        })();
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attr);
        spawned
    }
}

impl Client {
    /// Connect (spawning the daemon if allowed), say hello, and start the reader thread.
    /// `on_event` runs on the reader thread; `on_disconnect` runs once when the connection drops.
    pub fn connect(
        opts: ConnectOptions<'_>,
        on_event: impl Fn(Event) + Send + 'static,
        on_disconnect: impl FnOnce() + Send + 'static,
    ) -> Result<Arc<Client>, ClientError> {
        Self::connect_with(opts, &[], on_event, on_disconnect)
    }

    /// Like [`Client::connect`], with `extra_capabilities` in the Hello besides the build's.
    pub fn connect_with(
        opts: ConnectOptions<'_>,
        extra_capabilities: &[&str],
        on_event: impl Fn(Event) + Send + 'static,
        on_disconnect: impl FnOnce() + Send + 'static,
    ) -> Result<Arc<Client>, ClientError> {
        Self::connect_with_timeout(opts, extra_capabilities, None, on_event, on_disconnect)
    }

    /// Like [`Client::connect_with`], giving the Hello at most `hello_timeout`.
    pub fn connect_with_timeout(
        opts: ConnectOptions<'_>,
        extra_capabilities: &[&str],
        hello_timeout: Option<Duration>,
        on_event: impl Fn(Event) + Send + 'static,
        on_disconnect: impl FnOnce() + Send + 'static,
    ) -> Result<Arc<Client>, ClientError> {
        let stream = connect_socket(&opts)?;
        Self::from_stream_timeout(
            stream,
            opts.client_name,
            opts.ui,
            extra_capabilities,
            hello_timeout,
            on_event,
            on_disconnect,
        )
    }

    /// Like [`Client::connect`], over an already connected stream: the daemon socket, or one end
    /// of a pair whose other end a transport (an in-process ssh channel) relays to the daemon.
    pub fn from_stream(
        stream: UnixStream,
        client_name: &str,
        ui: bool,
        extra_capabilities: &[&str],
        on_event: impl Fn(Event) + Send + 'static,
        on_disconnect: impl FnOnce() + Send + 'static,
    ) -> Result<Arc<Client>, ClientError> {
        Self::from_stream_timeout(
            stream,
            client_name,
            ui,
            extra_capabilities,
            None,
            on_event,
            on_disconnect,
        )
    }
}

/// Opt-in handoff gate for [`Client::from_stream_timeout_with_handoff`].
///
/// When passed to [`Client::from_stream_timeout_with_handoff`], the reader thread pauses
/// immediately after delivering the initial `Hello` reply (`id == 1`) and before reading any
/// post-Hello frames. This lets callers bound and replay pre-Hello events and commit their event
/// callbacks before live post-Hello bursts arrive.
///
/// Dropping this gate automatically releases the paused reader so failure, cancellation, or
/// unwind paths can never deadlock the reader thread.
pub struct HelloHandoffGate {
    state: Arc<(Mutex<bool>, Condvar)>,
}

struct HelloHandoffWaiter {
    state: Arc<(Mutex<bool>, Condvar)>,
}

impl HelloHandoffWaiter {
    fn wait(self) {
        let (mu, cv) = &*self.state;
        let mut released = mu.lock();
        while !*released {
            cv.wait(&mut released);
        }
    }
}

impl HelloHandoffGate {
    pub fn new() -> Self {
        Self {
            state: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    /// Releases the paused reader thread to continue processing post-Hello frames. Idempotent.
    pub fn release(&self) {
        let (mu, cv) = &*self.state;
        let mut released = mu.lock();
        if !*released {
            *released = true;
            cv.notify_all();
        }
    }

    fn waiter(&self) -> HelloHandoffWaiter {
        HelloHandoffWaiter {
            state: Arc::clone(&self.state),
        }
    }
}

impl Default for HelloHandoffGate {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HelloHandoffGate {
    fn drop(&mut self) {
        self.release();
    }
}

impl Client {
    /// Like [`Client::from_stream`], giving the Hello at most `hello_timeout`. Whenever the
    /// Hello fails the stream is shut down, so the reader (and whatever relays the stream) ends.
    pub fn from_stream_timeout(
        stream: UnixStream,
        client_name: &str,
        ui: bool,
        extra_capabilities: &[&str],
        hello_timeout: Option<Duration>,
        on_event: impl Fn(Event) + Send + 'static,
        on_disconnect: impl FnOnce() + Send + 'static,
    ) -> Result<Arc<Client>, ClientError> {
        Self::from_stream_timeout_with_handoff(
            stream,
            client_name,
            ui,
            extra_capabilities,
            hello_timeout,
            None,
            on_event,
            on_disconnect,
        )
    }

    /// Like [`Client::from_stream_timeout`], optionally pausing `thurm-client-reader` right after
    /// delivering the initial `Hello` reply until `hello_handoff` is released or dropped.
    #[allow(clippy::too_many_arguments)]
    pub fn from_stream_timeout_with_handoff(
        stream: UnixStream,
        client_name: &str,
        ui: bool,
        extra_capabilities: &[&str],
        hello_timeout: Option<Duration>,
        hello_handoff: Option<&HelloHandoffGate>,
        on_event: impl Fn(Event) + Send + 'static,
        on_disconnect: impl FnOnce() + Send + 'static,
    ) -> Result<Arc<Client>, ClientError> {
        stream.set_nonblocking(true)?;
        let read_half = stream.try_clone()?;
        let closer = stream.try_clone()?;
        let client_closer = stream.try_clone()?;
        let direct_stream = stream.try_clone()?;
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let high_pri_queued_bytes = Arc::new(AtomicUsize::new(0));
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let bulk_queued_bytes = Arc::new(AtomicUsize::new(0));
        let outbox = OutboxState::new();
        let epoch = Instant::now();
        let last_heard_ms = Arc::new(AtomicU64::new(0));
        let keepalive_stop = Arc::new((
            Mutex::new(KeepaliveState {
                stopped: false,
                ping_reply: None,
            }),
            Condvar::new(),
        ));

        let writer_alive = alive.clone();
        let writer_outbox = outbox.clone();
        std::thread::Builder::new()
            .name("thurm-client-writer".into())
            .spawn(move || {
                interactive_qos();
                run_writer(stream, writer_outbox, writer_alive);
            })?;

        let client = Arc::new(Client {
            outbox: outbox.clone(),
            direct_stream,
            high_pri_queued_bytes,
            queued_bytes,
            bulk_queued_bytes,
            max_queued_bytes: AtomicUsize::new(MAX_QUEUED_WRITE_BYTES),
            closer: client_closer,
            pending: pending.clone(),
            next_id: AtomicU64::new(1),
            alive: alive.clone(),
            forced_close: AtomicBool::new(false),
            epoch,
            last_heard_ms: last_heard_ms.clone(),
            keepalive_started: AtomicBool::new(false),
            keepalive_stop: keepalive_stop.clone(),
            hello: Mutex::new(None),
        });

        let mut handoff_waiter = hello_handoff.map(HelloHandoffGate::waiter);
        std::thread::Builder::new()
            .name("thurm-client-reader".into())
            .spawn(move || {
                interactive_qos();
                // However this thread ends (a panic in `on_event` too), requests still waiting
                // get an error instead of waiting forever, and the writer thread exits too.
                struct Finish(
                    Arc<AtomicBool>,
                    Pending,
                    Arc<OutboxState>,
                    Arc<(Mutex<KeepaliveState>, Condvar)>,
                );
                impl Drop for Finish {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Relaxed);
                        let drained: Vec<_> = self.1.lock().drain().collect();
                        for (id, reply) in drained {
                            reply.deliver(id, Err("disconnected".into()));
                        }
                        self.2.signal_shutdown(true);
                        let (mu, cv) = &*self.3;
                        mu.lock().stopped = true;
                        cv.notify_all();
                    }
                }
                let finish = Finish(alive.clone(), pending.clone(), outbox, keepalive_stop);
                let mut reader = BufReader::with_capacity(256 * 1024, PollReader(read_half));
                while let Ok(Some(frame)) = codec::read_frame(&mut reader) {
                    last_heard_ms.store(elapsed_ms(epoch), Ordering::Release);
                    // A message of a newer daemon this client can't decode is skipped (the frames
                    // after it are intact); a response still ends its request, with an error.
                    let Ok(msg) = codec::decode_message(&frame) else {
                        if let Some(id) = codec::response_id(&frame) {
                            let reply = pending.lock().remove(&id);
                            if let Some(reply) = reply {
                                reply.deliver(id, Err(UNREADABLE_ANSWER.into()));
                            }
                            if id == 1
                                && let Some(waiter) = handoff_waiter.take()
                            {
                                waiter.wait();
                            }
                        }
                        continue;
                    };
                    match msg {
                        ServerMessage::Response { id, result } => {
                            let reply = pending.lock().remove(&id);
                            if let Some(reply) = reply {
                                reply.deliver(id, result);
                            }
                            if id == 1
                                && let Some(waiter) = handoff_waiter.take()
                            {
                                waiter.wait();
                            }
                        }
                        ServerMessage::Event(ev) => on_event(ev),
                    }
                }
                drop(finish);
                on_disconnect();
            })?;

        let hello = client
            .request_timeout(
                Request::Hello {
                    client: client_name.to_owned(),
                    version: PROTOCOL_VERSION,
                    ui,
                    capabilities: thurm_proto::CAPABILITIES
                        .iter()
                        .chain(extra_capabilities)
                        .map(|c| (*c).to_owned())
                        .collect(),
                },
                hello_timeout,
            )
            .inspect_err(|_| {
                client.force_close();
                let _ = closer.shutdown(std::net::Shutdown::Both);
            })?;
        if let Response::Hello {
            version,
            capabilities,
            ..
        } = &hello
            && !thurm_proto::hello_compatible(*version, capabilities)
        {
            client.force_close();
            let _ = closer.shutdown(std::net::Shutdown::Both);
            // Callers read the daemon's version from the "protocol mismatch: daemon N" form and
            // upgrade it in place, so an older build of this very version keeps it.
            let why = if thurm_proto::protocol_compatible(*version) {
                format!(
                    ": the daemon is an older build of protocol {version} (without {}), whose \
                     answers this client cannot read; upgrade it",
                    thurm_proto::CAP_ACTIVE_SIZE
                )
            } else {
                String::new()
            };
            return Err(ClientError::Daemon(format!(
                "protocol mismatch: daemon {version}, client {PROTOCOL_VERSION}{why}"
            )));
        }
        client
            .last_heard_ms
            .store(elapsed_ms(client.epoch), Ordering::Release);
        *client.hello.lock() = Some(hello);
        Ok(client)
    }

    /// Sends `Request::Ping` through the synchronized write path while dropping the strong
    /// `Arc<Client>` immediately before waiting for the reply, so dropping the last external
    /// `Arc<Client>` triggers `Client::drop` and wakes `stop` without waiting for `ping_wait`.
    fn send_keepalive_ping(
        weak: &std::sync::Weak<Client>,
        stop: &Arc<(Mutex<KeepaliveState>, Condvar)>,
        pending: &Pending,
        ping_wait: Duration,
    ) -> Result<Response, ClientError> {
        let deadline = Instant::now() + ping_wait;
        let id = {
            let Some(client) = weak.upgrade() else {
                return Err(ClientError::Disconnected);
            };
            if !client.is_alive() {
                return Err(ClientError::Disconnected);
            }
            let id = client.next_id.fetch_add(1, Ordering::Relaxed);
            {
                let mut st = stop.0.lock();
                if st.stopped {
                    return Err(ClientError::Disconnected);
                }
                st.ping_reply = None;
            }
            client
                .pending
                .lock()
                .insert(id, PendingReply::Keepalive(stop.clone()));
            if let Err(e) = client.write_by(
                &Envelope {
                    id,
                    request: Request::Ping,
                },
                Some(deadline),
            ) {
                client.pending.lock().remove(&id);
                return Err(e);
            }
            id
        };

        let (mu, cv) = &**stop;
        let mut st = mu.lock();
        let mut timed_out = false;
        loop {
            if st.stopped {
                drop(st);
                pending.lock().remove(&id);
                return Err(ClientError::Disconnected);
            }
            if let Some((reply_id, _)) = &st.ping_reply
                && *reply_id == id
            {
                let (_, result) = st.ping_reply.take().expect("checked above");
                drop(st);
                return match result {
                    Err(e) if e == "disconnected" => Err(ClientError::Disconnected),
                    other => other.map_err(ClientError::Daemon),
                };
            }
            if weak.strong_count() == 0 {
                drop(st);
                pending.lock().remove(&id);
                return Err(ClientError::Disconnected);
            }
            if timed_out {
                drop(st);
                pending.lock().remove(&id);
                return Err(ClientError::Timeout);
            }
            timed_out = Instant::now() >= deadline || cv.wait_until(&mut st, deadline).timed_out();
        }
    }

    fn silent_for(&self) -> Duration {
        Duration::from_millis(
            elapsed_ms(self.epoch).saturating_sub(self.last_heard_ms.load(Ordering::Acquire)),
        )
    }

    /// Starts an idempotent background keepalive loop holding a weak reference to `self`.
    /// Sends an initial `Request::Ping` (so the daemon enables idle eviction) and periodically
    /// probes quiet connections, calling `force_close()` if nothing has been heard for
    /// `silent_limit`.
    pub fn enable_keepalive(self: &Arc<Self>, ping_every: Duration, silent_limit: Duration) {
        if ping_every.is_zero() || silent_limit.is_zero() {
            return;
        }
        if self.keepalive_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let stop = self.keepalive_stop.clone();
        let pending = self.pending.clone();
        let _ = std::thread::Builder::new()
            .name("thurm-client-keepalive".into())
            .spawn(move || {
                // Initial Ping so the daemon observes `ping_seen` on this desktop connection.
                let ping_wait = ping_every.min(silent_limit);
                let res = Self::send_keepalive_ping(&weak, &stop, &pending, ping_wait);
                if matches!(res, Err(ClientError::Disconnected)) {
                    return;
                }
                {
                    let Some(client) = weak.upgrade() else {
                        return;
                    };
                    if client.silent_for() >= silent_limit {
                        client.force_close();
                        return;
                    }
                }

                loop {
                    let wait_for = {
                        let Some(client) = weak.upgrade() else {
                            return;
                        };
                        if !client.is_alive() {
                            return;
                        }
                        let since = client.silent_for();
                        if since >= silent_limit {
                            client.force_close();
                            return;
                        }
                        ping_every.saturating_sub(since)
                    };

                    if !wait_for.is_zero() {
                        let (mu, cv) = &*stop;
                        let mut st = mu.lock();
                        let deadline = Instant::now() + wait_for;
                        while !st.stopped {
                            if cv.wait_until(&mut st, deadline).timed_out() {
                                break;
                            }
                        }
                        if st.stopped {
                            return;
                        }
                    }

                    let ping_wait = {
                        let Some(client) = weak.upgrade() else {
                            return;
                        };
                        if !client.is_alive() {
                            return;
                        }
                        let since = client.silent_for();
                        if since >= silent_limit {
                            client.force_close();
                            return;
                        }
                        if since >= ping_every {
                            Some(
                                silent_limit
                                    .saturating_sub(since)
                                    .min(ping_every)
                                    .max(Duration::from_millis(1)),
                            )
                        } else {
                            None
                        }
                    };

                    if let Some(ping_wait) = ping_wait {
                        let res = Self::send_keepalive_ping(&weak, &stop, &pending, ping_wait);
                        if matches!(res, Err(ClientError::Disconnected)) {
                            return;
                        }
                        let Some(client) = weak.upgrade() else {
                            return;
                        };
                        if client.silent_for() >= silent_limit {
                            client.force_close();
                            return;
                        }
                    }
                }
            });
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// Bytes currently queued or in-flight in the outgoing writer thread.
    pub fn queued_write_bytes(&self) -> usize {
        self.high_pri_queued_bytes
            .load(Ordering::Acquire)
            .saturating_add(self.queued_bytes.load(Ordering::Acquire))
            .saturating_add(self.bulk_queued_bytes.load(Ordering::Acquire))
    }

    /// Overrides the outgoing byte budget (test hook so stalled-peer backpressure tests do not
    /// need to encode tens of megabytes in unoptimized debug builds).
    #[doc(hidden)]
    pub fn set_max_queued_bytes(&self, bytes: usize) {
        self.max_queued_bytes.store(bytes, Ordering::Relaxed);
    }

    /// Waits for every frame accepted before this call to finish writing to the socket.
    pub fn flush(&self, timeout: Option<Duration>) -> Result<(), ClientError> {
        if !self.is_alive() {
            return Err(ClientError::Disconnected);
        }
        let (done_tx, done_rx) = bounded(1);
        {
            let mut ob = self.outbox.mu.lock();
            if ob.closed {
                return Err(ClientError::Disconnected);
            }
            let seq = ob.next_seq.saturating_sub(1);
            ob.flushes.push_back(FlushBarrier {
                seq,
                shutdown: false,
                done: done_tx,
            });
            self.outbox.cv.notify_one();
        }
        match timeout {
            None => done_rx.recv().map_err(|_| ClientError::Disconnected),
            Some(limit) => match done_rx.recv_timeout(limit) {
                Ok(()) => Ok(()),
                Err(RecvTimeoutError::Timeout) => Err(ClientError::Timeout),
                Err(RecvTimeoutError::Disconnected) => Err(ClientError::Disconnected),
            },
        }
    }

    /// Immediately shuts down the connection without waiting for queued writes to drain.
    /// Useful when tearing down a connection whose peer has stalled.
    pub fn force_close(&self) {
        self.forced_close.store(true, Ordering::Release);
        self.alive.store(false, Ordering::Relaxed);
        self.outbox.signal_shutdown(true);
        let (mu, cv) = &*self.keepalive_stop;
        mu.lock().stopped = true;
        cv.notify_all();
        let _ = self.closer.shutdown(std::net::Shutdown::Both);
    }

    fn reserve_write_bytes(
        &self,
        budget: WriteBudget,
        bytes: usize,
    ) -> Result<QueueGuard, ClientError> {
        // A single frame larger than the per-lane budget (e.g. a 32 MiB clipboard payload) is
        // allowed when that budget lane is completely idle, up to the protocol's max frame size;
        // once anything is in-flight or queued in that lane, total buffered bytes cannot exceed
        // its cap. Keeping high-priority, normal, and bulk budgets separate ensures a large bulk
        // clipboard/temp transfer cannot starve or disconnect concurrent keystrokes.
        if bytes > codec::MAX_MESSAGE.saturating_add(4) {
            return Err(ClientError::QueueFull);
        }
        let (counter, cap) = match budget {
            WriteBudget::HighPri => (
                &self.high_pri_queued_bytes,
                self.max_queued_bytes
                    .load(Ordering::Relaxed)
                    .min(MAX_HIGH_PRI_WRITE_BYTES),
            ),
            WriteBudget::Normal => (
                &self.queued_bytes,
                self.max_queued_bytes.load(Ordering::Relaxed),
            ),
            WriteBudget::Bulk => (
                &self.bulk_queued_bytes,
                MAX_QUEUED_BULK_BYTES.min(codec::MAX_MESSAGE.saturating_add(4)),
            ),
        };
        let mut cur = counter.load(Ordering::Acquire);
        loop {
            let Some(next) = cur.checked_add(bytes) else {
                return Err(ClientError::QueueFull);
            };
            if cur > 0 && next > cap {
                return Err(ClientError::QueueFull);
            }
            match counter.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Ok(QueueGuard {
                        counter: counter.clone(),
                        bytes,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    fn encode_checked(&self, env: &Envelope) -> Result<Vec<u8>, ClientError> {
        if !self.is_alive() {
            return Err(ClientError::Disconnected);
        }
        if matches!(env.request, Request::SearchPaths { .. })
            && !matches!(&*self.hello.lock(), Some(Response::Hello { capabilities, .. })
                if capabilities.iter().any(|c| c == thurm_proto::CAP_PATH_SEARCH))
        {
            return Err(ClientError::Daemon(
                "Update Thurm on this host to use Insert Path.".into(),
            ));
        }
        if matches!(env.request, Request::Ext { .. })
            && !matches!(&*self.hello.lock(), Some(Response::Hello { capabilities, .. })
                if capabilities.iter().any(|c| c == thurm_proto::CAP_EXT))
        {
            return Err(ClientError::Daemon(
                "this Thurm daemon has no actions or plugins yet; update Thurm on this host".into(),
            ));
        }
        if env.request.is_clipboard_tool()
            && !matches!(&*self.hello.lock(), Some(Response::Hello { capabilities, .. })
                if capabilities.iter().any(|c| c == thurm_proto::CAP_CLIP_QUERY))
        {
            return Err(ClientError::Daemon(
                "this Thurm daemon has no clipboard tools yet; restart it with `thurm daemon upgrade`"
                    .into(),
            ));
        }
        if matches!(env.request, Request::ResumeRecords { .. })
            && !matches!(&*self.hello.lock(), Some(Response::Hello { capabilities, .. })
                if capabilities.iter().any(|c| c == thurm_proto::CAP_PROGRAM_RESUME))
        {
            return Err(ClientError::Daemon(
                "this Thurm daemon does not support program resume yet; update Thurm on the host you connected to"
                    .into(),
            ));
        }
        if matches!(env.request, Request::ResumeRecordsV2 { .. })
            && !matches!(&*self.hello.lock(), Some(Response::Hello { capabilities, .. })
                if capabilities.iter().any(|c| c == thurm_proto::CAP_PROGRAM_RESUME_V2))
        {
            return Err(ClientError::Daemon(
                "this Thurm daemon does not support program resume v2 yet; update Thurm on the host you connected to"
                    .into(),
            ));
        }
        Ok(codec::encode(env)?)
    }

    fn submit_write(
        &self,
        priority: WritePriority,
        buf: Vec<u8>,
        deadline: Option<Instant>,
        done: Option<Sender<Result<(), ClientError>>>,
        state: Option<Arc<AtomicU8>>,
        mut guard: QueueGuard,
    ) -> Result<bool, ClientError> {
        let seq = {
            let mut ob = self.outbox.mu.lock();
            if ob.closed {
                return Err(ClientError::Disconnected);
            }
            let seq = ob.alloc_seq();
            if priority != WritePriority::Bulk
                && !ob.writer_busy
                && ob.is_completely_empty()
                && deadline.is_none_or(|d| Instant::now() < d)
            {
                ob.writer_busy = true;
                ob.active_direct_seq = Some(seq);
                seq
            } else {
                ob.push_job(
                    priority,
                    WriteJob {
                        seq,
                        priority,
                        buf,
                        offset: 0,
                        started: false,
                        deadline,
                        done,
                        state,
                        _guard: guard,
                    },
                );
                self.outbox.cv.notify_one();
                return Ok(false);
            }
        };

        let mut offset = 0usize;
        let mut err: Option<std::io::Error> = None;
        let mut s = &self.direct_stream;
        while offset < buf.len() {
            if let Some(d) = deadline
                && Instant::now() >= d
            {
                err = Some(std::io::ErrorKind::TimedOut.into());
                break;
            }
            match s.write(&buf[offset..]) {
                Ok(0) => {
                    err = Some(std::io::ErrorKind::WriteZero.into());
                    break;
                }
                Ok(n) => offset += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }

        if offset == buf.len() {
            let mut ob = self.outbox.mu.lock();
            ob.active_direct_seq = None;
            ob.writer_busy = false;
            if !ob.is_completely_empty() {
                self.outbox.cv.notify_one();
            }
            return Ok(true);
        }

        if let Some(e) = err {
            if e.kind() == std::io::ErrorKind::TimedOut && offset == 0 {
                let mut ob = self.outbox.mu.lock();
                ob.active_direct_seq = None;
                ob.writer_busy = false;
                if !ob.is_completely_empty() {
                    self.outbox.cv.notify_one();
                }
                return Err(ClientError::Timeout);
            }
            self.alive.store(false, Ordering::Relaxed);
            let _ = self.closer.shutdown(std::net::Shutdown::Both);
            {
                let mut ob = self.outbox.mu.lock();
                ob.active_direct_seq = None;
                ob.writer_busy = false;
                ob.closed = true;
                ob.shutdown_now = true;
                ob.clear_all();
                self.outbox.cv.notify_all();
            }
            return Err(if e.kind() == std::io::ErrorKind::TimedOut {
                ClientError::Timeout
            } else {
                ClientError::Io(e)
            });
        }

        // Hit WouldBlock before finishing: pin remainder in `partial_front` so neither High nor
        // Normal/Bulk frames can overtake a half-written frame on the wire.
        if offset > 0 {
            guard.counter.fetch_sub(offset, Ordering::AcqRel);
            guard.bytes -= offset;
            if let Some(st) = &state {
                st.store(WRITE_STARTED, Ordering::Release);
            }
        }
        let mut ob = self.outbox.mu.lock();
        if ob.closed {
            ob.active_direct_seq = None;
            ob.writer_busy = false;
            self.outbox.cv.notify_all();
            return Err(ClientError::Disconnected);
        }
        ob.partial_front = Some(WriteJob {
            seq,
            priority,
            buf,
            offset,
            started: offset > 0,
            deadline,
            done,
            state,
            _guard: guard,
        });
        ob.active_direct_seq = None;
        ob.writer_busy = false;
        self.outbox.cv.notify_one();
        Ok(false)
    }

    /// Writes `env` directly if the socket is idle, else through the priority writer thread, giving
    /// up at `deadline` (waiting in the queue included). A write cut off mid-message would leave
    /// the stream out of step, so a timeout once writing began closes the connection; one before
    /// (queued behind an earlier frame, or an expired deadline) only fails this request.
    fn write_by(&self, env: &Envelope, deadline: Option<Instant>) -> Result<(), ClientError> {
        let buf = self.encode_checked(env)?;
        if let Some(d) = deadline
            && d.saturating_duration_since(Instant::now()).is_zero()
        {
            return Err(ClientError::Timeout);
        }
        let priority = request_priority(&env.request, buf.len());
        let budget = write_budget(&env.request, buf.len());
        let guard = self.reserve_write_bytes(budget, buf.len())?;
        let (done_tx, done_rx) = bounded(1);
        let state = deadline.map(|_| Arc::new(AtomicU8::new(WRITE_QUEUED)));
        if self.submit_write(priority, buf, deadline, Some(done_tx), state.clone(), guard)? {
            return Ok(());
        }
        match deadline {
            None => done_rx.recv().map_err(|_| ClientError::Disconnected)?,
            Some(d) => match done_rx.recv_timeout(d.saturating_duration_since(Instant::now())) {
                Ok(res) => res,
                Err(RecvTimeoutError::Disconnected) => Err(ClientError::Disconnected),
                Err(RecvTimeoutError::Timeout) => {
                    let state = state.expect("set when deadline is Some");
                    if state
                        .compare_exchange(
                            WRITE_QUEUED,
                            WRITE_CANCELLED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        Err(ClientError::Timeout)
                    } else {
                        // The writer thread already started writing this frame with the same
                        // deadline; wait for it to finish (and update `alive` if it timed out
                        // mid-frame).
                        done_rx.recv().map_err(|_| ClientError::Disconnected)?
                    }
                }
            },
        }
    }

    /// Send and wait for the response (no timeout).
    pub fn request(&self, request: Request) -> Result<Response, ClientError> {
        self.request_timeout(request, None)
    }

    pub fn request_timeout(
        &self,
        request: Request,
        timeout: Option<Duration>,
    ) -> Result<Response, ClientError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = bounded(1);
        self.pending.lock().insert(id, PendingReply::Channel(tx));
        // One deadline for sending and for the answer.
        let deadline = timeout.map(|t| Instant::now() + t);
        if let Err(e) = self.write_by(&Envelope { id, request }, deadline) {
            self.pending.lock().remove(&id);
            return Err(e);
        }
        let result = match deadline {
            Some(d) => match rx.recv_timeout(d.saturating_duration_since(Instant::now())) {
                Ok(r) => r,
                Err(_) => {
                    // Its late answer has nobody to go to.
                    self.pending.lock().remove(&id);
                    return Err(ClientError::Timeout);
                }
            },
            None => rx.recv().map_err(|_| ClientError::Disconnected)?,
        };
        if matches!(&result, Err(e) if e == "disconnected") {
            return Err(ClientError::Disconnected);
        }
        result.map_err(ClientError::Daemon)
    }

    /// Fire and forget (id 0: the daemon sends no response). Attempts a non-blocking direct write
    /// when the socket is idle, else enqueues onto the FIFO writer thread without blocking the
    /// caller on socket I/O, rejecting with [`ClientError::QueueFull`] if the outgoing byte
    /// budget ([`MAX_QUEUED_WRITE_BYTES`]) is exhausted.
    pub fn send(&self, request: Request) -> Result<(), ClientError> {
        let env = Envelope { id: 0, request };
        let buf = self.encode_checked(&env)?;
        let priority = request_priority(&env.request, buf.len());
        let budget = write_budget(&env.request, buf.len());
        let guard = self.reserve_write_bytes(budget, buf.len())?;
        self.submit_write(priority, buf, None, None, None, guard)
            .map(|_| ())
    }

    /// Sends `request` with a real request id and delivers the daemon's reply (or `"disconnected"`)
    /// to `on_reply` without blocking the caller.
    pub fn send_with_reply(
        &self,
        request: Request,
        on_reply: impl FnOnce(Result<Response, String>) + Send + 'static,
    ) -> Result<(), ClientError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let env = Envelope { id, request };
        let buf = self.encode_checked(&env)?;
        let priority = request_priority(&env.request, buf.len());
        let budget = write_budget(&env.request, buf.len());
        let guard = self.reserve_write_bytes(budget, buf.len())?;
        self.pending
            .lock()
            .insert(id, PendingReply::Callback(Box::new(on_reply)));
        match self.submit_write(priority, buf, None, None, None, guard) {
            Ok(_) => Ok(()),
            Err(e) => {
                self.pending.lock().remove(&id);
                Err(e)
            }
        }
    }

    /// The daemon's capabilities, from its answer to the Hello.
    pub fn capabilities(&self) -> Vec<String> {
        match &*self.hello.lock() {
            Some(Response::Hello { capabilities, .. }) => capabilities.clone(),
            _ => Vec::new(),
        }
    }

    /// Whether the daemon listed `cap` in its answer to the Hello.
    pub fn has_capability(&self, cap: &str) -> bool {
        matches!(&*self.hello.lock(), Some(Response::Hello { capabilities, .. })
            if capabilities.iter().any(|c| c == cap))
    }

    /// Reserves a stream to TCP `port` on the daemon's host (loopback); open it with
    /// [`stream::open`] before the ticket expires.
    pub fn dial_begin(&self, port: u16) -> Result<stream::Ticket, ClientError> {
        self.dial_begin_timeout(port, None)
    }

    /// [`Client::dial_begin`], giving up after `timeout` when set.
    pub fn dial_begin_timeout(
        &self,
        port: u16,
        timeout: Option<Duration>,
    ) -> Result<stream::Ticket, ClientError> {
        if !self.has_capability(thurm_proto::CAP_STREAMS) {
            return Err(ClientError::Daemon(stream::NO_STREAMS.into()));
        }
        match self.request_timeout(Request::DialBegin { port }, timeout)? {
            Response::Ticket { ticket, expires_ms } => Ok(stream::Ticket { ticket, expires_ms }),
            _ => Err(ClientError::Daemon(UNREADABLE_ANSWER.into())),
        }
    }

    /// [`Client::dial_begin`] to the loopback address `at` only. A daemon without
    /// [`thurm_proto::CAP_DIAL_AT`] dials as for `Any` (`127.0.0.1`, then `[::1]`).
    pub fn dial_at(
        &self,
        port: u16,
        at: thurm_proto::stream::Loopback,
    ) -> Result<stream::Ticket, ClientError> {
        self.dial_at_timeout(port, at, None)
    }

    /// [`Client::dial_at`], giving up after `timeout` when set.
    pub fn dial_at_timeout(
        &self,
        port: u16,
        at: thurm_proto::stream::Loopback,
        timeout: Option<Duration>,
    ) -> Result<stream::Ticket, ClientError> {
        if at.is_any() || !self.has_capability(thurm_proto::CAP_DIAL_AT) {
            return self.dial_begin_timeout(port, timeout);
        }
        match self.request_timeout(Request::DialAt { port, at }, timeout)? {
            Response::Ticket { ticket, expires_ms } => Ok(stream::Ticket { ticket, expires_ms }),
            _ => Err(ClientError::Daemon(UNREADABLE_ANSWER.into())),
        }
    }

    /// Reserves a stream that writes a file of `size` bytes for `pane` on the daemon's host,
    /// alone or as part of `batch` ([`Request::UploadBegin`]); open it with [`stream::open`]
    /// before the ticket expires.
    pub fn upload_begin(
        &self,
        pane: thurm_proto::PaneId,
        name: &str,
        size: u64,
        batch: Option<thurm_proto::UploadBatch>,
    ) -> Result<stream::Ticket, ClientError> {
        self.upload_begin_with(
            pane,
            name,
            size,
            batch,
            thurm_proto::UploadDestination::Drops,
            thurm_proto::UploadEntryKind::File,
            None,
            None,
        )
    }

    /// Like [`Client::upload_begin`], specifying destination, entry kind, permission mode,
    /// and top-level root index for direct-to-CWD file and folder uploads
    /// ([`thurm_proto::CAP_TRANSFER_CWD`]).
    ///
    /// `entry_kind` (other than [`thurm_proto::UploadEntryKind::File`]), `mode`, and `root_index`
    /// apply only to [`thurm_proto::UploadDestination::PaneCwd`] and are rejected when
    /// `destination` is [`thurm_proto::UploadDestination::Drops`].
    #[allow(clippy::too_many_arguments)]
    pub fn upload_begin_with(
        &self,
        pane: thurm_proto::PaneId,
        name: &str,
        size: u64,
        batch: Option<thurm_proto::UploadBatch>,
        destination: thurm_proto::UploadDestination,
        entry_kind: thurm_proto::UploadEntryKind,
        mode: Option<u32>,
        root_index: Option<u32>,
    ) -> Result<stream::Ticket, ClientError> {
        if !self.has_capability(thurm_proto::CAP_TRANSFER) {
            return Err(ClientError::Daemon(NO_TRANSFER.into()));
        }
        if destination == thurm_proto::UploadDestination::Drops {
            if entry_kind != thurm_proto::UploadEntryKind::File {
                return Err(ClientError::Daemon(
                    "folders can only be uploaded to the pane working directory".into(),
                ));
            }
            if mode.is_some() || root_index.is_some() {
                return Err(ClientError::Daemon(
                    "mode and root_index are only supported for pane working directory uploads"
                        .into(),
                ));
            }
        }
        let needs_cwd_cap = destination != thurm_proto::UploadDestination::Drops;
        if needs_cwd_cap && !self.has_capability(thurm_proto::CAP_TRANSFER_CWD) {
            return Err(ClientError::Daemon(
                "this host's thurmd needs an update to upload directly to the working directory or send folders".into(),
            ));
        }
        let req = if needs_cwd_cap {
            Request::UploadBeginCwd {
                pane,
                name: name.to_owned(),
                size,
                batch,
                destination,
                entry_kind,
                mode,
                root_index,
            }
        } else {
            Request::UploadBegin {
                pane,
                name: name.to_owned(),
                size,
                batch,
            }
        };
        match self.request(req)? {
            Response::Ticket { ticket, expires_ms } => Ok(stream::Ticket { ticket, expires_ms }),
            _ => Err(ClientError::Daemon(UNREADABLE_ANSWER.into())),
        }
    }

    /// Asks for the file at `path` as `pane` sees it ([`Request::DownloadBegin`]): its details,
    /// and a ticket for a stream sending it unless `if_version` is still its version.
    pub fn download_begin(
        &self,
        pane: thurm_proto::PaneId,
        path: &str,
        if_version: Option<&str>,
    ) -> Result<thurm_proto::DownloadInfo, ClientError> {
        if !self.has_capability(thurm_proto::CAP_TRANSFER) {
            return Err(ClientError::Daemon(NO_TRANSFER.into()));
        }
        match self.request(Request::DownloadBegin {
            pane,
            path: path.to_owned(),
            if_version: if_version.map(str::to_owned),
        })? {
            Response::Download(info) => Ok(info),
            _ => Err(ClientError::Daemon(UNREADABLE_ANSWER.into())),
        }
    }
}

impl Client {
    /// Reserves a stream that writes a file of `size` bytes at `path` on the daemon's host
    /// ([`Request::CopyTo`]); open it with [`stream::open`] before the ticket expires. Also
    /// where the file goes there.
    pub fn copy_to_begin(
        &self,
        path: &str,
        name: &str,
        size: u64,
        mode: u32,
        replace: bool,
    ) -> Result<(stream::Ticket, String), ClientError> {
        if !self.has_capability(thurm_proto::CAP_COPY) {
            return Err(ClientError::Daemon(NO_COPY.into()));
        }
        match self.request(Request::CopyTo {
            path: path.to_owned(),
            name: name.to_owned(),
            size,
            mode,
            replace,
        })? {
            Response::CopyTicket {
                ticket,
                expires_ms,
                path,
            } => Ok((stream::Ticket { ticket, expires_ms }, path)),
            _ => Err(ClientError::Daemon(UNREADABLE_ANSWER.into())),
        }
    }

    /// Asks for the file at `path` on the daemon's host ([`Request::CopyFrom`]): its details,
    /// and a ticket for a stream sending it.
    pub fn copy_from_begin(&self, path: &str) -> Result<thurm_proto::DownloadInfo, ClientError> {
        if !self.has_capability(thurm_proto::CAP_COPY) {
            return Err(ClientError::Daemon(NO_COPY.into()));
        }
        match self.request(Request::CopyFrom {
            path: path.to_owned(),
        })? {
            Response::Download(info) => Ok(info),
            _ => Err(ClientError::Daemon(UNREADABLE_ANSWER.into())),
        }
    }
}

fn run_writer(stream: UnixStream, outbox: Arc<OutboxState>, writer_alive: Arc<AtomicBool>) {
    // Ensure every exit path (write/flush error, shutdown, or panic) marks the writer dead,
    // closes the outbox, clears `writer_busy`, drops queued commands, and wakes all waiters.
    struct FinishWriter(Arc<OutboxState>, Arc<AtomicBool>);
    impl Drop for FinishWriter {
        fn drop(&mut self) {
            self.1.store(false, Ordering::Relaxed);
            self.0.signal_shutdown(true);
        }
    }
    let _finish = FinishWriter(outbox.clone(), writer_alive.clone());
    let mut writer = BufWriter::with_capacity(64 * 1024, PollWriter(stream));
    let mut pending_dones: Vec<Sender<Result<(), ClientError>>> = Vec::new();
    let mut pending_guards: Vec<QueueGuard> = Vec::new();

    let flush_batch = |writer: &mut BufWriter<PollWriter>,
                       pending_dones: &mut Vec<Sender<Result<(), ClientError>>>,
                       pending_guards: &mut Vec<QueueGuard>|
     -> bool {
        if writer.buffer().is_empty() && pending_dones.is_empty() && pending_guards.is_empty() {
            return true;
        }
        match writer.flush() {
            Ok(()) => {
                for tx in pending_dones.drain(..) {
                    let _ = tx.send(Ok(()));
                }
                pending_guards.clear();
                true
            }
            Err(e) => {
                let kind = e.kind();
                let msg = e.to_string();
                writer_alive.store(false, Ordering::Relaxed);
                let _ = writer.get_ref().0.shutdown(std::net::Shutdown::Both);
                for tx in pending_dones.drain(..) {
                    let _ = tx.send(Err(ClientError::Io(std::io::Error::new(kind, msg.clone()))));
                }
                pending_guards.clear();
                false
            }
        }
    };

    enum WriterWork {
        Flush(FlushBarrier),
        Job(WriteJob),
    }

    loop {
        let mut current = {
            let mut ob = outbox.mu.lock();
            loop {
                if ob.shutdown_now {
                    return;
                }
                if !ob.writer_busy {
                    if let Some(barrier) = ob.pop_ready_flush() {
                        ob.writer_busy = true;
                        break WriterWork::Flush(barrier);
                    }
                    if let Some(job) = ob.pop_next_job() {
                        ob.writer_busy = true;
                        break WriterWork::Job(job);
                    }
                }
                outbox.cv.wait(&mut ob);
            }
        };

        let mut batch_frames = 0usize;
        loop {
            match current {
                WriterWork::Flush(barrier) => {
                    batch_frames = 0;
                    let ok = flush_batch(&mut writer, &mut pending_dones, &mut pending_guards);
                    if !ok {
                        return;
                    }
                    let _ = barrier.done.send(());
                    if barrier.shutdown {
                        return;
                    }
                }
                WriterWork::Job(mut job) => {
                    let cancelled = if !job.started {
                        if let Some(state) = &job.state {
                            if job.deadline.is_some_and(|d| Instant::now() >= d) {
                                let _ = state.compare_exchange(
                                    WRITE_QUEUED,
                                    WRITE_CANCELLED,
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                );
                                if let Some(done) = job.done.take() {
                                    let _ = done.send(Err(ClientError::Timeout));
                                }
                                true
                            } else {
                                state
                                    .compare_exchange(
                                        WRITE_QUEUED,
                                        WRITE_STARTED,
                                        Ordering::AcqRel,
                                        Ordering::Acquire,
                                    )
                                    .is_err()
                            }
                        } else if job.deadline.is_some_and(|d| Instant::now() >= d) {
                            if let Some(done) = job.done.take() {
                                let _ = done.send(Err(ClientError::Timeout));
                            }
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };

                    if !cancelled {
                        if job.deadline.is_none() && job.offset == 0 {
                            if let Err(e) = writer.write_all(&job.buf) {
                                let kind = e.kind();
                                let msg = e.to_string();
                                writer_alive.store(false, Ordering::Relaxed);
                                let _ = writer.get_ref().0.shutdown(std::net::Shutdown::Both);
                                for tx in pending_dones.drain(..) {
                                    let _ = tx.send(Err(ClientError::Io(std::io::Error::new(
                                        kind,
                                        msg.clone(),
                                    ))));
                                }
                                if let Some(done) = job.done {
                                    let _ = done.send(Err(ClientError::Io(e)));
                                }
                                pending_guards.clear();
                                return;
                            }
                            if let Some(done) = job.done {
                                pending_dones.push(done);
                            }
                            pending_guards.push(job._guard);
                            batch_frames += 1;

                            let has_pending_dones = !pending_dones.is_empty();
                            let buf_rem = writer.capacity().saturating_sub(writer.buffer().len());
                            let next_batchable = if has_pending_dones && batch_frames >= 16 {
                                None
                            } else {
                                let mut ob = outbox.mu.lock();
                                if ob.shutdown_now {
                                    return;
                                }
                                if !ob.has_ready_flush()
                                    && matches!(
                                        ob.peek_next_lane_and_job(),
                                        Some((prio, j))
                                            if j.deadline.is_none()
                                                && j.offset == 0
                                                && (!has_pending_dones
                                                    || (prio != WritePriority::Bulk
                                                        && j.buf.len() <= buf_rem))
                                    )
                                {
                                    ob.pop_next_job()
                                } else {
                                    None
                                }
                            };
                            if let Some(next) = next_batchable {
                                current = WriterWork::Job(next);
                                continue;
                            }
                            batch_frames = 0;
                            if !flush_batch(&mut writer, &mut pending_dones, &mut pending_guards) {
                                return;
                            }
                        } else {
                            batch_frames = 0;
                            if !flush_batch(&mut writer, &mut pending_dones, &mut pending_guards) {
                                if let Some(done) = job.done {
                                    let _ = done.send(Err(ClientError::Disconnected));
                                }
                                return;
                            }
                            let (res, broken) = write_frame(
                                &mut writer.get_mut().0,
                                &job.buf[job.offset..],
                                job.started,
                                job.deadline,
                            );
                            if broken {
                                writer_alive.store(false, Ordering::Relaxed);
                                let _ = writer.get_ref().0.shutdown(std::net::Shutdown::Both);
                            }
                            if let Some(done) = job.done {
                                let _ = done.send(res);
                            }
                            drop(job._guard);
                            if broken {
                                return;
                            }
                        }
                    }
                }
            }

            let mut ob = outbox.mu.lock();
            if ob.shutdown_now {
                return;
            }
            if let Some(barrier) = ob.pop_ready_flush() {
                current = WriterWork::Flush(barrier);
            } else if let Some(next) = ob.pop_next_job() {
                current = WriterWork::Job(next);
            } else {
                ob.writer_busy = false;
                break;
            }
        }
    }
}

/// Writes one encoded frame to non-blocking `stream`, respecting `deadline`. Returns
/// `(result, broken)` where `broken` is true whenever the stream can no longer be used safely
/// (partial write timeout or socket error).
fn write_frame(
    stream: &mut UnixStream,
    buf: &[u8],
    mut started: bool,
    deadline: Option<Instant>,
) -> (Result<(), ClientError>, bool) {
    let mut rest = buf;
    while !rest.is_empty() {
        if let Some(d) = deadline
            && d.saturating_duration_since(Instant::now()).is_zero()
        {
            return (Err(ClientError::Timeout), started);
        }
        match stream.write(rest) {
            Ok(0) => {
                return (
                    Err(ClientError::Io(std::io::ErrorKind::WriteZero.into())),
                    true,
                );
            }
            Ok(n) => {
                started = true;
                rest = &rest[n..];
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let timeout_ms = match deadline {
                    None => -1,
                    Some(d) => {
                        let left = d.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            return (Err(ClientError::Timeout), started);
                        }
                        left.as_millis().clamp(1, i32::MAX as u128) as i32
                    }
                };
                match poll_fd(stream.as_raw_fd(), libc::POLLOUT, timeout_ms) {
                    Ok(()) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                        return (Err(ClientError::Timeout), started);
                    }
                    Err(e) => return (Err(e.into()), true),
                }
            }
            Err(e) => return (Err(e.into()), true),
        }
    }
    (Ok(()), false)
}

impl Drop for Client {
    fn drop(&mut self) {
        let (mu, cv) = &*self.keepalive_stop;
        mu.lock().stopped = true;
        cv.notify_all();
        // On a normal disconnect of a live connection, let already accepted writes drain to the
        // socket before closing it (bounded by `DROP_FLUSH_TIMEOUT` so a stalled peer cannot hang
        // teardown). Forced or already-dead connections shut down immediately.
        if !self.forced_close.load(Ordering::Acquire) && self.alive.load(Ordering::Relaxed) {
            let (done_tx, done_rx) = bounded(1);
            let sent = {
                let mut ob = self.outbox.mu.lock();
                if ob.closed {
                    false
                } else {
                    ob.closed = true;
                    let seq = ob.next_seq.saturating_sub(1);
                    ob.flushes.push_back(FlushBarrier {
                        seq,
                        shutdown: true,
                        done: done_tx,
                    });
                    self.outbox.cv.notify_all();
                    true
                }
            };
            if sent {
                let _ = done_rx.recv_timeout(DROP_FLUSH_TIMEOUT);
            }
        } else {
            self.outbox.signal_shutdown(true);
        }
        let _ = self.closer.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn protocol_from_refused_hello() {
        assert_eq!(
            mismatched_protocol("protocol mismatch: daemon 12, client 13"),
            Some(12)
        );
        assert_eq!(mismatched_protocol("no such pane: 3"), None);
    }

    /// A daemon of this protocol from before `active-size`: refused with a message that says
    /// so, and still upgradable in place (`probe_daemon` reads its version, without a build).
    #[test]
    fn older_build_of_this_protocol_is_refused_and_upgradable() {
        let dir = std::env::temp_dir().join(format!("thurm-client-old-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut s = stream.unwrap();
                let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s) else {
                    continue;
                };
                codec::write_message(
                    &mut s,
                    &ServerMessage::Response {
                        id: env.id,
                        result: Ok(Response::Hello {
                            version: PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: "older".into(),
                            capabilities: vec!["hello-capabilities".into()],
                        }),
                    },
                )
                .unwrap();
            }
        });
        let opts = || ConnectOptions {
            socket: sock.clone(),
            spawn_daemon: None,
            client_name: "test",
            ui: false,
        };
        let Err(ClientError::Daemon(e)) = Client::connect(opts(), |_| {}, || {}) else {
            panic!("an older build was accepted")
        };
        assert!(e.contains("older build"), "{e}");
        assert_eq!(mismatched_protocol(&e), Some(PROTOCOL_VERSION));
        assert_eq!(probe_daemon(&sock).unwrap(), (PROTOCOL_VERSION, None));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn path_search_requires_peer_support_and_keeps_old_connections_usable() {
        for supported in [false, true] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let server = std::thread::spawn(move || {
                let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
                let mut capabilities = vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()];
                if supported {
                    capabilities.push(thurm_proto::CAP_PATH_SEARCH.to_owned());
                }
                codec::write_message(
                    &mut peer,
                    &ServerMessage::Response {
                        id: hello.id,
                        result: Ok(Response::Hello {
                            version: PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: "fixture".into(),
                            capabilities,
                        }),
                    },
                )
                .unwrap();
                if supported {
                    let env: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
                    assert!(matches!(env.request, Request::SearchPaths { pane: 2, .. }));
                    codec::write_message(
                        &mut peer,
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(Response::PathMatches(thurm_proto::PathMatches {
                                cwd: "/remote".into(),
                                ..Default::default()
                            })),
                        },
                    )
                    .unwrap();
                }
                // A peer without support must receive Complete next, never SearchPaths.
                let frame = codec::read_frame(&mut peer).unwrap().unwrap();
                let (id, tag, pane): (u64, u32, u64) = codec::decode(&frame).unwrap();
                assert_eq!((tag, pane), (35, 2));
                assert_eq!(frame, codec::encode(&(id, tag, pane)).unwrap()[4..]);
                codec::write_message(
                    &mut peer,
                    &(0u32, id, Ok::<_, String>((11u32, "", Vec::<u8>::new()))),
                )
                .unwrap();
            });
            let client = Client::from_stream(stream, "test", false, &[], |_| {}, || {}).unwrap();
            let result = client.request_timeout(
                Request::SearchPaths {
                    pane: 2,
                    query: "".into(),
                },
                Some(Duration::from_secs(2)),
            );
            if supported {
                assert!(
                    matches!(result, Ok(Response::PathMatches(paths)) if paths.cwd == "/remote")
                );
            } else {
                assert!(
                    matches!(result, Err(ClientError::Daemon(e)) if e.contains("Update Thurm"))
                );
                assert!(
                    client
                        .send(Request::SearchPaths {
                            pane: 2,
                            query: "".into()
                        })
                        .is_err()
                );
            }
            assert!(matches!(
                client.request(Request::Complete { pane: 2 }),
                Ok(Response::Completions(_))
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn connect_with_says_the_extra_capabilities() {
        let dir = std::env::temp_dir().join(format!("thurm-client-caps-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut s = stream.unwrap();
                let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s) else {
                    continue;
                };
                let Request::Hello { capabilities, .. } = env.request else {
                    continue;
                };
                seen_tx.send(capabilities).unwrap();
                codec::write_message(
                    &mut s,
                    &ServerMessage::Response {
                        id: env.id,
                        result: Ok(Response::Hello {
                            version: PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: "test".into(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|c| (*c).to_owned())
                                .collect(),
                        }),
                    },
                )
                .unwrap();
            }
        });
        let opts = || ConnectOptions {
            socket: sock.clone(),
            spawn_daemon: None,
            client_name: "test",
            ui: false,
        };
        let _plain = Client::connect(opts(), |_| {}, || {}).unwrap();
        let plain = seen_rx.recv().unwrap();
        assert!(!plain.iter().any(|c| c == thurm_proto::CAP_DEFLATE));
        let _deflate =
            Client::connect_with(opts(), &[thurm_proto::CAP_DEFLATE], |_| {}, || {}).unwrap();
        let asked = seen_rx.recv().unwrap();
        assert!(asked.iter().any(|c| c == thurm_proto::CAP_DEFLATE));
        assert!(
            thurm_proto::CAPABILITIES
                .iter()
                .all(|c| asked.iter().any(|a| a == c))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A daemon that answers Hello, never answers ListPanes, and hangs up on Capture.
    #[test]
    fn timeouts_and_hangups_end_waiting_requests() {
        let dir = std::env::temp_dir().join(format!("thurm-client-to-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                match env.request {
                    Request::Hello { .. } => codec::write_message(
                        &mut w,
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(Response::Hello {
                                version: PROTOCOL_VERSION,
                                daemon_pid: 1,
                                restored: false,
                                build: String::new(),
                                capabilities: thurm_proto::CAPABILITIES
                                    .iter()
                                    .map(|c| (*c).to_owned())
                                    .collect(),
                            }),
                        },
                    )
                    .unwrap(),
                    Request::Capture { .. } => return,
                    _ => {}
                }
            }
        });
        let client = Client::connect(
            ConnectOptions {
                socket: sock,
                spawn_daemon: None,
                client_name: "test",
                ui: false,
            },
            |_| {},
            || {},
        )
        .unwrap();
        let r = client.request_timeout(Request::ListPanes, Some(Duration::from_millis(100)));
        assert!(matches!(r, Err(ClientError::Timeout)), "{r:?}");
        // The timed-out request is not kept around.
        assert!(client.pending.lock().is_empty());
        // A request waiting without a limit ends when the daemon goes away.
        let waiting = {
            let client = client.clone();
            std::thread::spawn(move || client.request(Request::ListPanes))
        };
        std::thread::sleep(Duration::from_millis(50));
        let _ = client.send(Request::Capture {
            pane: 1,
            opts: thurm_proto::CaptureOpts::default(),
        });
        let r = waiting.join().unwrap();
        assert!(matches!(r, Err(ClientError::Disconnected)), "{r:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A daemon that answers Hello and then stops reading: a request that can't even be
    /// written still ends at its deadline, and the connection is closed.
    #[test]
    fn timeouts_cover_writing() {
        let dir = std::env::temp_dir().join(format!("thurm-client-wr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let (stop_tx, stop_rx) = crossbeam_channel::bounded::<()>(1);
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            if let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                codec::write_message(
                    &mut w,
                    &ServerMessage::Response {
                        id: env.id,
                        result: Ok(Response::Hello {
                            version: PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: String::new(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|c| (*c).to_owned())
                                .collect(),
                        }),
                    },
                )
                .unwrap();
            }
            // Never read again (but keep the socket open).
            let _ = stop_rx.recv();
        });
        let client = Client::connect(
            ConnectOptions {
                socket: sock,
                spawn_daemon: None,
                client_name: "test",
                ui: false,
            },
            |_| {},
            || {},
        )
        .unwrap();
        let started = Instant::now();
        let r = client.request_timeout(
            Request::Input {
                pane: 1,
                // Far more than the socket holds, small enough to encode well within the
                // deadline (in debug builds too): the write starts, then stalls.
                data: vec![b'x'; 4 * 1024 * 1024],
            },
            Some(Duration::from_millis(500)),
        );
        assert!(matches!(r, Err(ClientError::Timeout)), "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!client.is_alive());
        let _ = stop_tx.send(());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Minimal fake daemon: answers Hello and echoes ListPanes, pushes one event.
    #[test]
    fn request_response_and_events() {
        let dir = std::env::temp_dir().join(format!("thurm-client-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                let resp = match env.request {
                    Request::Hello { .. } => Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    },
                    Request::ListPanes => {
                        codec::write_message(
                            &mut w,
                            &ServerMessage::Event(Event::Bell { pane: 9 }),
                        )
                        .unwrap();
                        Response::Panes(vec![])
                    }
                    _ => Response::Ok,
                };
                if env.id != 0 {
                    codec::write_message(
                        &mut w,
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(resp),
                        },
                    )
                    .unwrap();
                }
            }
        });
        let (etx, erx) = crossbeam_channel::unbounded();
        let client = Client::connect(
            ConnectOptions {
                socket: sock,
                spawn_daemon: None,
                client_name: "test",
                ui: false,
            },
            move |ev| {
                let _ = etx.send(ev);
            },
            || {},
        )
        .unwrap();
        assert!(
            matches!(client.request(Request::ListPanes).unwrap(), Response::Panes(v) if v.is_empty())
        );
        assert!(matches!(
            erx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Event::Bell { pane: 9 }
        ));
        client
            .send(Request::Focus {
                pane: 1,
                focused: true,
            })
            .unwrap();
        // A deadline that passed before anything was written fails only that request.
        for _ in 0..100 {
            let r = client.request_timeout(Request::ListPanes, Some(Duration::ZERO));
            assert!(matches!(r, Err(ClientError::Timeout) | Ok(_)), "{r:?}");
        }
        assert!(client.is_alive());
        assert!(matches!(
            client.request(Request::ListPanes).unwrap(),
            Response::Panes(_)
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn find_daemon_in_bundled_and_flat_layouts() {
        let dir = std::env::temp_dir().join(format!("thurm-find-daemon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(find_daemon_in(&dir), None);

        let flat = dir.join("thurmd");
        std::fs::write(&flat, b"").unwrap();
        assert_eq!(find_daemon_in(&dir), Some(flat));

        let bundled = dir.join(BUNDLED_DAEMON);
        std::fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        std::fs::write(&bundled, b"").unwrap();
        assert_eq!(find_daemon_in(&dir), Some(bundled));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ps_parser_handles_spaced_helper_bundle_path() {
        let sock = "/tmp/thurm-501/thurmd.sock";
        assert_eq!(
            parse_ps_daemon_pid(
                "42 501 thurmd           /Applications/Thurm.app/Contents/Helpers/Thurm Daemon.app/Contents/MacOS/thurmd --foreground --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            Some(42)
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "42 501 thurmd           /Applications/Thurm - Beta.app/Contents/Helpers/Thurm Daemon.app/Contents/MacOS/thurmd --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            Some(42)
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "42 501 thurmd           /Applications/Thurm -Beta.app/Contents/Helpers/Thurm Daemon.app/Contents/MacOS/thurmd --daemonize --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            Some(42)
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "42 501 thurmd           /Applications/Thurm --beta 2.app/Contents/Helpers/Thurm Daemon.app/Contents/MacOS/thurmd --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            Some(42)
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "42 501 thurmd           /Applications/Thurm -d 2.app/Contents/Helpers/Thurm Daemon.app/Contents/MacOS/thurmd --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            Some(42)
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "42 501 thurmd           /Users/me/thurmd - test/Thurm Daemon.app/Contents/MacOS/thurmd --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            Some(42)
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "43 501 thurmd           /usr/local/bin/thurmd --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            Some(43)
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "43 501 thurmd           thurmd --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            Some(43)
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "43 501 thurmd           /Applications/Thurm - Beta.app/Contents/Helpers/Thurm Daemon.app/Contents/MacOS/thurmd --socket /tmp/my dir/thurmd.sock --foreground",
                501,
                "/tmp/my dir/thurmd.sock",
                99
            ),
            Some(43)
        );
        // Non-daemon wrappers and helpers must be rejected.
        assert_eq!(
            parse_ps_daemon_pid(
                "44 501 sh               /bin/sh -c /x/thurmd --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            None
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "44 501 sh               /bin/sh -c x/thurmd --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            None
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "45 501 thurm-tailnet    /Applications/Thurm.app/Contents/Helpers/thurm-tailnet --control-fd 3 --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            None
        );
        // A spaced ucomm whose first word is `thurmd` must not pass the cmdline check.
        assert_eq!(
            parse_ps_daemon_pid(
                "46 501 thurmd helper    /Applications/thurmd helper --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            None
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "47 501 thurmd           /usr/local/bin/thurmd --socket /tmp/thurm-501/thurmd.sock.other",
                501,
                sock,
                99
            ),
            None
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "42 502 thurmd           /usr/local/bin/thurmd --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            None
        );
        assert_eq!(
            parse_ps_daemon_pid(
                "99 501 thurmd           /usr/local/bin/thurmd --socket /tmp/thurm-501/thurmd.sock",
                501,
                sock,
                99
            ),
            None
        );
        // Cmdline check also rejects shell/wrapper invocations on its own.
        assert!(!daemon_cmdline_has_socket(
            "/bin/sh -c /x/thurmd --socket /tmp/thurm-501/thurmd.sock",
            sock
        ));
        assert!(!daemon_cmdline_has_socket(
            "/bin/sh -c ./thurmd --socket /tmp/thurm-501/thurmd.sock",
            sock
        ));
        assert!(!daemon_cmdline_has_socket(
            "sudo /usr/local/bin/thurmd --socket /tmp/thurm-501/thurmd.sock",
            sock
        ));
    }

    #[test]
    fn send_and_request_preserve_fifo_order() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (seen_tx, seen_rx) = crossbeam_channel::unbounded();
        let server = std::thread::spawn(move || {
            let mut r = BufReader::new(peer.try_clone().unwrap());
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                match env.request {
                    Request::Hello { .. } => {
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Hello {
                                    version: PROTOCOL_VERSION,
                                    daemon_pid: 1,
                                    restored: false,
                                    build: "test".into(),
                                    capabilities: thurm_proto::CAPABILITIES
                                        .iter()
                                        .map(|c| (*c).to_owned())
                                        .collect(),
                                }),
                            },
                        )
                        .unwrap();
                    }
                    Request::Focus { pane, focused } => {
                        seen_tx.send((0u8, pane, focused)).unwrap();
                    }
                    Request::ListPanes => {
                        seen_tx.send((1u8, env.id, false)).unwrap();
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Panes(vec![])),
                            },
                        )
                        .unwrap();
                    }
                    _ => {}
                }
            }
        });
        let client = Client::from_stream(stream, "test", false, &[], |_| {}, || {}).unwrap();
        let mut expected = Vec::new();
        for i in 1..=20u64 {
            let focused = i % 2 == 0;
            client.send(Request::Focus { pane: i, focused }).unwrap();
            expected.push((0u8, i, focused));
            if i % 4 == 0 {
                let resp = client.request(Request::ListPanes).unwrap();
                assert!(matches!(resp, Response::Panes(_)));
                expected.push((1u8, 0, false));
            }
        }
        // Final request synchronizes all preceding fire-and-forget sends.
        assert!(matches!(
            client.request(Request::ListPanes).unwrap(),
            Response::Panes(_)
        ));
        expected.push((1u8, 0, false));
        drop(client);
        server.join().unwrap();

        let got: Vec<(u8, u64, bool)> = seen_rx
            .try_iter()
            .map(|(kind, v, f)| {
                if kind == 1 {
                    (1, 0, false)
                } else {
                    (kind, v, f)
                }
            })
            .collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn send_does_not_block_when_socket_stalls() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (stop_tx, stop_rx) = crossbeam_channel::bounded::<()>(1);
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            // Stop reading so kernel socket buffers fill completely.
            let _ = stop_rx.recv();
        });
        let client = Client::from_stream(stream, "test", false, &[], |_| {}, || {}).unwrap();

        // Enqueue multiple multi-megabyte frames (far larger than the Unix socket buffer)
        // plus follow-up hot-path sends: none may block the calling thread.
        let started = Instant::now();
        for _ in 0..4 {
            client
                .send(Request::Input {
                    pane: 1,
                    data: vec![b'a'; 2 * 1024 * 1024],
                })
                .unwrap();
        }
        for i in 1..=20 {
            client
                .send(Request::Focus {
                    pane: i,
                    focused: true,
                })
                .unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "send() stalled on a full socket: {:?}",
            started.elapsed()
        );

        // A timed request queued behind the stalled send still returns Timeout on schedule.
        let req_started = Instant::now();
        let res = client.request_timeout(Request::ListPanes, Some(Duration::from_millis(150)));
        assert!(matches!(res, Err(ClientError::Timeout)), "{res:?}");
        assert!(
            req_started.elapsed() < Duration::from_secs(2),
            "request_timeout hung behind stalled send: {:?}",
            req_started.elapsed()
        );

        // Dropping the client shuts down the socket without blocking on the stalled writer.
        let drop_started = Instant::now();
        drop(client);
        assert!(
            drop_started.elapsed() < Duration::from_secs(1),
            "Drop blocked on stalled writer: {:?}",
            drop_started.elapsed()
        );
        let _ = stop_tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn send_followed_by_immediate_drop_delivers_frames() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (rx_tx, rx_rx) = crossbeam_channel::unbounded();
        let server = std::thread::spawn(move || {
            let mut r = BufReader::new(peer.try_clone().unwrap());
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                match env.request {
                    Request::Hello { .. } => {
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Hello {
                                    version: PROTOCOL_VERSION,
                                    daemon_pid: 1,
                                    restored: false,
                                    build: "test".into(),
                                    capabilities: thurm_proto::CAPABILITIES
                                        .iter()
                                        .map(|c| (*c).to_owned())
                                        .collect(),
                                }),
                            },
                        )
                        .unwrap();
                    }
                    Request::Input { pane, data } => {
                        rx_tx.send((pane, data)).unwrap();
                    }
                    _ => {}
                }
            }
        });

        let client = Client::from_stream(stream, "test", false, &[], |_| {}, || {}).unwrap();
        for i in 1..=8u64 {
            client
                .send(Request::Input {
                    pane: i,
                    data: format!("payload-{i}").into_bytes(),
                })
                .unwrap();
        }
        // Immediately drop the last Client handle without waiting on a request/response:
        // graceful Drop drains all accepted frames before shutting down the socket.
        drop(client);
        server.join().unwrap();

        let received: Vec<(u64, Vec<u8>)> = rx_rx.try_iter().collect();
        let expected: Vec<(u64, Vec<u8>)> = (1..=8u64)
            .map(|i| (i, format!("payload-{i}").into_bytes()))
            .collect();
        assert_eq!(received, expected);
    }

    #[test]
    fn send_enforces_outgoing_byte_budget_on_stalled_peer() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (resume_tx, resume_rx) = crossbeam_channel::bounded::<()>(1);
        let (count_tx, count_rx) = crossbeam_channel::bounded::<usize>(1);
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            // Stall reading until the client hits its outgoing byte budget.
            let _ = resume_rx.recv();
            let mut r = BufReader::new(peer);
            let mut received = 0usize;
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                if matches!(env.request, Request::Input { .. }) {
                    received += 1;
                }
            }
            let _ = count_tx.send(received);
        });

        let client = Client::from_stream(stream, "test", false, &[], |_| {}, || {}).unwrap();
        let cap = 2 * 1024 * 1024;
        client.set_max_queued_bytes(cap);

        // First frame (2 MiB) fills the Unix socket buffer and blocks the writer thread while
        // saturating the 2 MiB queue budget; subsequent sends must immediately fail with QueueFull
        // without blocking or growing queued memory past the budget.
        let started = Instant::now();
        client
            .send(Request::Input {
                pane: 1,
                data: vec![b'x'; cap - 1024],
            })
            .unwrap();
        let mut accepted = 1usize;
        let mut rejected = 0usize;
        let chunk = vec![b'y'; 256 * 1024];
        for _ in 0..8 {
            match client.send(Request::Input {
                pane: 1,
                data: chunk.clone(),
            }) {
                Ok(()) => accepted += 1,
                Err(ClientError::QueueFull) => rejected += 1,
                Err(other) => panic!("unexpected error while queue full: {other:?}"),
            }
            assert!(
                client.queued_write_bytes() <= cap,
                "queued bytes {} exceeded cap {}",
                client.queued_write_bytes(),
                cap
            );
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "bounded send() blocked: {:?}",
            started.elapsed()
        );
        assert!(
            rejected >= 1,
            "excess frames past byte budget must be rejected with QueueFull"
        );

        // Once the peer resumes reading, the queued frames drain, freeing the budget.
        let _ = resume_tx.send(());
        client.flush(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(client.queued_write_bytes(), 0);
        client
            .send(Request::Input {
                pane: 1,
                data: b"after-drain".to_vec(),
            })
            .unwrap();
        accepted += 1;
        drop(client);
        server.join().unwrap();
        assert_eq!(count_rx.recv().unwrap(), accepted);
    }

    #[test]
    fn force_close_unblocks_stalled_writer_immediately() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (stop_tx, stop_rx) = crossbeam_channel::bounded::<()>(1);
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = stop_rx.recv();
        });

        let client = Client::from_stream(stream, "test", false, &[], |_| {}, || {}).unwrap();
        for _ in 0..4 {
            let _ = client.send(Request::Input {
                pane: 1,
                data: vec![b'z'; 2 * 1024 * 1024],
            });
        }
        let started = Instant::now();
        client.force_close();
        drop(client);
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "force_close() + drop waited unexpectedly: {:?}",
            started.elapsed()
        );
        let _ = stop_tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn valid_pid_rejects_invalid_and_self_pids() {
        assert_eq!(valid_pid(0), None);
        assert_eq!(valid_pid(u32::MAX), None);
        assert_eq!(valid_pid(i32::MAX as u32 + 1), None);
        assert_eq!(valid_pid(std::process::id()), None);
        assert_eq!(valid_pid(1), Some(1));
        assert_eq!(valid_pid(i32::MAX as u32), Some(i32::MAX));
    }

    #[test]
    fn is_thurmd_pid_rejects_invalid_self_and_non_thurmd_child() {
        assert!(!is_thurmd_pid(0));
        assert!(!is_thurmd_pid(u32::MAX));
        assert!(!is_thurmd_pid(std::process::id()));

        let mut child = std::process::Command::new("/bin/sh")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn /bin/sh");
        let child_pid = child.id();
        assert!(!is_thurmd_pid(child_pid));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn unlinked_thurmd_name_matching_is_exact() {
        let mut comm = [0 as libc::c_char; 16];
        for (dst, &b) in comm.iter_mut().zip(b"thurmd") {
            *dst = b as libc::c_char;
        }
        assert_eq!(bsd_cstr(&comm), b"thurmd");

        assert!(is_unlinked_thurmd_names(b"thurmd", b"thurmd"));
        assert!(is_unlinked_thurmd_names(b"thurmd", b""));
        assert!(!is_unlinked_thurmd_names(b"thurmd", b"thurmd-helper"));
        assert!(!is_unlinked_thurmd_names(b"thurmd-helper", b"thurmd-helper"));
        assert!(!is_unlinked_thurmd_names(b"sleep", b"sleep"));
        assert!(!is_unlinked_thurmd_names(b"", b"thurmd"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn is_thurmd_pid_handles_unlinked_executable_and_rejects_spoofing() {
        use std::os::unix::process::CommandExt;

        let dir = std::env::temp_dir().join(format!("thurm-unlinked-pid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let copy_and_sign = |name: &str| {
            let path = dir.join(name);
            std::fs::copy("/bin/sleep", &path).expect("copy /bin/sleep");
            let status = std::process::Command::new("/usr/bin/codesign")
                .args(["--force", "-s", "-"])
                .arg(&path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("codesign");
            assert!(status.success(), "ad-hoc codesign failed for {name}");
            path
        };

        // 1. A running `thurmd` whose binary is unlinked (e.g. replaced bundle deleted
        //    before `thurm daemon upgrade`) is still recognized.
        let thurmd_bin = copy_and_sign("thurmd");
        let mut thurmd_child = std::process::Command::new(&thurmd_bin)
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn copied thurmd");
        let thurmd_pid = thurmd_child.id();
        assert!(
            is_thurmd_pid(thurmd_pid),
            "should recognize thurmd before unlink"
        );
        std::fs::remove_file(&thurmd_bin).expect("unlink thurmd");
        assert!(
            is_thurmd_pid(thurmd_pid),
            "should still recognize thurmd after its executable is unlinked"
        );
        let _ = thurmd_child.kill();
        let _ = thurmd_child.wait();
        assert!(!is_thurmd_pid(thurmd_pid), "dead pid must be rejected");

        // 2. An unlinked non-`thurmd` executable (even sharing a prefix) is rejected.
        let other_bin = copy_and_sign("thurmd-other");
        let mut other_child = std::process::Command::new(&other_bin)
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn copied thurmd-other");
        let other_pid = other_child.id();
        assert!(!is_thurmd_pid(other_pid));
        std::fs::remove_file(&other_bin).expect("unlink thurmd-other");
        assert!(!is_thurmd_pid(other_pid));
        let _ = other_child.kill();
        let _ = other_child.wait();

        // 3. Spoofing argv[0] = "thurmd" on another executable is rejected.
        let mut spoofed = std::process::Command::new("/bin/sleep");
        spoofed
            .arg0("thurmd")
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut spoofed_child = spoofed.spawn().expect("spawn spoofed sleep");
        assert!(!is_thurmd_pid(spoofed_child.id()));
        let _ = spoofed_child.kill();
        let _ = spoofed_child.wait();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_daemon_pid_rejects_invalid_or_non_thurmd_pid_files() {
        let dir = std::env::temp_dir().join(format!("thurm-pid-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("thurmd.sock");
        let mut pid_file = sock.as_os_str().to_owned();
        pid_file.push(".pid");
        let pid_path = PathBuf::from(pid_file);

        let mut child = std::process::Command::new("/bin/sh")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn /bin/sh");
        let live_other = child.id();

        for bad in [
            "0\n".to_owned(),
            format!("{}\n", u32::MAX),
            "-1\n".to_owned(),
            format!("{}\n", i32::MAX as u32 + 1),
            format!("{}\n", std::process::id()),
            format!("{live_other}\n"),
        ] {
            std::fs::write(&pid_path, bad).unwrap();
            assert_eq!(find_daemon_pid(&sock), None);
        }

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_snapshot_from_builds_cstrings_and_skips_nuls() {
        use std::ffi::{OsStr, OsString};
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let vars: Vec<(OsString, OsString)> = vec![
            ("PLAIN".into(), "value".into()),
            ("BAD\0KEY".into(), "value".into()),
            ("BAD_VAL".into(), "val\0ue".into()),
            (
                OsString::from_vec(b"BIN_KEY_\xff".to_vec()),
                OsString::from_vec(b"bin_\xfe_val".to_vec()),
            ),
        ];
        let snapped = env_snapshot_from(vars);
        assert_eq!(snapped.len(), 2);
        assert_eq!(snapped[0].as_bytes(), b"PLAIN=value");
        assert_eq!(snapped[1].as_bytes(), b"BIN_KEY_\xff=bin_\xfe_val");

        let mut ptrs: Vec<*mut libc::c_char> =
            snapped.iter().map(|s| s.as_ptr().cast_mut()).collect();
        ptrs.push(std::ptr::null_mut());
        assert!(ptrs.last().unwrap().is_null());
        let first = unsafe { std::ffi::CStr::from_ptr(ptrs[0]) };
        assert_eq!(OsStr::from_bytes(first.to_bytes()), "PLAIN=value");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn spawn_disclaimed_passes_env_and_closes_extra_fds() {
        use std::os::unix::ffi::OsStrExt;
        const SENTINEL: &str = "THURM_SPAWN_DISCLAIMED_TEST";
        if std::env::var_os(SENTINEL).is_none() {
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::spawn_disclaimed_passes_env_and_closes_extra_fds",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = std::process::Command::new(exe)
                .args(["--exact", &test_name, "--nocapture"])
                .env(SENTINEL, "expected_env_value")
                .output()
                .expect("run subprocess test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "subprocess test failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            return;
        }

        let dir = std::env::temp_dir().join(format!("thurm-spawn-disclaim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out_file = dir.join("result.txt");

        let mut pipe_fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        let fd_str = pipe_fds[1].to_string();
        let script = concat!(
            "if (exec 9>&\"$2\") 2>/dev/null; then state=open; else state=closed; fi; ",
            "printf '%s|%s\\n' \"${THURM_SPAWN_DISCLAIMED_TEST-}\" \"$state\" > \"$1\""
        );
        let pid = spawn_disclaimed(
            Path::new("/bin/sh"),
            &[
                b"-c",
                script.as_bytes(),
                b"sh",
                out_file.as_os_str().as_bytes(),
                fd_str.as_bytes(),
            ],
        )
        .expect("spawn_disclaimed");
        let mut status = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);

        unsafe {
            libc::close(pipe_fds[0]);
            libc::close(pipe_fds[1]);
        }
        let body = std::fs::read_to_string(&out_file).unwrap();
        assert_eq!(body, "expected_env_value|closed\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_fast_path_send_and_write_by_preserve_framing_under_small_sndbuf() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let sndbuf: libc::c_int = 4096;
        unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&sndbuf as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        let (rx_tx, rx_rx) = crossbeam_channel::unbounded();
        let server = std::thread::spawn(move || {
            let mut r = BufReader::new(peer.try_clone().unwrap());
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                match env.request {
                    Request::Hello { .. } => {
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Hello {
                                    version: PROTOCOL_VERSION,
                                    daemon_pid: 1,
                                    restored: false,
                                    build: "test".into(),
                                    capabilities: thurm_proto::CAPABILITIES
                                        .iter()
                                        .map(|c| (*c).to_owned())
                                        .collect(),
                                }),
                            },
                        )
                        .unwrap();
                    }
                    Request::Input { pane, data } => {
                        rx_tx.send((pane, data)).unwrap();
                    }
                    Request::ListPanes => {
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Panes(vec![])),
                            },
                        )
                        .unwrap();
                    }
                    _ => {}
                }
            }
        });

        let client = Client::from_stream(stream, "test", false, &[], |_| {}, || {}).unwrap();
        let mut handles = Vec::new();
        for tid in 0..4u64 {
            let c = client.clone();
            handles.push(std::thread::spawn(move || {
                for seq in 0..25usize {
                    let payload = vec![b'a' + (tid as u8); 2048 + seq * 137];
                    c.send(Request::Input {
                        pane: tid * 100 + seq as u64,
                        data: payload,
                    })
                    .unwrap();
                    if seq % 5 == 0 {
                        assert!(matches!(
                            c.request_timeout(Request::ListPanes, Some(Duration::from_secs(2)))
                                .unwrap(),
                            Response::Panes(_)
                        ));
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        client.flush(Some(Duration::from_secs(5))).unwrap();
        drop(client);
        server.join().unwrap();

        let received: Vec<(u64, Vec<u8>)> = rx_rx.try_iter().collect();
        assert_eq!(received.len(), 100);
        let mut per_thread: HashMap<u64, Vec<usize>> = HashMap::new();
        for (pane, data) in received {
            let tid = pane / 100;
            let seq = (pane % 100) as usize;
            let expected_byte = b'a' + (tid as u8);
            assert_eq!(data.len(), 2048 + seq * 137);
            assert!(data.iter().all(|&b| b == expected_byte));
            per_thread.entry(tid).or_default().push(seq);
        }
        for tid in 0..4u64 {
            let seqs = per_thread.get(&tid).unwrap();
            assert_eq!(seqs, &(0..25).collect::<Vec<_>>());
        }
    }

    #[test]
    fn writer_error_closes_outbox_and_unblocks_on_event_and_drop() {
        use std::sync::OnceLock;

        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (send_ev_tx, send_ev_rx) = crossbeam_channel::bounded::<()>(1);
        let (drop_peer_tx, drop_peer_rx) = crossbeam_channel::bounded::<()>(1);
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();

            // Wait until the client's writer thread is stalled in `write_frame` with `writer_busy`.
            let _ = send_ev_rx.recv();
            // Send an event while keeping `peer` open so `thurm-client-reader` enters `on_event`
            // and blocks there (meaning `Finish::drop` cannot run until `on_event` returns).
            codec::write_message(&mut peer, &ServerMessage::Event(Event::Bell { pane: 7 }))
                .unwrap();

            let _ = drop_peer_rx.recv();
            // Closing `peer` causes `run_writer`'s stalled `POLLOUT`/`write` to fail with EPIPE /
            // ECONNRESET while `thurm-client-reader` is still blocked inside `on_event`.
            drop(peer);
        });

        let client_ref: Arc<OnceLock<Arc<Client>>> = Arc::new(OnceLock::new());
        let client_in_ev = client_ref.clone();
        let (in_ev_tx, in_ev_rx) = crossbeam_channel::bounded::<()>(1);
        let (ev_res_tx, ev_res_rx) = crossbeam_channel::bounded::<(
            Result<(), ClientError>,
            Result<Response, ClientError>,
            Result<(), ClientError>,
        )>(1);

        let client = Client::from_stream(
            stream,
            "test",
            false,
            &[],
            move |_ev| {
                let c = client_in_ev.get().expect("client initialized").clone();
                let _ = in_ev_tx.send(());
                // Blocks on `done_rx.recv()` behind the active writer job; must wake up with an
                // error as soon as `run_writer` hits EPIPE and exits (even though `on_event` is
                // still running on `thurm-client-reader`).
                let queued_flush = c.flush(None);
                // Subsequent calls after `run_writer` exited must fail immediately without
                // deadlocking on `writer_busy == true`.
                let post_req = c.request(Request::ListPanes);
                let post_flush = c.flush(None);
                let _ = ev_res_tx.send((queued_flush, post_req, post_flush));
            },
            || {},
        )
        .unwrap();
        let _ = client_ref.set(client.clone());

        // Fill the socket send buffer so `submit_write` hands off to `run_writer` (`writer_busy = true`).
        client
            .send(Request::Input {
                pane: 1,
                data: vec![b'w'; 4 * 1024 * 1024],
            })
            .unwrap();
        let wait_busy = Instant::now();
        while !client.outbox.mu.lock().writer_busy {
            assert!(
                wait_busy.elapsed() < Duration::from_secs(2),
                "run_writer did not become busy in time"
            );
            std::thread::yield_now();
        }

        // Also queue a `request()` on another thread behind the stalled write.
        let req_client = client.clone();
        let req_thread = std::thread::spawn(move || req_client.request(Request::ListPanes));

        // Trigger `on_event` and wait until `on_event` AND `req_thread` have queued onto `ob.queue`.
        let _ = send_ev_tx.send(());
        in_ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let wait_queued = Instant::now();
        while client.outbox.mu.lock().total_queued_cmds() < 2 {
            assert!(
                wait_queued.elapsed() < Duration::from_secs(2),
                "expected flush + request queued behind stalled writer"
            );
            std::thread::yield_now();
        }

        // Drop `peer` -> `run_writer` hits EPIPE / ECONNRESET and returns while `on_event` is
        // still blocked inside `c.flush(None)` on `thurm-client-reader`.
        let _ = drop_peer_tx.send(());

        let (queued_flush, post_req, post_flush) =
            ev_res_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            matches!(queued_flush, Err(ClientError::Disconnected)),
            "queued flush inside on_event should fail on writer error: {queued_flush:?}"
        );
        assert!(
            matches!(post_req, Err(ClientError::Disconnected)),
            "post-error request inside on_event should fail immediately: {post_req:?}"
        );
        assert!(
            matches!(post_flush, Err(ClientError::Disconnected)),
            "post-error flush inside on_event should fail immediately: {post_flush:?}"
        );

        let bg_req = req_thread.join().unwrap();
        assert!(
            matches!(bg_req, Err(ClientError::Disconnected | ClientError::Io(_))),
            "queued background request should fail immediately: {bg_req:?}"
        );

        {
            let ob = client.outbox.mu.lock();
            assert!(ob.closed);
            assert!(!ob.writer_busy);
            assert!(ob.is_completely_empty());
        }
        assert!(!client.is_alive());

        // `Client::drop()` must complete immediately without waiting `DROP_FLUSH_TIMEOUT` (250 ms).
        let drop_started = Instant::now();
        drop(client);
        assert!(
            drop_started.elapsed() < Duration::from_millis(100),
            "Client::drop stalled after writer error: {:?}",
            drop_started.elapsed()
        );

        server.join().unwrap();
    }

    #[test]
    fn writer_error_with_live_reader_closes_outbox_and_avoids_drop_timeout() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (stop_tx, stop_rx) = crossbeam_channel::bounded::<()>(1);
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            // Keep `peer` alive and open so `thurm-client-reader` never receives EOF before
            // `Client::drop()` runs.
            let _ = stop_rx.recv();
        });

        let client = Client::from_stream(stream, "test", false, &[], |_| {}, || {}).unwrap();

        // Stall `run_writer` in `write_frame` with `writer_busy == true`.
        client
            .send(Request::Input {
                pane: 1,
                data: vec![b'w'; 4 * 1024 * 1024],
            })
            .unwrap();
        let wait_busy = Instant::now();
        while !client.outbox.mu.lock().writer_busy {
            assert!(
                wait_busy.elapsed() < Duration::from_secs(2),
                "run_writer did not become busy in time"
            );
            std::thread::yield_now();
        }

        // Queue a `flush(None)` behind the stalled write, then break only the write half so
        // `run_writer` hits EPIPE while `thurm-client-reader` is still blocked on `read_frame`.
        let flush_client = client.clone();
        let flush_thread = std::thread::spawn(move || flush_client.flush(None));
        let wait_queued = Instant::now();
        while client.outbox.mu.lock().is_completely_empty() {
            assert!(
                wait_queued.elapsed() < Duration::from_secs(2),
                "expected flush queued behind stalled writer"
            );
            std::thread::yield_now();
        }

        client
            .closer
            .shutdown(std::net::Shutdown::Write)
            .expect("shutdown write half");

        let flush_res = flush_thread.join().unwrap();
        assert!(
            matches!(flush_res, Err(ClientError::Disconnected)),
            "queued flush should fail immediately on writer error: {flush_res:?}"
        );
        {
            let ob = client.outbox.mu.lock();
            assert!(ob.closed);
            assert!(!ob.writer_busy);
            assert!(ob.is_completely_empty());
        }
        assert!(!client.is_alive());
        assert!(matches!(
            client.request(Request::ListPanes),
            Err(ClientError::Disconnected)
        ));
        assert!(matches!(client.flush(None), Err(ClientError::Disconnected)));

        let drop_started = Instant::now();
        drop(client);
        assert!(
            drop_started.elapsed() < Duration::from_millis(100),
            "Client::drop stalled for DROP_FLUSH_TIMEOUT: {:?}",
            drop_started.elapsed()
        );

        let _ = stop_tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn keepalive_sends_ping_and_evicts_silent_server() {
        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let (ping_tx, ping_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            // Answer the first Ping, then go completely silent on subsequent Pings.
            let ping1: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            assert!(matches!(ping1.request, Request::Ping));
            let _ = ping_tx.send(());
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: ping1.id,
                    result: Ok(Response::Ok),
                },
            )
            .unwrap();
            let _ = stop_rx.recv_timeout(Duration::from_secs(5));
        });

        let client = Client::from_stream(client_stream, "ka-test", false, &[], |_| {}, || {})
            .expect("hello");
        client.enable_keepalive(Duration::from_millis(80), Duration::from_millis(240));

        // Initial Ping arrives promptly.
        ping_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("initial keepalive ping");
        assert!(client.is_alive());

        // After silent_limit (240ms) passes with no replies from peer, client force-closes.
        let deadline = Instant::now() + Duration::from_secs(3);
        while client.is_alive() {
            assert!(
                Instant::now() < deadline,
                "keepalive did not evict silent peer"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(client);
        let _ = stop_tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn drop_during_stalled_keepalive_ping_tears_down_immediately() {
        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let (ping_tx, ping_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let (disc_tx, disc_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            // Read the initial keepalive Ping and intentionally stall without replying.
            let ping: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            assert!(matches!(ping.request, Request::Ping));
            let _ = ping_tx.send(());
            let _ = stop_rx.recv_timeout(Duration::from_secs(10));
        });

        let client = Client::from_stream(
            client_stream,
            "ka-drop-test",
            false,
            &[],
            |_| {},
            move || {
                let _ = disc_tx.send(());
            },
        )
        .expect("hello");
        let stop_probe = client.keepalive_stop.clone();
        let weak = Arc::downgrade(&client);
        client.enable_keepalive(Duration::from_secs(5), Duration::from_secs(15));

        // Wait until the 5s Ping is actively in-flight on the stalled peer.
        ping_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("keepalive ping should start immediately");

        let drop_started = Instant::now();
        drop(client);
        let drop_elapsed = drop_started.elapsed();

        assert_eq!(
            weak.strong_count(),
            0,
            "keepalive thread must not hold strong Arc<Client> across Ping wait"
        );
        assert!(
            drop_elapsed < Duration::from_millis(500),
            "Client::drop stalled behind in-flight keepalive Ping: {drop_elapsed:?}"
        );
        disc_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("reader must disconnect promptly when Client drops");

        let exit_deadline = Instant::now() + Duration::from_millis(500);
        while Arc::strong_count(&stop_probe) > 1 {
            assert!(
                Instant::now() < exit_deadline,
                "keepalive/reader threads did not exit promptly after Client::drop"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let _ = stop_tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn high_priority_preempts_queued_bulk_without_starving_bulk() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (read_go_tx, read_go_rx) = crossbeam_channel::bounded::<()>(1);
        let (received_tx, received_rx) = crossbeam_channel::unbounded::<Request>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = read_go_rx.recv();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let _ = received_tx.send(env.request);
            }
        });

        let client = Client::from_stream(stream, "prio-test", false, &[], |_| {}, || {}).unwrap();
        // Hold the writer in `writer_busy` with a large `High` write or stall socket first, then
        // enqueue Bulk frames and High frames behind it.
        // First saturate the socket buffer so `writer_busy` becomes true on a Bulk write,
        // or fill `Bulk` directly while `writer_busy = true`.
        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = true;
        }
        for i in 0..4u32 {
            client
                .send(Request::WriteTempFile {
                    name: format!("bulk-{i}.bin"),
                    data: vec![b'b'; 256 * 1024],
                })
                .unwrap();
        }
        client
            .send(Request::Input {
                pane: 1,
                data: b"urgent-key".to_vec(),
            })
            .unwrap();
        client.send(Request::Ping).unwrap();
        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = false;
            client.outbox.cv.notify_one();
        }
        let _ = read_go_tx.send(());
        client.flush(Some(Duration::from_secs(5))).unwrap();
        drop(client);
        server.join().unwrap();

        let order: Vec<Request> = received_rx.try_iter().collect();
        assert_eq!(order.len(), 6);
        assert!(matches!(order[0], Request::Input { .. }), "{order:?}");
        assert!(matches!(order[1], Request::Ping), "{order:?}");
        for req in &order[2..] {
            assert!(matches!(req, Request::WriteTempFile { .. }), "{order:?}");
        }
    }

    #[test]
    fn direct_write_partial_wouldblock_stays_ahead_of_high() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (received_tx, received_rx) = crossbeam_channel::unbounded::<Request>();
        let (read_go_tx, read_go_rx) = crossbeam_channel::bounded::<()>(1);
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = read_go_rx.recv();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let _ = received_tx.send(env.request);
            }
        });

        let client =
            Client::from_stream(stream, "partial-test", false, &[], |_| {}, || {}).unwrap();
        // Send a multi-MB `Normal` frame (`Subscribe` or `OwnPanes`? Use `RunCommand` which is
        // `Normal` and can hold a huge command string to force direct-write `WouldBlock`).
        let big_cmd = "x".repeat(4 * 1024 * 1024);
        client
            .send(Request::RunCommand {
                pane: Some(9),
                name: big_cmd.clone(),
            })
            .unwrap();
        // Immediately queue a `High` frame (`Ping`) right after the partial `Normal` frame.
        client.send(Request::Ping).unwrap();

        let _ = read_go_tx.send(());
        client.flush(Some(Duration::from_secs(5))).unwrap();
        drop(client);
        server.join().unwrap();

        let order: Vec<Request> = received_rx.try_iter().collect();
        assert_eq!(order.len(), 2);
        assert!(
            matches!(&order[0], Request::RunCommand { pane: Some(9), name } if name.len() == big_cmd.len()),
            "partial Normal frame must finish before High frame: {order:?}"
        );
        assert!(matches!(order[1], Request::Ping));
    }

    #[test]
    fn flush_drains_all_three_priority_lanes() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (received_tx, received_rx) = crossbeam_channel::unbounded::<Request>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let _ = received_tx.send(env.request);
            }
        });

        let client = Client::from_stream(stream, "flush-test", false, &[], |_| {}, || {}).unwrap();
        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = true;
        }
        client
            .send(Request::WriteTempFile {
                name: "a.txt".into(),
                data: vec![1; 1024],
            })
            .unwrap();
        client.send(Request::ListPanes).unwrap();
        client.send(Request::Ping).unwrap();
        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = false;
            client.outbox.cv.notify_one();
        }
        client.flush(Some(Duration::from_secs(5))).unwrap();
        drop(client);
        server.join().unwrap();

        let order: Vec<Request> = received_rx.try_iter().collect();
        assert_eq!(order.len(), 3);
        assert!(matches!(order[0], Request::Ping));
        assert!(matches!(order[1], Request::ListPanes));
        assert!(matches!(order[2], Request::WriteTempFile { .. }));
    }

    #[test]
    fn solo_high_pops_do_not_starve_high_against_normal_when_bulk_empty() {
        let outbox = OutboxState::new();
        let counter = Arc::new(AtomicUsize::new(0));
        let make_job = |ob: &mut Outbox, priority: WritePriority| {
            let seq = ob.alloc_seq();
            WriteJob {
                seq,
                priority,
                buf: vec![1; 16],
                offset: 0,
                started: false,
                deadline: None,
                done: None,
                state: None,
                _guard: QueueGuard {
                    counter: counter.clone(),
                    bytes: 0,
                },
            }
        };

        let mut ob = outbox.mu.lock();
        // Pop 20 solo High jobs while Normal and Bulk are empty.
        for _ in 0..20 {
            let job = make_job(&mut ob, WritePriority::High);
            ob.push_job(WritePriority::High, job);
            let popped = ob.pop_next_job().unwrap();
            assert_eq!(popped.priority, WritePriority::High);
        }

        // Now queue Normal and High with Bulk empty: High must still preempt Normal.
        let n = make_job(&mut ob, WritePriority::Normal);
        ob.push_job(WritePriority::Normal, n);
        let h = make_job(&mut ob, WritePriority::High);
        ob.push_job(WritePriority::High, h);
        assert_eq!(ob.pop_next_job().unwrap().priority, WritePriority::High);
        assert_eq!(ob.pop_next_job().unwrap().priority, WritePriority::Normal);

        // Saturated High + Normal with empty Bulk must alternate 16 High : 8 Normal.
        for _ in 0..40 {
            let n = make_job(&mut ob, WritePriority::Normal);
            ob.push_job(WritePriority::Normal, n);
            let h = make_job(&mut ob, WritePriority::High);
            ob.push_job(WritePriority::High, h);
        }
        let mut drained = Vec::new();
        while let Some(job) = ob.pop_next_job() {
            drained.push(job.priority);
        }
        assert_eq!(drained.len(), 80);
        assert!(drained[0..16].iter().all(|&p| p == WritePriority::High));
        assert!(drained[16..24].iter().all(|&p| p == WritePriority::Normal));
        assert!(drained[24..40].iter().all(|&p| p == WritePriority::High));
        assert!(drained[40..48].iter().all(|&p| p == WritePriority::Normal));
        assert!(drained[48..56].iter().all(|&p| p == WritePriority::High));
        assert!(drained[56..80].iter().all(|&p| p == WritePriority::Normal));
    }

    #[test]
    fn request_ping_completes_promptly_under_bulk_flood() {
        use std::os::fd::AsRawFd;

        let (stream, mut peer) = UnixStream::pair().unwrap();
        let small: libc::c_int = 4096;
        unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const small).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            libc::setsockopt(
                peer.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const small).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }

        let (first_bulk_tx, first_bulk_rx) = crossbeam_channel::bounded::<()>(1);
        let (ping_seen_tx, ping_seen_rx) = crossbeam_channel::bounded::<usize>(1);
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();

            let mut first_bulk_tx = Some(first_bulk_tx);
            let mut bulk_seen = 0usize;
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                match env.request {
                    Request::Ping => {
                        let _ = ping_seen_tx.send(bulk_seen);
                        codec::write_message(
                            &mut peer,
                            &ServerMessage::Response {
                                id: env.id,
                                result: Ok(Response::Ok),
                            },
                        )
                        .unwrap();
                    }
                    Request::WriteTempFile { .. } => {
                        bulk_seen += 1;
                        if let Some(tx) = first_bulk_tx.take() {
                            let _ = tx.send(());
                        }
                        // Slow peer read pace so `Bulk` stays queued across multiple frames.
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => {}
                }
            }
        });

        let client =
            Client::from_stream(stream, "bulk-stall-test", false, &[], |_| {}, || {}).unwrap();

        for i in 0..32u32 {
            client
                .send(Request::WriteTempFile {
                    name: format!("flood-{i}.bin"),
                    data: vec![b'b'; 128 * 1024],
                })
                .unwrap();
        }
        first_bulk_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first bulk frame reached server");

        let req_client = client.clone();
        let (resp_tx, resp_rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let res = req_client.request(Request::Ping);
            let remaining_bulk = req_client.outbox.mu.lock().bulk.len();
            let _ = resp_tx.send((res, remaining_bulk));
        });

        let bulk_before_ping = ping_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("server must receive Ping ahead of Bulk backlog");
        assert!(
            bulk_before_ping < 20,
            "Ping was delayed behind Bulk backlog: {bulk_before_ping}"
        );
        let (ping_res, remaining_bulk) = resp_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("Client::request(Ping) stalled behind Bulk flush");
        assert!(matches!(ping_res, Ok(Response::Ok)), "{ping_res:?}");
        assert!(
            remaining_bulk > 0,
            "Client::request(Ping) must return while Bulk frames remain queued"
        );

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn pane_lifecycle_requests_are_not_overtaken_by_resize_focus_or_input() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (read_go_tx, read_go_rx) = crossbeam_channel::bounded::<()>(1);
        let (received_tx, received_rx) = crossbeam_channel::unbounded::<Request>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = read_go_rx.recv();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let _ = received_tx.send(env.request);
            }
        });

        let client =
            Client::from_stream(stream, "lane-order-test", false, &[], |_| {}, || {}).unwrap();
        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = true;
        }
        let size = thurm_proto::PaneSize {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        };
        client
            .send(Request::OwnPanes {
                panes: vec![1],
                mode: Default::default(),
            })
            .unwrap();
        client.send(Request::Resize { pane: 1, size }).unwrap();
        client.send(Request::Subscribe { pane: 1 }).unwrap();
        client
            .send(Request::Focus {
                pane: 1,
                focused: true,
            })
            .unwrap();
        client
            .send(Request::AttachTerminal { pane: 1, size })
            .unwrap();
        client
            .send(Request::Input {
                pane: 1,
                data: b"ls\n".to_vec(),
            })
            .unwrap();
        client.send(Request::DetachTerminal { pane: 1 }).unwrap();
        client
            .send(Request::Focus {
                pane: 1,
                focused: false,
            })
            .unwrap();
        client.send(Request::Unsubscribe { pane: 1 }).unwrap();
        client
            .send(Request::DisownPanes { panes: vec![1] })
            .unwrap();

        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = false;
            client.outbox.cv.notify_one();
        }
        let _ = read_go_tx.send(());
        client.flush(Some(Duration::from_secs(5))).unwrap();
        drop(client);
        server.join().unwrap();

        let order: Vec<Request> = received_rx.try_iter().collect();
        assert_eq!(order.len(), 10, "{order:?}");
        assert!(matches!(order[0], Request::OwnPanes { .. }), "{order:?}");
        assert!(
            matches!(order[1], Request::Resize { pane: 1, .. }),
            "{order:?}"
        );
        assert!(
            matches!(order[2], Request::Subscribe { pane: 1 }),
            "{order:?}"
        );
        assert!(
            matches!(
                order[3],
                Request::Focus {
                    pane: 1,
                    focused: true
                }
            ),
            "{order:?}"
        );
        assert!(
            matches!(order[4], Request::AttachTerminal { pane: 1, .. }),
            "{order:?}"
        );
        assert!(
            matches!(order[5], Request::Input { pane: 1, .. }),
            "{order:?}"
        );
        assert!(
            matches!(order[6], Request::DetachTerminal { pane: 1 }),
            "{order:?}"
        );
        assert!(
            matches!(
                order[7],
                Request::Focus {
                    pane: 1,
                    focused: false
                }
            ),
            "{order:?}"
        );
        assert!(
            matches!(order[8], Request::Unsubscribe { pane: 1 }),
            "{order:?}"
        );
        assert!(matches!(order[9], Request::DisownPanes { .. }), "{order:?}");
    }

    #[test]
    fn subscribe_agent_is_not_overtaken_by_unsubscribe_agent() {
        assert_eq!(
            request_priority(
                &Request::SubscribeAgent {
                    pane: 1,
                    limit: Some(10),
                },
                64
            ),
            WritePriority::Normal
        );
        assert_eq!(
            request_priority(&Request::UnsubscribeAgent { pane: 1 }, 64),
            WritePriority::Normal
        );

        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (read_go_tx, read_go_rx) = crossbeam_channel::bounded::<()>(1);
        let (received_tx, received_rx) = crossbeam_channel::unbounded::<Request>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = read_go_rx.recv();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let _ = received_tx.send(env.request);
            }
        });

        let client = Client::from_stream(
            stream,
            "agent-sub-lane-order-test",
            false,
            &[],
            |_| {},
            || {},
        )
        .unwrap();
        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = true;
        }
        client.send(Request::GitDiff { pane: 1 }).unwrap();
        client
            .send(Request::SubscribeAgent {
                pane: 1,
                limit: Some(25),
            })
            .unwrap();
        client.send(Request::UnsubscribeAgent { pane: 1 }).unwrap();

        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = false;
            client.outbox.cv.notify_one();
        }
        let _ = read_go_tx.send(());
        client.flush(Some(Duration::from_secs(5))).unwrap();
        drop(client);
        server.join().unwrap();

        let order: Vec<Request> = received_rx.try_iter().collect();
        assert_eq!(order.len(), 3, "{order:?}");
        assert!(
            matches!(order[0], Request::SubscribeAgent { pane: 1, .. }),
            "{order:?}"
        );
        assert!(
            matches!(order[1], Request::UnsubscribeAgent { pane: 1 }),
            "{order:?}"
        );
        assert!(
            matches!(order[2], Request::GitDiff { pane: 1 }),
            "{order:?}"
        );
    }

    #[test]
    fn interactive_terminal_commands_are_not_overtaken_by_input_wheel_or_mouse() {
        assert_eq!(
            request_priority(&Request::ClearScreen { pane: 1 }, 64),
            WritePriority::High
        );
        assert_eq!(
            request_priority(&Request::ClearScrollback { pane: 1 }, 64),
            WritePriority::High
        );
        assert_eq!(
            request_priority(&Request::Reset { pane: 1 }, 64),
            WritePriority::High
        );
        assert_eq!(
            request_priority(
                &Request::Scroll {
                    pane: 1,
                    scroll: thurm_proto::ScrollCmd::Top,
                },
                64
            ),
            WritePriority::High
        );
        assert_eq!(
            request_priority(
                &Request::Selection {
                    pane: 1,
                    op: thurm_proto::SelectionOp::SelectAll,
                },
                64
            ),
            WritePriority::High
        );

        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (read_go_tx, read_go_rx) = crossbeam_channel::bounded::<()>(1);
        let (received_tx, received_rx) = crossbeam_channel::unbounded::<Request>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = read_go_rx.recv();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let _ = received_tx.send(env.request);
            }
        });

        let client = Client::from_stream(
            stream,
            "interactive-lane-order-test",
            false,
            &[],
            |_| {},
            || {},
        )
        .unwrap();
        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = true;
        }
        client.send(Request::ListPanes).unwrap();
        client.send(Request::ClearScreen { pane: 1 }).unwrap();
        client
            .send(Request::Input {
                pane: 1,
                data: b"echo hi\n".to_vec(),
            })
            .unwrap();
        client.send(Request::ClearScrollback { pane: 1 }).unwrap();
        client
            .send(Request::Key {
                pane: 1,
                key: thurm_proto::KeyEvent {
                    key: thurm_proto::Key::Char('a'),
                    mods: 0,
                    action: thurm_proto::KeyAction::Press,
                    text: "a".into(),
                    shifted: None,
                    base_layout: None,
                },
            })
            .unwrap();
        client.send(Request::Reset { pane: 1 }).unwrap();
        client
            .send(Request::Paste {
                pane: 1,
                text: "pwd\n".into(),
            })
            .unwrap();
        client
            .send(Request::Scroll {
                pane: 1,
                scroll: thurm_proto::ScrollCmd::Top,
            })
            .unwrap();
        client
            .send(Request::Wheel {
                pane: 1,
                lines: -3,
                col: 1,
                row: 1,
                mods: 0,
            })
            .unwrap();
        client
            .send(Request::Selection {
                pane: 1,
                op: thurm_proto::SelectionOp::SelectAll,
            })
            .unwrap();
        client
            .send(Request::Mouse {
                pane: 1,
                event: thurm_proto::MouseEvent {
                    kind: thurm_proto::MouseKind::Press,
                    button: thurm_proto::MouseButton::Left,
                    col: 1,
                    row: 1,
                    right_half: false,
                    mods: 0,
                    clicks: 1,
                    x: 4,
                    y: 8,
                },
            })
            .unwrap();

        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = false;
            client.outbox.cv.notify_one();
        }
        let _ = read_go_tx.send(());
        client.flush(Some(Duration::from_secs(5))).unwrap();
        drop(client);
        server.join().unwrap();

        let order: Vec<Request> = received_rx.try_iter().collect();
        assert_eq!(order.len(), 11, "{order:?}");
        assert!(
            matches!(order[0], Request::ClearScreen { pane: 1 }),
            "{order:?}"
        );
        assert!(
            matches!(order[1], Request::Input { pane: 1, .. }),
            "{order:?}"
        );
        assert!(
            matches!(order[2], Request::ClearScrollback { pane: 1 }),
            "{order:?}"
        );
        assert!(
            matches!(order[3], Request::Key { pane: 1, .. }),
            "{order:?}"
        );
        assert!(matches!(order[4], Request::Reset { pane: 1 }), "{order:?}");
        assert!(
            matches!(order[5], Request::Paste { pane: 1, .. }),
            "{order:?}"
        );
        assert!(
            matches!(order[6], Request::Scroll { pane: 1, .. }),
            "{order:?}"
        );
        assert!(
            matches!(order[7], Request::Wheel { pane: 1, .. }),
            "{order:?}"
        );
        assert!(
            matches!(order[8], Request::Selection { pane: 1, .. }),
            "{order:?}"
        );
        assert!(
            matches!(order[9], Request::Mouse { pane: 1, .. }),
            "{order:?}"
        );
        assert!(matches!(order[10], Request::ListPanes), "{order:?}");
    }

    #[test]
    fn clipboard_mutations_stay_ordered_in_bulk_lane() {
        assert_eq!(
            request_priority(
                &Request::ClipboardSet {
                    pane: 1,
                    text: "x".into(),
                },
                64
            ),
            WritePriority::Bulk
        );
        assert_eq!(
            request_priority(&Request::ClipboardClear { pane: 1 }, 64),
            WritePriority::Bulk
        );
        assert_eq!(
            request_priority(&Request::ClipboardAnswer { id: 1, data: None }, 64),
            WritePriority::Bulk
        );

        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (read_go_tx, read_go_rx) = crossbeam_channel::bounded::<()>(1);
        let (received_tx, received_rx) = crossbeam_channel::unbounded::<Request>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = read_go_rx.recv();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let _ = received_tx.send(env.request);
            }
        });

        let client = Client::from_stream(
            stream,
            "clipboard-bulk-order-test",
            false,
            &[],
            |_| {},
            || {},
        )
        .unwrap();
        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = true;
        }
        client
            .send(Request::ClipboardSet {
                pane: 1,
                text: "hello".into(),
            })
            .unwrap();
        client.send(Request::ClipboardClear { pane: 1 }).unwrap();
        client
            .send(Request::ClipboardAnswer {
                id: 7,
                data: Some(b"ok".to_vec()),
            })
            .unwrap();
        client.send(Request::Ping).unwrap();

        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = false;
            client.outbox.cv.notify_one();
        }
        let _ = read_go_tx.send(());
        client.flush(Some(Duration::from_secs(5))).unwrap();
        drop(client);
        server.join().unwrap();

        let order: Vec<Request> = received_rx.try_iter().collect();
        assert_eq!(order.len(), 4, "{order:?}");
        assert!(matches!(order[0], Request::Ping), "{order:?}");
        assert!(
            matches!(order[1], Request::ClipboardSet { pane: 1, .. }),
            "{order:?}"
        );
        assert!(
            matches!(order[2], Request::ClipboardClear { pane: 1 }),
            "{order:?}"
        );
        assert!(
            matches!(order[3], Request::ClipboardAnswer { id: 7, .. }),
            "{order:?}"
        );
    }

    #[test]
    fn subscribe_since_shares_high_priority_lane_with_subscribe() {
        assert_eq!(
            request_priority(&Request::Subscribe { pane: 7 }, 64),
            WritePriority::High
        );
        assert_eq!(
            request_priority(
                &Request::SubscribeSince {
                    pane: 7,
                    since_seq: 42,
                },
                64
            ),
            WritePriority::High
        );
        assert_eq!(
            request_priority(&Request::Unsubscribe { pane: 7 }, 64),
            WritePriority::High
        );
    }

    #[test]
    fn clipboard_read_chunk_uses_normal_priority_and_budget() {
        let req = Request::ClipboardReadChunk {
            pane: 7,
            id: 3,
            offset: 0,
            max_bytes: thurm_proto::CLIP_SPOOL_CHUNK_DEFAULT,
        };
        assert_eq!(request_priority(&req, 64), WritePriority::Normal);
        assert_eq!(write_budget(&req, 64), WriteBudget::Normal);
    }

    #[test]
    fn large_clipboard_answer_does_not_block_or_disconnect_concurrent_input() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (resume_tx, resume_rx) = crossbeam_channel::bounded::<()>(1);
        let (seen_tx, seen_rx) = crossbeam_channel::unbounded::<Request>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = resume_rx.recv();
            let mut r = BufReader::new(peer);
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                let _ = seen_tx.send(env.request);
            }
        });

        let client = Client::from_stream(stream, "test", false, &[], |_| {}, || {}).unwrap();

        // Large Paste stays in WritePriority::High (FIFO with Input/Key) while its byte budget
        // routes to WriteBudget::Bulk; large ClipboardReply demotes to Bulk in both.
        assert_eq!(
            request_priority(
                &Request::Paste {
                    pane: 1,
                    text: "x".into(),
                },
                128
            ),
            WritePriority::High
        );
        assert_eq!(
            request_priority(
                &Request::Paste {
                    pane: 1,
                    text: "x".repeat(128 * 1024),
                },
                128 * 1024 + 32
            ),
            WritePriority::High
        );
        assert_eq!(
            write_budget(
                &Request::Paste {
                    pane: 1,
                    text: "x".repeat(128 * 1024),
                },
                128 * 1024 + 32
            ),
            WriteBudget::Bulk
        );
        assert_eq!(
            request_priority(
                &Request::ClipboardReply {
                    pane: 1,
                    text: "x".repeat(128 * 1024),
                },
                128 * 1024 + 32
            ),
            WritePriority::Bulk
        );

        // Queue a 20 MiB ClipboardAnswer on a stalled peer: this exceeds MAX_QUEUED_WRITE_BYTES
        // (16 MiB), yet concurrent Input, Key, Focus, and Resize must still succeed and not hit
        // QueueFull or disconnect.
        client
            .send(Request::ClipboardAnswer {
                id: 1,
                data: Some(vec![b'c'; 20 * 1024 * 1024]),
            })
            .unwrap();
        assert!(client.high_pri_queued_bytes.load(Ordering::Acquire) == 0);
        assert!(client.bulk_queued_bytes.load(Ordering::Acquire) >= 20 * 1024 * 1024);

        client
            .send(Request::Input {
                pane: 1,
                data: b"abc".to_vec(),
            })
            .unwrap();
        client
            .send(Request::Focus {
                pane: 1,
                focused: true,
            })
            .unwrap();
        client
            .send(Request::Resize {
                pane: 1,
                size: thurm_proto::PaneSize {
                    cols: 100,
                    rows: 30,
                    ..Default::default()
                },
            })
            .unwrap();
        assert!(client.is_alive());

        let _ = resume_tx.send(());
        client.flush(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(client.queued_write_bytes(), 0);
        drop(client);
        server.join().unwrap();

        let received: Vec<Request> = seen_rx.try_iter().collect();
        assert_eq!(received.len(), 4);
    }

    #[test]
    fn high_pri_survives_oversized_normal_frame_on_stalled_peer() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (resume_tx, resume_rx) = crossbeam_channel::bounded::<()>(1);
        let (seen_tx, seen_rx) = crossbeam_channel::unbounded::<Request>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = resume_rx.recv();
            let mut r = BufReader::new(peer);
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                let _ = seen_tx.send(env.request);
            }
        });

        let client = Client::from_stream(stream, "test", false, &[], |_| {}, || {}).unwrap();

        // Fill the kernel socket buffer with a Bulk frame so subsequent Normal/HighPri frames
        // stay deterministically queued in user-space regardless of OS SO_SNDBUF size.
        client
            .send(Request::ClipboardAnswer {
                id: 1,
                data: Some(vec![b'b'; 2 * 1024 * 1024]),
            })
            .unwrap();

        client.set_max_queued_bytes(1024);

        // A single Normal frame > cap (20 KiB > 1 KiB) is permitted when Normal is empty (cur == 0),
        // leaving `queued_bytes > cap`.
        client
            .send(Request::Input {
                pane: 1,
                data: vec![b'n'; 20 * 1024],
            })
            .unwrap();
        assert!(
            client.queued_bytes.load(Ordering::Acquire) > 1024,
            "expected Normal queued_bytes > cap"
        );

        // HighPri interactive frames must use their isolated budget and NEVER fail with QueueFull.
        client
            .send(Request::Key {
                pane: 1,
                key: thurm_proto::KeyEvent {
                    key: thurm_proto::Key::Char('a'),
                    mods: 0,
                    action: thurm_proto::KeyAction::Press,
                    text: "a".into(),
                    shifted: None,
                    base_layout: None,
                },
            })
            .unwrap();
        client
            .send(Request::Input {
                pane: 1,
                data: b"k".to_vec(),
            })
            .unwrap();
        client.send(Request::Ping).unwrap();
        assert!(client.is_alive());
        assert!(client.high_pri_queued_bytes.load(Ordering::Acquire) > 0);

        let _ = resume_tx.send(());
        client.flush(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(client.queued_write_bytes(), 0);
        drop(client);
        server.join().unwrap();

        let received: Vec<Request> = seen_rx.try_iter().collect();
        assert_eq!(received.len(), 5);
    }

    #[test]
    fn apply_layout_and_bulk_rpcs_use_bulk_budget_without_blocking_high_pri() {
        assert_eq!(
            write_budget(&Request::GitDiff { pane: 1 }, 64),
            WriteBudget::Bulk
        );
        assert_eq!(
            write_budget(
                &Request::GitDiffScoped {
                    pane: 1,
                    scope: thurm_proto::GitDiffScope::Staged,
                },
                64
            ),
            WriteBudget::Bulk
        );
        assert_eq!(
            request_priority(
                &Request::GitDiffScoped {
                    pane: 1,
                    scope: thurm_proto::GitDiffScope::Working,
                },
                64
            ),
            WritePriority::Bulk
        );
        assert_eq!(
            write_budget(
                &Request::GitCommits {
                    pane: 1,
                    limit: Some(20),
                },
                64
            ),
            WriteBudget::Normal
        );
        assert_eq!(
            request_priority(
                &Request::GitCommits {
                    pane: 1,
                    limit: Some(20),
                },
                64
            ),
            WritePriority::Normal
        );
        for req in [
            Request::AnswerPermissionWith {
                pane: 1,
                prompt: 9,
                action: thurm_proto::PermissionAction::AllowForSession,
            },
            Request::InterruptAgent { pane: 1 },
        ] {
            assert_eq!(request_priority(&req, 64), WritePriority::High);
            assert_eq!(write_budget(&req, 64), WriteBudget::HighPri);
        }
        assert_eq!(
            write_budget(
                &Request::SubscribeAgent {
                    pane: 1,
                    limit: Some(50),
                },
                64
            ),
            WriteBudget::Bulk
        );
        assert_eq!(
            write_budget(
                &Request::AgentStreamPage {
                    pane: 1,
                    before_seq: Some(10),
                    limit: Some(25),
                },
                64
            ),
            WriteBudget::Bulk
        );
        assert_eq!(
            request_priority(
                &Request::SubscribeAgentV2 {
                    pane: 1,
                    limit: Some(50),
                },
                64
            ),
            WritePriority::Normal
        );
        assert_eq!(
            write_budget(
                &Request::SubscribeAgentV2 {
                    pane: 1,
                    limit: Some(50),
                },
                64
            ),
            WriteBudget::Bulk
        );
        for req in [
            Request::AgentStreamPageV2 {
                pane: 1,
                before_seq: Some(10),
                limit: Some(25),
            },
            Request::ReadAgentMedia {
                pane: 1,
                id: "a".repeat(64),
                offset: 0,
                max_bytes: 256 * 1024,
            },
        ] {
            assert_eq!(request_priority(&req, 64), WritePriority::Bulk);
            assert_eq!(write_budget(&req, 64), WriteBudget::Bulk);
        }
        assert_eq!(
            write_budget(
                &Request::ApplyLayout {
                    json: "{}".into(),
                    timeout_ms: 1000,
                },
                64
            ),
            WriteBudget::Bulk
        );

        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (resume_tx, resume_rx) = crossbeam_channel::bounded::<()>(1);
        let (seen_tx, seen_rx) = crossbeam_channel::unbounded::<Request>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = resume_rx.recv();
            let mut r = BufReader::new(peer);
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                let _ = seen_tx.send(env.request);
            }
        });

        let client = Client::from_stream(stream, "test", false, &[], |_| {}, || {}).unwrap();

        // A > 16 MiB ApplyLayout routes to WriteBudget::Bulk and leaves HighPri keystrokes/pings
        // unblocked even on a stalled peer.
        client
            .send(Request::ApplyLayout {
                json: "x".repeat(17 * 1024 * 1024),
                timeout_ms: 5000,
            })
            .unwrap();
        assert_eq!(client.queued_bytes.load(Ordering::Acquire), 0);
        assert!(client.bulk_queued_bytes.load(Ordering::Acquire) >= 17 * 1024 * 1024);

        client
            .send(Request::Key {
                pane: 1,
                key: thurm_proto::KeyEvent {
                    key: thurm_proto::Key::Char('z'),
                    mods: 0,
                    action: thurm_proto::KeyAction::Press,
                    text: "z".into(),
                    shifted: None,
                    base_layout: None,
                },
            })
            .unwrap();
        client.send(Request::Ping).unwrap();
        assert!(client.is_alive());

        let _ = resume_tx.send(());
        client.flush(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(client.queued_write_bytes(), 0);
        drop(client);
        server.join().unwrap();

        let received: Vec<Request> = seen_rx.try_iter().collect();
        assert_eq!(received.len(), 3);
    }

    #[test]
    fn large_paste_preserves_fifo_order_with_subsequent_input_and_uses_bulk_budget() {
        let high_pri_reqs = [
            Request::SubscribeSince {
                pane: 1,
                since_seq: 42,
            },
            Request::ClearScrollback { pane: 1 },
            Request::ClearScreen { pane: 1 },
            Request::Reset { pane: 1 },
            Request::AttachTerminal {
                pane: 1,
                size: thurm_proto::PaneSize::default(),
            },
            Request::DetachTerminal { pane: 1 },
        ];
        for req in &high_pri_reqs {
            assert_eq!(write_budget(req, 64), WriteBudget::HighPri, "{req:?}");
            assert_eq!(
                write_budget(req, HIGH_PRI_MAX_FRAME_BYTES + 1),
                WriteBudget::Normal,
                "{req:?}"
            );
        }

        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (resume_tx, resume_rx) = crossbeam_channel::bounded::<()>(1);
        let (seen_tx, seen_rx) = crossbeam_channel::unbounded::<Request>();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            let _ = resume_rx.recv();
            let mut r = BufReader::new(peer);
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                let _ = seen_tx.send(env.request);
            }
        });

        let client =
            Client::from_stream(stream, "paste-order-test", false, &[], |_| {}, || {}).unwrap();
        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = true;
        }

        // > 64 KiB Paste followed by Key and Input on the same stalled peer:
        // Key and Input must NOT overtake Paste.
        client
            .send(Request::Paste {
                pane: 1,
                text: "p".repeat(128 * 1024),
            })
            .unwrap();
        client
            .send(Request::Key {
                pane: 1,
                key: thurm_proto::KeyEvent {
                    key: thurm_proto::Key::Named(thurm_proto::NamedKey::Enter),
                    mods: 0,
                    action: thurm_proto::KeyAction::Press,
                    text: "\r".into(),
                    shifted: None,
                    base_layout: None,
                },
            })
            .unwrap();
        client
            .send(Request::Input {
                pane: 1,
                data: b"after".to_vec(),
            })
            .unwrap();

        // > 16 MiB Paste also uses WriteBudget::Bulk and does not block/disconnect HighPri input.
        client
            .send(Request::Paste {
                pane: 1,
                text: "b".repeat(17 * 1024 * 1024),
            })
            .unwrap();
        client
            .send(Request::Input {
                pane: 1,
                data: b"tail".to_vec(),
            })
            .unwrap();
        assert!(client.is_alive());
        assert!(client.bulk_queued_bytes.load(Ordering::Acquire) > MAX_QUEUED_WRITE_BYTES);
        assert!(client.high_pri_queued_bytes.load(Ordering::Acquire) > 0);

        {
            let mut ob = client.outbox.mu.lock();
            ob.writer_busy = false;
            client.outbox.cv.notify_one();
        }
        let _ = resume_tx.send(());
        client.flush(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(client.queued_write_bytes(), 0);
        drop(client);
        server.join().unwrap();

        let received: Vec<Request> = seen_rx.try_iter().collect();
        assert_eq!(received.len(), 5, "{received:?}");
        assert!(matches!(received[0], Request::Paste { ref text, .. } if text.len() == 128 * 1024));
        assert!(matches!(received[1], Request::Key { .. }));
        assert!(matches!(received[2], Request::Input { ref data, .. } if data == b"after"));
        assert!(
            matches!(received[3], Request::Paste { ref text, .. } if text.len() == 17 * 1024 * 1024)
        );
        assert!(matches!(received[4], Request::Input { ref data, .. } if data == b"tail"));
    }

    #[test]
    fn event_dropped_is_delivered_to_on_event_without_dropping_connection() {
        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Event(Event::EventDropped { count: 19 }),
            )
            .unwrap();
            let req: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            assert!(matches!(req.request, Request::CreatePaneIdempotent { .. }));
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: req.id,
                    result: Ok(Response::PaneCreated { pane: 77 }),
                },
            )
            .unwrap();
        });

        let (ev_tx, ev_rx) = crossbeam_channel::bounded(4);
        let client = Client::from_stream(
            client_stream,
            "test",
            false,
            &[],
            move |ev| {
                let _ = ev_tx.send(ev);
            },
            || {},
        )
        .unwrap();
        assert!(client.has_capability(thurm_proto::CAP_IDEMPOTENCY));
        let ev = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(ev, Event::EventDropped { count: 19 }));

        let resp = client
            .request(Request::CreatePaneIdempotent {
                pane: thurm_proto::CreatePane::default(),
                idempotency_key: Some("client-key".into()),
            })
            .unwrap();
        assert!(matches!(resp, Response::PaneCreated { pane: 77 }));
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn send_with_reply_callback_does_not_hold_pending_lock_on_response_or_unreadable_frame() {
        use std::io::Write;

        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .unwrap();

            // 1. Normal Response whose callback re-enters `send_with_reply` (acquiring `pending`).
            let req1: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: req1.id,
                    result: Ok(Response::Ok),
                },
            )
            .unwrap();

            // 2. Follow-up request sent from inside req1's callback; reply with an unreadable
            //    Response frame (valid envelope id, unknown variant) whose callback ALSO re-enters
            //    `send_with_reply`.
            let req2: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            let mut raw = codec::encode(&ServerMessage::Response {
                id: req2.id,
                result: Ok(Response::Ok),
            })
            .unwrap();
            *raw.last_mut().unwrap() = 0xff;
            assert!(codec::decode_message(&raw[4..]).is_err());
            assert_eq!(codec::response_id(&raw[4..]), Some(req2.id));
            peer.write_all(&raw).unwrap();
            peer.flush().unwrap();

            // 3. Final follow-up request sent from inside the unreadable-frame callback.
            let req3: Envelope = codec::read_message(&mut peer).unwrap().unwrap();
            codec::write_message(
                &mut peer,
                &ServerMessage::Response {
                    id: req3.id,
                    result: Ok(Response::Ok),
                },
            )
            .unwrap();
        });

        let client = Client::from_stream(client_stream, "test", false, &[], |_| {}, || {}).unwrap();
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);

        let c1 = client.clone();
        client
            .send_with_reply(Request::Ping, move |res1| {
                assert!(matches!(res1, Ok(Response::Ok)), "{res1:?}");
                let c2 = c1.clone();
                c1.send_with_reply(Request::Ping, move |res2| {
                    assert!(
                        matches!(res2, Err(ref msg) if msg == UNREADABLE_ANSWER),
                        "{res2:?}"
                    );
                    let done_tx_inner = done_tx.clone();
                    c2.send_with_reply(Request::Ping, move |res3| {
                        let _ = done_tx_inner.send(res3);
                    })
                    .unwrap();
                })
                .unwrap();
            })
            .unwrap();

        let final_res = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("callbacks must not deadlock on pending.lock()");
        assert!(matches!(final_res, Ok(Response::Ok)), "{final_res:?}");

        drop(client);
        server.join().unwrap();
    }
}
