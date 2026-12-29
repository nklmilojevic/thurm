//! NDJSON JSON-RPC 2.0 transport over a child process's stdio pipes.
//!
//! - Uses incremental bounded line reading ([`MAX_LINE_BYTES`]) so a runaway
//!   or malicious agent cannot OOM the daemon.
//! - Detaches the child into its own process group on Unix so terminal hangups
//!   do not kill it before `session/close`.
//! - Centralizes child signaling and `waitpid`/reaping under a single mutex
//!   owner so two threads can never race on a recycled PID.
//! - Records redacted wire traffic in a bounded [`TrafficRecorder`].

use std::collections::VecDeque;
use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, select_biased};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::traffic::{Direction, TrafficMessage, TrafficRecorder};

/// Maximum byte length accepted for a single stdout JSON-RPC line (16 MiB).
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum byte length retained per stderr line while draining.
const MAX_STDERR_LINE_BYTES: usize = 4096;

/// Outbound and incoming frame-count queue bounds.
const OUTBOUND_QUEUE_CAP: usize = 1024;
const INCOMING_QUEUE_CAP: usize = 1024;

/// Outbound and incoming byte-size queue bounds (32 MiB each).
const OUTBOUND_QUEUE_MAX_BYTES: usize = 32 * 1024 * 1024;
const INCOMING_QUEUE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Graceful exit window after closing stdin before signaling the child.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// Time between SIGTERM and SIGKILL during shutdown.
const KILL_GRACE: Duration = Duration::from_secs(1);

/// Short grace window before signaling the child after an unexpected stdin write failure.
const IO_FAIL_GRACE: Duration = Duration::from_millis(200);

const JSONRPC: &str = "2.0";

/// A JSON-RPC 2.0 error object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

impl RpcError {
    pub const AUTH_REQUIRED: i64 = -32000;
    pub const RESOURCE_NOT_FOUND: i64 = -32002;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INTERNAL: i64 = -32603;
    pub const REQUEST_CANCELLED: i64 = -32800;

    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
}

/// Incoming message decoded from the agent's stdout.
#[derive(Debug)]
pub enum Incoming {
    /// Request from the agent requiring a response via [`Connection::respond`].
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// One-way notification from the agent.
    Notification { method: String, params: Value },
    /// Response to an outbound request created by [`Connection::request`].
    Response {
        id: u64,
        result: Result<Value, RpcError>,
    },
    /// stdout reached EOF; no further messages will arrive.
    Closed {
        status: Option<ExitStatus>,
        stderr: Vec<String>,
    },
}

/// Result of reading one newline-delimited line with a strict byte cap.
#[derive(Debug, PartialEq, Eq)]
pub enum LineRead {
    Eof,
    Line(Vec<u8>),
    /// Line exceeded `max_bytes`; the remainder up to `\n` (or EOF) was drained.
    TooLong(usize),
}

/// Read a single `\n`-terminated line from `reader`, never buffering more than `max_bytes`.
///
/// When `fail_fast` is false, oversized lines are drained through `\n` (or EOF).
/// When `fail_fast` is true, [`LineRead::TooLong`] is returned immediately once
/// `max_bytes` is exceeded.
pub fn read_bounded_line_with_policy<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    fail_fast: bool,
) -> io::Result<LineRead> {
    let mut buf = Vec::new();
    let mut overflowed = false;
    let mut total = 0usize;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if total == 0 {
                return Ok(LineRead::Eof);
            }
            return Ok(if overflowed {
                LineRead::TooLong(total)
            } else {
                LineRead::Line(buf)
            });
        }
        let newline = chunk.iter().position(|&b| b == b'\n');
        let take = newline.map_or(chunk.len(), |i| i + 1);
        let content_len = newline.unwrap_or(take);
        total = total.saturating_add(content_len);
        if !overflowed {
            if buf.len().saturating_add(content_len) <= max_bytes {
                buf.extend_from_slice(&chunk[..content_len]);
            } else {
                buf.clear();
                overflowed = true;
                if fail_fast {
                    reader.consume(take);
                    return Ok(LineRead::TooLong(total));
                }
            }
        }
        reader.consume(take);
        if newline.is_some() {
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(if overflowed {
                LineRead::TooLong(total)
            } else {
                LineRead::Line(buf)
            });
        }
    }
}

/// Read a single `\n`-terminated line from `reader`, draining oversized lines through `\n`.
pub fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<LineRead> {
    read_bounded_line_with_policy(reader, max_bytes, false)
}

fn set_fd_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is an open file descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is valid and `flags` came from `F_GETFD`.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_fd_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is an open file descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is valid and `flags` came from `F_GETFL`.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn make_wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element stack array.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe2` succeeded and transferred ownership of both descriptors to us.
    let read_end = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_end = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_end, write_end))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
fn make_wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    // Hold the shared `SPAWN_LOCK` across `pipe()` and both `FD_CLOEXEC` updates so a
    // concurrent `Pty::spawn_strict_direct_exec` child cannot inherit either descriptor.
    let _spawning = thurm_config::SPAWN_LOCK.lock();
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element stack array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe` succeeded and transferred ownership of both descriptors to us.
    let read_end = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_end = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_fd_cloexec(read_end.as_raw_fd())?;
    set_fd_cloexec(write_end.as_raw_fd())?;
    set_fd_nonblocking(read_end.as_raw_fd())?;
    set_fd_nonblocking(write_end.as_raw_fd())?;
    Ok((read_end, write_end))
}

/// Self-pipe used to interrupt blocking `poll()` calls in I/O workers.
struct WakePipe {
    read_end: OwnedFd,
    write_end: OwnedFd,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let (read_end, write_end) = make_wake_pipe()?;
        Ok(Self {
            read_end,
            write_end,
        })
    }

    fn read_fd(&self) -> RawFd {
        self.read_end.as_raw_fd()
    }

    fn wake(&self) {
        let byte = 1u8;
        // SAFETY: `write_end` is an open nonblocking pipe fd; writing 1 byte is atomic and
        // ignores EAGAIN/EPIPE if already signaled or closed.
        unsafe {
            let _ = libc::write(
                self.write_end.as_raw_fd(),
                (&byte as *const u8).cast(),
                1,
            );
        }
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `read_end` is an open nonblocking pipe fd.
            let n = unsafe {
                libc::read(
                    self.read_end.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

fn poll_with_wake(fd: RawFd, events: libc::c_short, wake: &WakePipe) -> io::Result<()> {
    let mut fds = [
        libc::pollfd {
            fd,
            events,
            revents: 0,
        },
        libc::pollfd {
            fd: wake.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: `fds` points to 2 initialized `pollfd` entries.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if fds[1].revents != 0 {
            wake.drain();
        }
        return Ok(());
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PollLine {
    Eof,
    Cancelled,
    Line(Vec<u8>),
    TooLong(usize),
}

struct NonBlockingLineReader<R> {
    inner: R,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
}

impl<R: Read + AsRawFd> NonBlockingLineReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: vec![0u8; 8192],
            pos: 0,
            filled: 0,
        }
    }

    fn read_line(
        &mut self,
        wake: &WakePipe,
        closing: &AtomicBool,
        io_failed: &AtomicBool,
        max_bytes: usize,
        fail_fast: bool,
    ) -> io::Result<PollLine> {
        let mut out = Vec::new();
        let mut overflowed = false;
        let mut total = 0usize;
        loop {
            if closing.load(Ordering::Acquire) || io_failed.load(Ordering::Acquire) {
                return Ok(PollLine::Cancelled);
            }
            if self.pos == self.filled {
                match self.inner.read(&mut self.buf) {
                    Ok(0) => {
                        if total == 0 {
                            return Ok(PollLine::Eof);
                        }
                        return Ok(if overflowed {
                            PollLine::TooLong(total)
                        } else {
                            PollLine::Line(out)
                        });
                    }
                    Ok(n) => {
                        self.pos = 0;
                        self.filled = n;
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        if closing.load(Ordering::Acquire) || io_failed.load(Ordering::Acquire) {
                            return Ok(PollLine::Cancelled);
                        }
                        poll_with_wake(self.inner.as_raw_fd(), libc::POLLIN, wake)?;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            let chunk = &self.buf[self.pos..self.filled];
            let newline = chunk.iter().position(|&b| b == b'\n');
            let take = newline.map_or(chunk.len(), |i| i + 1);
            let content_len = newline.unwrap_or(take);
            total = total.saturating_add(content_len);
            if !overflowed {
                if out.len().saturating_add(content_len) <= max_bytes {
                    out.extend_from_slice(&chunk[..content_len]);
                } else {
                    out.clear();
                    overflowed = true;
                    if fail_fast {
                        self.pos += take;
                        return Ok(PollLine::TooLong(total));
                    }
                }
            }
            self.pos += take;
            if newline.is_some() {
                if out.last() == Some(&b'\r') {
                    out.pop();
                }
                return Ok(if overflowed {
                    PollLine::TooLong(total)
                } else {
                    PollLine::Line(out)
                });
            }
        }
    }
}

/// Errors produced when spawning or communicating with an ACP subprocess.
#[derive(Debug)]
pub enum RpcTransportError {
    Spawn { program: String, source: io::Error },
    Thread(io::Error),
    MissingPipes,
    Disconnected,
    QueueFull,
    InvalidInput(String),
    Serialize(serde_json::Error),
}

impl std::fmt::Display for RpcTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn { program, source } => {
                write!(f, "failed to spawn ACP agent {program:?}: {source}")
            }
            Self::Thread(e) => write!(f, "failed to spawn ACP I/O thread: {e}"),
            Self::MissingPipes => write!(f, "ACP agent child missing stdio pipes"),
            Self::Disconnected => write!(f, "ACP connection closed"),
            Self::QueueFull => write!(f, "ACP outbound queue full"),
            Self::InvalidInput(msg) => write!(f, "invalid ACP request: {msg}"),
            Self::Serialize(e) => write!(f, "failed to serialize ACP message: {e}"),
        }
    }
}

impl std::error::Error for RpcTransportError {}

/// Live child ownership guarded by a single mutex so signal/waitpid never race.
struct ChildOwner {
    child: Option<Child>,
    /// True once `process_group(0)` was applied on spawn (safe to signal `-pid`).
    own_pgid: bool,
    status: Option<ExitStatus>,
    reaped: bool,
}

impl ChildOwner {
    fn signal_group(&self, sig: libc::c_int) {
        let Some(child) = self.child.as_ref() else {
            return;
        };
        let pid = child.id();
        if pid == 0 || pid > i32::MAX as u32 {
            return;
        }
        let target = if self.own_pgid {
            -(pid as libc::pid_t)
        } else {
            pid as libc::pid_t
        };
        // SAFETY: `pid` is owned by `self.child` which has not been reaped yet, so it
        // cannot have been recycled. `pid` was validated into `1..=i32::MAX`.
        unsafe {
            libc::kill(target, sig);
        }
    }

    fn try_reap(&mut self) -> Option<ExitStatus> {
        if self.reaped {
            return self.status;
        }
        if let Some(child) = self.child.as_mut()
            && let Ok(Some(st)) = child.try_wait()
        {
            self.status = Some(st);
            self.reaped = true;
            self.child = None;
            return Some(st);
        }
        None
    }

    fn force_reap(&mut self) -> Option<ExitStatus> {
        if let Some(st) = self.try_reap() {
            return Some(st);
        }
        self.signal_group(libc::SIGKILL);
        if let Some(mut child) = self.child.take() {
            let st = child.wait().ok();
            self.status = st;
            self.reaped = true;
            return st;
        }
        self.status
    }
}

struct QueuedFrame {
    bytes: Vec<u8>,
    queued_bytes: Arc<AtomicUsize>,
}

impl Drop for QueuedFrame {
    fn drop(&mut self) {
        self.queued_bytes
            .fetch_sub(self.bytes.len(), Ordering::Release);
    }
}

struct IncomingQueueInner {
    items: VecDeque<(Incoming, usize)>,
    bytes: usize,
    closed_event: Option<Incoming>,
    eof: bool,
    aborted: bool,
}

/// Incoming message queue bounded by both frame count and byte size, with a
/// dedicated slot ensuring the terminal [`Incoming::Closed`] event is delivered
/// before consumers observe EOF/closed state.
pub struct IncomingQueue {
    inner: StdMutex<IncomingQueueInner>,
    not_empty: Condvar,
    not_full: Condvar,
    count_cap: usize,
    byte_cap: usize,
    shared_closed: Arc<AtomicBool>,
}

impl IncomingQueue {
    fn new(count_cap: usize, byte_cap: usize, shared_closed: Arc<AtomicBool>) -> Self {
        Self {
            inner: StdMutex::new(IncomingQueueInner {
                items: VecDeque::new(),
                bytes: 0,
                closed_event: None,
                eof: false,
                aborted: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            count_cap,
            byte_cap,
            shared_closed,
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, IncomingQueueInner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    fn push(&self, msg: Incoming, msg_bytes: usize) -> bool {
        let mut inner = self.lock_inner();
        while !inner.aborted
            && !inner.items.is_empty()
            && (inner.items.len() >= self.count_cap
                || inner.bytes.saturating_add(msg_bytes) > self.byte_cap)
        {
            inner = match self.not_full.wait(inner) {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
        }
        if inner.aborted {
            return false;
        }
        inner.bytes = inner.bytes.saturating_add(msg_bytes);
        inner.items.push_back((msg, msg_bytes));
        self.not_empty.notify_one();
        true
    }

    fn finish_closed(&self, closed: Incoming) -> bool {
        let mut inner = self.lock_inner();
        if inner.aborted {
            self.shared_closed.store(true, Ordering::Release);
            return false;
        }
        inner.eof = true;
        inner.closed_event = Some(closed);
        self.not_empty.notify_all();
        true
    }

    fn abort(&self) {
        let mut inner = self.lock_inner();
        inner.aborted = true;
        inner.eof = true;
        inner.closed_event = None;
        inner.items.clear();
        inner.bytes = 0;
        self.shared_closed.store(true, Ordering::Release);
        self.not_empty.notify_all();
        self.not_full.notify_all();
    }

    fn pop_locked(&self, inner: &mut IncomingQueueInner) -> Option<Incoming> {
        if let Some((msg, msg_bytes)) = inner.items.pop_front() {
            inner.bytes = inner.bytes.saturating_sub(msg_bytes);
            self.not_full.notify_one();
            return Some(msg);
        }
        if let Some(closed) = inner.closed_event.take() {
            self.shared_closed.store(true, Ordering::Release);
            return Some(closed);
        }
        None
    }

    pub fn try_recv(&self) -> Option<Incoming> {
        let mut inner = self.lock_inner();
        self.pop_locked(&mut inner)
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<Incoming> {
        let mut inner = self.lock_inner();
        if let Some(msg) = self.pop_locked(&mut inner) {
            return Some(msg);
        }
        if inner.eof || inner.aborted {
            return None;
        }
        let deadline = Instant::now().checked_add(timeout)?;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return self.pop_locked(&mut inner);
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, _) = match self.not_empty.wait_timeout(inner, remaining) {
                Ok(pair) => pair,
                Err(p) => p.into_inner(),
            };
            inner = guard;
            if let Some(msg) = self.pop_locked(&mut inner) {
                return Some(msg);
            }
            if inner.eof || inner.aborted {
                return None;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.lock_inner().items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn queued_bytes(&self) -> usize {
        self.lock_inner().bytes
    }
}

#[derive(Default)]
struct StderrStats {
    lines: u64,
    bytes: u64,
    truncated: u64,
}

struct Shared {
    child: StdMutex<ChildOwner>,
    reaped_cv: Condvar,
    stderr_stats: Mutex<StderrStats>,
    stderr_done: StdMutex<bool>,
    stderr_done_cv: Condvar,
    transport_error: Mutex<Option<String>>,
    traffic: TrafficRecorder,
    closed: Arc<AtomicBool>,
    closing: AtomicBool,
    io_failed: AtomicBool,
    writer_stop: AtomicBool,
    write_closed: AtomicBool,
    reader_wake: WakePipe,
    stderr_wake: WakePipe,
    writer_wake: WakePipe,
}

impl Shared {
    fn lock_child(&self) -> std::sync::MutexGuard<'_, ChildOwner> {
        match self.child.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    fn closed_diagnostics(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(err) = self.transport_error.lock().clone() {
            out.push(err);
        }
        let stats = self.stderr_stats.lock();
        if stats.lines > 0 || stats.bytes > 0 {
            if stats.truncated > 0 {
                out.push(format!(
                    "[stderr suppressed: {} lines, {} bytes, {} truncated]",
                    stats.lines, stats.bytes, stats.truncated
                ));
            } else {
                out.push(format!(
                    "[stderr suppressed: {} lines, {} bytes]",
                    stats.lines, stats.bytes
                ));
            }
        }
        out
    }

    /// Wait for the child to exit up to `timeout` without holding `self.child` across sleeps.
    fn wait_bounded(&self, timeout: Duration) -> Option<ExitStatus> {
        let mut owner = self.lock_child();
        if let Some(st) = owner.try_reap() {
            self.reaped_cv.notify_all();
            return Some(st);
        }
        let deadline = Instant::now().checked_add(timeout)?;
        loop {
            let now = Instant::now();
            if now >= deadline {
                let st = owner.try_reap();
                if st.is_some() {
                    self.reaped_cv.notify_all();
                }
                return st;
            }
            let remaining = deadline.saturating_duration_since(now);
            let wait_for = remaining.min(Duration::from_millis(15));
            let (guard, _) = match self.reaped_cv.wait_timeout(owner, wait_for) {
                Ok(pair) => pair,
                Err(p) => p.into_inner(),
            };
            owner = guard;
            if let Some(st) = owner.try_reap() {
                self.reaped_cv.notify_all();
                return Some(st);
            }
        }
    }

    fn force_reap(&self) -> Option<ExitStatus> {
        let st = self.lock_child().force_reap();
        self.reaped_cv.notify_all();
        st
    }
}

/// Running ACP agent subprocess and line-delimited JSON-RPC connection.
pub struct Connection {
    out_tx: Mutex<Option<Sender<QueuedFrame>>>,
    stop_tx: Mutex<Option<Sender<()>>>,
    queued_out_bytes: Arc<AtomicUsize>,
    next_id: AtomicU64,
    shared: Arc<Shared>,
    incoming_queue: Mutex<Option<Arc<IncomingQueue>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Connection {
    /// Spawn `command` with piped stdio and start bounded reader/writer/stderr threads.
    pub fn spawn(command: Command) -> Result<Self, RpcTransportError> {
        Self::spawn_with(command, |cmd| cmd.spawn())
    }

    /// Spawn `command` using caller-supplied `spawn_fn` (e.g., daemon `SPAWN_LOCK` wrapper)
    /// so no concurrent descriptor escapes into the child process.
    pub fn spawn_with<F>(mut command: Command, spawn_fn: F) -> Result<Self, RpcTransportError>
    where
        F: FnOnce(&mut Command) -> io::Result<Child>,
    {
        let program = command.get_program().to_string_lossy().into_owned();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.process_group(0);

        let mut child = spawn_fn(&mut command)
            .map_err(|source| RpcTransportError::Spawn { program, source })?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(RpcTransportError::MissingPipes);
        };

        let setup_io = || -> io::Result<(WakePipe, WakePipe, WakePipe)> {
            set_fd_nonblocking(stdin.as_raw_fd())?;
            set_fd_nonblocking(stdout.as_raw_fd())?;
            set_fd_nonblocking(stderr.as_raw_fd())?;
            Ok((WakePipe::new()?, WakePipe::new()?, WakePipe::new()?))
        };
        let (reader_wake, stderr_wake, writer_wake) = match setup_io() {
            Ok(pipes) => pipes,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RpcTransportError::Thread(err));
            }
        };

        let closed = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            child: StdMutex::new(ChildOwner {
                child: Some(child),
                own_pgid: true,
                status: None,
                reaped: false,
            }),
            reaped_cv: Condvar::new(),
            stderr_stats: Mutex::new(StderrStats::default()),
            stderr_done: StdMutex::new(false),
            stderr_done_cv: Condvar::new(),
            transport_error: Mutex::new(None),
            traffic: TrafficRecorder::new(),
            closed: Arc::clone(&closed),
            closing: AtomicBool::new(false),
            io_failed: AtomicBool::new(false),
            writer_stop: AtomicBool::new(false),
            write_closed: AtomicBool::new(false),
            reader_wake,
            stderr_wake,
            writer_wake,
        });

        let (out_tx, out_rx) = bounded::<QueuedFrame>(OUTBOUND_QUEUE_CAP);
        let (stop_tx, stop_rx) = bounded::<()>(1);
        let in_queue = Arc::new(IncomingQueue::new(
            INCOMING_QUEUE_CAP,
            INCOMING_QUEUE_MAX_BYTES,
            closed,
        ));

        let mut handles: Vec<JoinHandle<()>> = Vec::with_capacity(3);
        let cleanup_on_err = |out_tx: Sender<QueuedFrame>,
                              stop_tx: Sender<()>,
                              in_queue: &Arc<IncomingQueue>,
                              shared: &Arc<Shared>,
                              handles: Vec<JoinHandle<()>>,
                              err: io::Error| {
            shared.closing.store(true, Ordering::Release);
            shared.writer_stop.store(true, Ordering::Release);
            drop(out_tx);
            drop(stop_tx);
            shared.writer_wake.wake();
            shared.reader_wake.wake();
            shared.stderr_wake.wake();
            in_queue.abort();
            shared.force_reap();
            join_threads(handles);
            RpcTransportError::Thread(err)
        };

        let writer_handle = {
            let s = Arc::clone(&shared);
            let srx = stop_rx.clone();
            match std::thread::Builder::new()
                .name("acp-writer".into())
                .spawn(move || writer_loop(stdin, out_rx, srx, s))
            {
                Ok(h) => h,
                Err(err) => {
                    return Err(cleanup_on_err(out_tx, stop_tx, &in_queue, &shared, handles, err));
                }
            }
        };
        handles.push(writer_handle);

        let stderr_handle = {
            let s = Arc::clone(&shared);
            match std::thread::Builder::new()
                .name("acp-stderr".into())
                .spawn(move || stderr_loop(stderr, s))
            {
                Ok(h) => h,
                Err(err) => {
                    return Err(cleanup_on_err(out_tx, stop_tx, &in_queue, &shared, handles, err));
                }
            }
        };
        handles.push(stderr_handle);

        let reader_handle = {
            let s = Arc::clone(&shared);
            let q = Arc::clone(&in_queue);
            match std::thread::Builder::new()
                .name("acp-reader".into())
                .spawn(move || reader_loop(stdout, q, s))
            {
                Ok(h) => h,
                Err(err) => {
                    return Err(cleanup_on_err(out_tx, stop_tx, &in_queue, &shared, handles, err));
                }
            }
        };
        handles.push(reader_handle);

        Ok(Self {
            out_tx: Mutex::new(Some(out_tx)),
            stop_tx: Mutex::new(Some(stop_tx)),
            queued_out_bytes: Arc::new(AtomicUsize::new(0)),
            next_id: AtomicU64::new(1),
            shared,
            incoming_queue: Mutex::new(Some(in_queue)),
            threads: Mutex::new(handles),
        })
    }

    /// Cloned handle for the byte- and count-bounded incoming message queue.
    /// Returns `None` after shutdown/close.
    pub fn incoming(&self) -> Option<Arc<IncomingQueue>> {
        self.incoming_queue.lock().clone()
    }

    /// Reserve the next outbound JSON-RPC request id before sending.
    pub fn next_request_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Send a JSON-RPC request using a pre-allocated numeric `id`.
    pub fn request_with_id(
        &self,
        id: u64,
        method: &str,
        params: Value,
    ) -> Result<(), RpcTransportError> {
        let mut obj = Map::new();
        obj.insert("jsonrpc".into(), Value::String(JSONRPC.into()));
        obj.insert("id".into(), Value::from(id));
        obj.insert("method".into(), Value::String(method.into()));
        if !params.is_null() {
            obj.insert("params".into(), params);
        }
        self.send_value(Value::Object(obj))
    }

    /// Send a JSON-RPC request and return its assigned numeric id.
    pub fn request(&self, method: &str, params: Value) -> Result<u64, RpcTransportError> {
        let id = self.next_request_id();
        self.request_with_id(id, method, params)?;
        Ok(id)
    }

    /// Send a JSON-RPC notification (no id, no response expected).
    pub fn notify(&self, method: &str, params: Value) -> Result<(), RpcTransportError> {
        let mut obj = Map::new();
        obj.insert("jsonrpc".into(), Value::String(JSONRPC.into()));
        obj.insert("method".into(), Value::String(method.into()));
        if !params.is_null() {
            obj.insert("params".into(), params);
        }
        self.send_value(Value::Object(obj))
    }

    /// Respond to an agent-initiated JSON-RPC request.
    pub fn respond(&self, id: Value, result: Result<Value, RpcError>) -> Result<(), RpcTransportError> {
        let mut obj = Map::new();
        obj.insert("jsonrpc".into(), Value::String(JSONRPC.into()));
        obj.insert("id".into(), id);
        match result {
            Ok(val) => {
                obj.insert("result".into(), val);
            }
            Err(err) => {
                let err_val = serde_json::to_value(err).map_err(RpcTransportError::Serialize)?;
                obj.insert("error".into(), err_val);
            }
        }
        self.send_value(Value::Object(obj))
    }

    fn send_value(&self, value: Value) -> Result<(), RpcTransportError> {
        if self.shared.write_closed.load(Ordering::Acquire) {
            return Err(RpcTransportError::Disconnected);
        }
        let guard = self.out_tx.lock();
        let tx = guard.as_ref().ok_or(RpcTransportError::Disconnected)?;
        let mut line = serde_json::to_vec(&value).map_err(RpcTransportError::Serialize)?;
        let raw_len = line.len();
        line.push(b'\n');
        self.try_reserve_out_bytes(line.len())?;
        let frame = QueuedFrame {
            bytes: line,
            queued_bytes: Arc::clone(&self.queued_out_bytes),
        };
        tx.try_send(frame).map_err(|err| match err {
            crossbeam_channel::TrySendError::Full(_) => RpcTransportError::QueueFull,
            crossbeam_channel::TrySendError::Disconnected(_) => RpcTransportError::Disconnected,
        })?;
        self.shared
            .traffic
            .record_value(Direction::Out, raw_len, value);
        Ok(())
    }

    fn try_reserve_out_bytes(&self, len: usize) -> Result<(), RpcTransportError> {
        if len > OUTBOUND_QUEUE_MAX_BYTES {
            return Err(RpcTransportError::QueueFull);
        }
        self.queued_out_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let next = cur.checked_add(len)?;
                (next <= OUTBOUND_QUEUE_MAX_BYTES).then_some(next)
            })
            .map(|_| ())
            .map_err(|_| RpcTransportError::QueueFull)
    }

    /// Return redacted traffic messages recorded after `since_seq`.
    pub fn traffic_since(&self, since_seq: u64) -> Vec<TrafficMessage> {
        self.shared.traffic.since(since_seq)
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Close stdin, abort the incoming queue, terminate/reap the child, and cancel + join
    /// all I/O workers so descendants keeping pipes open never leak threads or FDs.
    /// Safe to invoke through `&self` (e.g. from `Arc<AcpClient>`) and idempotent.
    pub fn close(&self, grace: Duration) -> Option<ExitStatus> {
        self.shared.closing.store(true, Ordering::Release);
        // Drop out_tx first so any already-enqueued shutdown request (e.g. session/close)
        // can flush before stdin closes; abort incoming queue and wake read workers
        // immediately so a full buffer or descendant pipe holder never blocks shutdown.
        self.out_tx.lock().take();
        if let Some(q) = self.incoming_queue.lock().take() {
            q.abort();
        }
        self.shared.reader_wake.wake();
        self.shared.stderr_wake.wake();
        self.shared.closed.store(true, Ordering::Release);

        let status = if let Some(st) = self.shared.wait_bounded(grace) {
            Some(st)
        } else {
            // Grace expired: stop draining outbound frames so writer_loop closes stdin immediately.
            self.shared.writer_stop.store(true, Ordering::Release);
            self.stop_tx.lock().take();
            self.shared.writer_wake.wake();
            self.shared.lock_child().signal_group(libc::SIGTERM);
            self.shared
                .wait_bounded(KILL_GRACE)
                .or_else(|| self.shared.force_reap())
        };
        self.shared.writer_stop.store(true, Ordering::Release);
        self.stop_tx.lock().take();
        self.shared.writer_wake.wake();
        self.shared.reader_wake.wake();
        self.shared.stderr_wake.wake();

        let handles = std::mem::take(&mut *self.threads.lock());
        join_threads(handles);
        status
    }

    /// Close stdin and gracefully terminate/reap the agent subprocess.
    pub fn shutdown(&mut self, grace: Duration) -> Option<ExitStatus> {
        self.close(grace)
    }
}

fn join_threads(handles: Vec<JoinHandle<()>>) {
    for handle in handles {
        let _ = handle.join();
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.close(Duration::from_millis(250));
    }
}

fn write_all_cancellable(
    stdin: &mut (impl Write + AsRawFd),
    mut data: &[u8],
    wake: &WakePipe,
    stop: &AtomicBool,
) -> io::Result<bool> {
    while !data.is_empty() {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        match stdin.write(data) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "stdin pipe closed",
                ));
            }
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if stop.load(Ordering::Acquire) {
                    return Ok(false);
                }
                poll_with_wake(stdin.as_raw_fd(), libc::POLLOUT, wake)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn writer_loop(
    mut stdin: impl Write + AsRawFd,
    rx: Receiver<QueuedFrame>,
    stop_rx: Receiver<()>,
    shared: Arc<Shared>,
) {
    loop {
        if shared.writer_stop.load(Ordering::Acquire) {
            break;
        }
        let frame = select_biased! {
            recv(stop_rx) -> _ => break,
            recv(rx) -> res => match res {
                Ok(f) => f,
                Err(_) => break,
            },
        };
        if shared.writer_stop.load(Ordering::Acquire) {
            break;
        }
        match write_all_cancellable(
            &mut stdin,
            &frame.bytes,
            &shared.writer_wake,
            &shared.writer_stop,
        ) {
            Ok(true) => {}
            Ok(false) => break,
            Err(err) => {
                if !shared.closing.load(Ordering::Acquire)
                    && !shared.writer_stop.load(Ordering::Acquire)
                {
                    let msg = format!("[protocol error: stdin write failed: {:?}]", err.kind());
                    log::debug!("acp writer failed unexpectedly: {:?}", err.kind());
                    shared
                        .traffic
                        .record_note(Direction::Out, frame.bytes.len(), msg.clone());
                    {
                        let mut te = shared.transport_error.lock();
                        if te.is_none() {
                            *te = Some(msg);
                        }
                    }
                    shared.write_closed.store(true, Ordering::Release);
                    shared.io_failed.store(true, Ordering::Release);
                    shared.reader_wake.wake();
                    shared.stderr_wake.wake();
                }
                break;
            }
        }
    }
    drop(stdin);
    shared.write_closed.store(true, Ordering::Release);
}

fn stderr_loop(stderr: impl Read + AsRawFd, shared: Arc<Shared>) {
    let mut reader = NonBlockingLineReader::new(stderr);
    let mut lines = 0u64;
    let mut bytes = 0u64;
    let mut truncated = 0u64;
    loop {
        match reader.read_line(
            &shared.stderr_wake,
            &shared.closing,
            &shared.io_failed,
            MAX_STDERR_LINE_BYTES,
            false,
        ) {
            Ok(PollLine::Eof | PollLine::Cancelled) | Err(_) => break,
            Ok(PollLine::Line(line)) => {
                lines = lines.saturating_add(1);
                bytes = bytes.saturating_add(line.len() as u64);
            }
            Ok(PollLine::TooLong(n)) => {
                lines = lines.saturating_add(1);
                bytes = bytes.saturating_add(n as u64);
                truncated = truncated.saturating_add(1);
            }
        }
    }
    if lines > 0 || bytes > 0 {
        let mut stats = shared.stderr_stats.lock();
        stats.lines = stats.lines.saturating_add(lines);
        stats.bytes = stats.bytes.saturating_add(bytes);
        stats.truncated = stats.truncated.saturating_add(truncated);
    }
    let mut done = match shared.stderr_done.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    *done = true;
    shared.stderr_done_cv.notify_all();
}

fn handle_stdout_line(bytes: Vec<u8>, queue: &IncomingQueue, shared: &Shared) -> bool {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return true;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        shared
            .traffic
            .record_raw_line(Direction::In, &String::from_utf8_lossy(&bytes));
        return true;
    };
    match serde_json::from_str::<Value>(text) {
        Ok(val) => {
            let byte_len = bytes.len();
            shared
                .traffic
                .record_value(Direction::In, byte_len, val.clone());
            if let Some(msg) = classify_incoming(val)
                && !queue.push(msg, byte_len)
            {
                return false;
            }
        }
        Err(_) => {
            shared.traffic.record_raw_line(Direction::In, text);
        }
    }
    true
}

fn record_oversized_stdout(shared: &Shared, max_line_bytes: usize, n: usize) {
    let msg = format!(
        "[protocol error: stdout line exceeded {max_line_bytes} bytes ({n} bytes)]"
    );
    log::warn!("acp stdout line exceeded {max_line_bytes} bytes ({n} bytes); closing transport");
    shared.traffic.record_note(Direction::In, n, msg.clone());
    *shared.transport_error.lock() = Some(msg);
}

fn finish_reader(queue: &IncomingQueue, shared: &Shared) {
    let status = if shared.closing.load(Ordering::Acquire) {
        shared.lock_child().try_reap()
    } else if shared.io_failed.load(Ordering::Acquire) {
        shared.wait_bounded(IO_FAIL_GRACE).or_else(|| {
            shared.lock_child().signal_group(libc::SIGTERM);
            shared
                .wait_bounded(KILL_GRACE)
                .or_else(|| shared.force_reap())
        })
    } else {
        shared
            .wait_bounded(SHUTDOWN_GRACE)
            .or_else(|| shared.force_reap())
    };
    if !shared.closing.load(Ordering::Acquire) && status.is_some() {
        let done = match shared.stderr_done.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if !*done {
            let _ = shared
                .stderr_done_cv
                .wait_timeout_while(done, Duration::from_millis(200), |d| !*d);
        }
    }
    let stderr = shared.closed_diagnostics();
    let _ = queue.finish_closed(Incoming::Closed { status, stderr });
}

fn reader_loop(stdout: impl Read + AsRawFd, queue: Arc<IncomingQueue>, shared: Arc<Shared>) {
    let mut reader = NonBlockingLineReader::new(stdout);
    loop {
        if shared.closing.load(Ordering::Acquire) || shared.io_failed.load(Ordering::Acquire) {
            break;
        }
        match reader.read_line(
            &shared.reader_wake,
            &shared.closing,
            &shared.io_failed,
            MAX_LINE_BYTES,
            true,
        ) {
            Ok(PollLine::Eof | PollLine::Cancelled) => break,
            Ok(PollLine::TooLong(n)) => {
                record_oversized_stdout(&shared, MAX_LINE_BYTES, n);
                break;
            }
            Ok(PollLine::Line(bytes)) => {
                if !handle_stdout_line(bytes, &queue, &shared) {
                    break;
                }
            }
            Err(err) => {
                log::debug!("acp reader error: {err}");
                break;
            }
        }
    }
    finish_reader(&queue, &shared);
}

#[cfg(test)]
fn reader_loop_with_limit(
    stdout: impl Read,
    queue: Arc<IncomingQueue>,
    shared: Arc<Shared>,
    max_line_bytes: usize,
) {
    let mut reader = std::io::BufReader::new(stdout);
    loop {
        if shared.closing.load(Ordering::Acquire) {
            break;
        }
        match read_bounded_line_with_policy(&mut reader, max_line_bytes, true) {
            Ok(LineRead::Eof) => break,
            Ok(LineRead::TooLong(n)) => {
                record_oversized_stdout(&shared, max_line_bytes, n);
                break;
            }
            Ok(LineRead::Line(bytes)) => {
                if !handle_stdout_line(bytes, &queue, &shared) {
                    break;
                }
            }
            Err(err) => {
                log::debug!("acp reader error: {err}");
                break;
            }
        }
    }
    finish_reader(&queue, &shared);
}

fn classify_incoming(val: Value) -> Option<Incoming> {
    let obj = val.as_object()?;
    if obj.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC) {
        return None;
    }
    let method = match obj.get("method") {
        Some(m) => Some(m.as_str()?),
        None => None,
    };
    let id = obj.get("id");
    match (method, id) {
        (Some(method), Some(id)) if !id.is_null() => Some(Incoming::Request {
            id: id.clone(),
            method: method.to_owned(),
            params: obj.get("params").cloned().unwrap_or(Value::Null),
        }),
        (Some(method), _) => Some(Incoming::Notification {
            method: method.to_owned(),
            params: obj.get("params").cloned().unwrap_or(Value::Null),
        }),
        (None, Some(id)) => {
            let id_num = id.as_u64()?;
            let result_field = obj.get("result");
            let error_field = obj.get("error");
            match (result_field, error_field) {
                (Some(_), Some(_)) => Some(Incoming::Response {
                    id: id_num,
                    result: Err(RpcError::new(
                        RpcError::INTERNAL,
                        "malformed JSON-RPC response: contains both result and error",
                    )),
                }),
                (None, Some(err_val)) => {
                    let err = serde_json::from_value::<RpcError>(err_val.clone()).unwrap_or_else(
                        |_| RpcError::new(RpcError::INTERNAL, "malformed JSON-RPC error object"),
                    );
                    Some(Incoming::Response {
                        id: id_num,
                        result: Err(err),
                    })
                }
                (Some(res), None) => Some(Incoming::Response {
                    id: id_num,
                    result: Ok(res.clone()),
                }),
                (None, None) => Some(Incoming::Response {
                    id: id_num,
                    result: Err(RpcError::new(
                        RpcError::INTERNAL,
                        "malformed JSON-RPC response: missing result and error",
                    )),
                }),
            }
        }
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn bounded_line_reader_handles_normal_crlf_and_oversized() {
        let mut c = Cursor::new(b"hello\r\nworld\n123456789012345\nshort");
        assert_eq!(
            read_bounded_line(&mut c, 8).unwrap(),
            LineRead::Line(b"hello".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut c, 8).unwrap(),
            LineRead::Line(b"world".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut c, 8).unwrap(),
            LineRead::TooLong(15)
        );
        assert_eq!(
            read_bounded_line(&mut c, 8).unwrap(),
            LineRead::Line(b"short".to_vec())
        );
        assert_eq!(read_bounded_line(&mut c, 8).unwrap(), LineRead::Eof);
    }

    #[test]
    fn shutdown_does_not_deadlock_when_incoming_buffer_is_full() {
        let mut cmd = Command::new("/bin/sh");
        // Emit well over INCOMING_QUEUE_CAP (1024) JSON notifications without reading stdin.
        cmd.args([
            "-c",
            "i=0; while [ $i -lt 2500 ]; do printf '{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"i\":%d}}\\n' $i; i=$((i+1)); done; sleep 10",
        ]);
        let mut conn = Connection::spawn(cmd).unwrap();
        let queue = conn.incoming().unwrap();
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while queue.len() < INCOMING_QUEUE_CAP && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            queue.len(),
            INCOMING_QUEUE_CAP,
            "expected incoming queue to fill before shutdown"
        );
        let start = Instant::now();
        let _ = conn.shutdown(Duration::from_millis(200));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "shutdown took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn incoming_queue_bounds_bytes_and_delivers_terminal_closed() {
        let closed = Arc::new(AtomicBool::new(false));
        let q = Arc::new(IncomingQueue::new(100, 16, Arc::clone(&closed)));
        assert!(q.push(
            Incoming::Notification {
                method: "a".into(),
                params: Value::Null,
            },
            10,
        ));
        assert_eq!(q.queued_bytes(), 10);

        let q2 = Arc::clone(&q);
        let blocked = std::thread::spawn(move || {
            // 10 + 10 = 20 > 16 byte cap, so this blocks until the first item is popped.
            q2.push(
                Incoming::Notification {
                    method: "b".into(),
                    params: Value::Null,
                },
                10,
            )
        });
        std::thread::sleep(Duration::from_millis(30));
        assert!(!blocked.is_finished(), "expected byte cap to block push");
        assert!(q.finish_closed(Incoming::Closed {
            status: None,
            stderr: vec![],
        }));
        assert!(!closed.load(Ordering::Acquire));
        assert!(matches!(q.try_recv(), Some(Incoming::Notification { method, .. }) if method == "a"));
        assert!(blocked.join().unwrap());
        assert!(matches!(q.try_recv(), Some(Incoming::Notification { method, .. }) if method == "b"));
        assert!(!closed.load(Ordering::Acquire));
        assert!(matches!(q.recv_timeout(Duration::from_millis(100)), Some(Incoming::Closed { .. })));
        assert!(closed.load(Ordering::Acquire));
    }

    #[test]
    fn outbound_queue_enforces_byte_cap() {
        let mut cmd = Command::new("/bin/sh");
        // Child sleeps without reading stdin so outbound frames stay queued.
        cmd.args(["-c", "sleep 5"]);
        let mut conn = Connection::spawn(cmd).unwrap();
        let big = "x".repeat(OUTBOUND_QUEUE_MAX_BYTES + 16);
        let err = conn
            .notify("big", serde_json::json!({ "blob": big }))
            .unwrap_err();
        assert!(matches!(err, RpcTransportError::QueueFull));
        assert_eq!(conn.queued_out_bytes.load(Ordering::Acquire), 0);
        let _ = conn.shutdown(Duration::from_millis(100));
    }

    #[test]
    fn stderr_is_not_retained_or_forwarded_verbatim() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "echo 'Bearer super-secret-stderr-token' >&2"]);
        let mut conn = Connection::spawn(cmd).unwrap();
        let q = conn.incoming().unwrap();
        let closed = q.recv_timeout(Duration::from_secs(5)).unwrap();
        match closed {
            Incoming::Closed { stderr, .. } => {
                assert!(!stderr.is_empty());
                for line in &stderr {
                    assert!(!line.contains("super-secret-stderr-token"));
                    assert!(!line.contains("Bearer"));
                    assert!(line.contains("stderr suppressed"));
                }
            }
            other => panic!("expected Closed, got {other:?}"),
        }
        let _ = conn.shutdown(Duration::from_millis(100));
    }

    #[test]
    fn oversized_stdout_line_surfaces_transport_failure() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5"]);
        let mut conn = Connection::spawn(cmd).unwrap();
        let shared = Arc::clone(&conn.shared);
        let q = conn.incoming().unwrap();
        // Run reader_loop_with_limit directly against an oversized frame while the
        // child stays alive so the real reader cannot overwrite `closed_event`.
        let fake_stdout = Cursor::new(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"this line is definitely longer than 32 bytes\"}\n".to_vec());
        reader_loop_with_limit(fake_stdout, Arc::clone(&q), Arc::clone(&shared), 32);
        match q.try_recv().unwrap() {
            Incoming::Closed { stderr, .. } => {
                assert!(
                    stderr.iter().any(|l| l.contains("exceeded 32 bytes")),
                    "expected oversized-frame diagnostic, got {stderr:?}"
                );
            }
            other => panic!("expected Closed, got {other:?}"),
        }
        let _ = conn.shutdown(Duration::from_millis(100));
    }

    #[test]
    fn classifies_request_notification_and_response() {
        let req = classify_incoming(serde_json::json!({
            "jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": {"a": 1}
        }))
        .unwrap();
        assert!(matches!(req, Incoming::Request { method, .. } if method == "session/request_permission"));

        let notif = classify_incoming(serde_json::json!({
            "jsonrpc": "2.0", "method": "session/update", "params": {"b": 2}
        }))
        .unwrap();
        assert!(matches!(notif, Incoming::Notification { method, .. } if method == "session/update"));

        let ok = classify_incoming(serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "result": {"ok": true}
        }))
        .unwrap();
        assert!(matches!(ok, Incoming::Response { id: 3, result: Ok(_) }));

        let err = classify_incoming(serde_json::json!({
            "jsonrpc": "2.0", "id": 4, "error": {"code": -32000, "message": "auth"}
        }))
        .unwrap();
        assert!(matches!(err, Incoming::Response { id: 4, result: Err(e) } if e.code == -32000));

        // Malformed replies must fail instead of reporting success.
        let missing = classify_incoming(serde_json::json!({
            "jsonrpc": "2.0", "id": 5
        }))
        .unwrap();
        assert!(matches!(missing, Incoming::Response { id: 5, result: Err(_) }));

        let both = classify_incoming(serde_json::json!({
            "jsonrpc": "2.0", "id": 6, "result": {}, "error": {"code": -1, "message": "x"}
        }))
        .unwrap();
        assert!(matches!(both, Incoming::Response { id: 6, result: Err(_) }));

        let both_null_err = classify_incoming(serde_json::json!({
            "jsonrpc": "2.0", "id": 60, "result": {}, "error": null
        }))
        .unwrap();
        assert!(matches!(both_null_err, Incoming::Response { id: 60, result: Err(_) }));

        let bad_err = classify_incoming(serde_json::json!({
            "jsonrpc": "2.0", "id": 7, "error": "raw secret error string"
        }))
        .unwrap();
        assert!(
            matches!(bad_err, Incoming::Response { id: 7, result: Err(e) } if !e.message.contains("raw secret"))
        );

        assert!(classify_incoming(serde_json::json!({
            "jsonrpc": "2.0", "id": 8, "method": 123
        }))
        .is_none());
        assert!(classify_incoming(serde_json::json!({
            "jsonrpc": "1.0", "id": 9, "result": {}
        }))
        .is_none());
    }

    #[test]
    fn oversized_stdout_without_newline_fails_fast_while_pipe_open() {
        struct WriteThenHold {
            data: Vec<u8>,
            sent: bool,
        }
        impl Read for WriteThenHold {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.sent {
                    self.sent = true;
                    let n = buf.len().min(self.data.len());
                    buf[..n].copy_from_slice(&self.data[..n]);
                    return Ok(n);
                }
                panic!("fail-fast reader must not block waiting for newline/EOF after overflow");
            }
        }
        impl BufRead for WriteThenHold {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if !self.sent {
                    self.sent = true;
                    return Ok(&self.data);
                }
                panic!("fail-fast reader must not call fill_buf again after overflow");
            }
            fn consume(&mut self, _amt: usize) {}
        }

        let mut reader = WriteThenHold {
            data: b"{\"result\":\"abcdefghijklmnopqrstuvwxyz0123456789\"}".to_vec(),
            sent: false,
        };
        let res = read_bounded_line_with_policy(&mut reader, 16, true).unwrap();
        assert!(matches!(res, LineRead::TooLong(n) if n > 16));
    }

    #[test]
    fn descendant_holding_stdout_open_does_not_leak_reader_on_close() {
        let mut cmd = Command::new("/bin/sh");
        // Spawn a detached sleep inheriting stdout/stderr, then exit leader immediately.
        cmd.args(["-c", "sleep 30 & exit 0"]);
        let mut conn = Connection::spawn(cmd).unwrap();
        let pgid = conn
            .shared
            .lock_child()
            .child
            .as_ref()
            .map(|c| c.id() as libc::pid_t);
        let q = conn.incoming().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(st) = conn.shared.lock_child().try_reap() {
                assert!(st.success());
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(q);
        let start = Instant::now();
        let _ = conn.shutdown(Duration::from_millis(200));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "close hung on descendant pipe holder: {:?}",
            start.elapsed()
        );
        assert!(conn.threads.lock().is_empty());
        if let Some(pgid) = pgid {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }

    #[test]
    fn broken_stdin_publishes_terminal_closed_while_stdout_stays_open() {
        let mut cmd = Command::new("/bin/sh");
        // Close stdin immediately (exec 0<&-) while keeping stdout open.
        cmd.args(["-c", "exec 0<&-; sleep 5"]);
        let mut conn = Connection::spawn(cmd).unwrap();
        let q = conn.incoming().unwrap();
        // Give the shell a moment to close stdin.
        std::thread::sleep(Duration::from_millis(100));
        let _ = conn.notify("session/prompt", serde_json::json!({ "text": "hello" }));
        // Even if the first write races with close, send a second notification if needed.
        let deadline = Instant::now() + Duration::from_secs(3);
        let closed = loop {
            if let Some(ev) = q.recv_timeout(Duration::from_millis(50))
                && matches!(ev, Incoming::Closed { .. })
            {
                break ev;
            }
            assert!(
                Instant::now() < deadline,
                "expected Incoming::Closed after stdin broke"
            );
            let _ = conn.notify("ping", serde_json::json!({}));
        };
        match closed {
            Incoming::Closed { stderr, .. } => {
                assert!(
                    stderr.iter().any(|l| l.contains("stdin write failed")),
                    "expected stdin write diagnostic, got {stderr:?}"
                );
            }
            other => panic!("expected Closed, got {other:?}"),
        }
        let _ = conn.shutdown(Duration::from_millis(100));
    }

    #[test]
    fn broken_stdin_stops_reader_even_with_busy_stdout() {
        let mut cmd = Command::new("/bin/sh");
        // Close stdin immediately, then flood stdout continuously with JSON lines so
        // nonblocking read() never observes WouldBlock.
        cmd.args([
            "-c",
            "exec 0<&-; while printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionUpdate\":\"heartbeat\"}}'; do :; done",
        ]);
        let mut conn = Connection::spawn(cmd).unwrap();
        let q = conn.incoming().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let _ = conn.notify("ping", serde_json::json!({}));
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut last_ping = Instant::now();
        let closed = loop {
            assert!(
                Instant::now() < deadline,
                "expected Incoming::Closed promptly even while stdout is busy"
            );
            if last_ping.elapsed() >= Duration::from_millis(50) {
                let _ = conn.notify("ping", serde_json::json!({}));
                last_ping = Instant::now();
            }
            if let Some(ev) = q.recv_timeout(Duration::from_millis(5)) {
                if matches!(ev, Incoming::Closed { .. }) {
                    break ev;
                }
                continue;
            }
        };
        match closed {
            Incoming::Closed { stderr, .. } => {
                assert!(
                    stderr.iter().any(|l| l.contains("stdin write failed")),
                    "expected stdin write diagnostic, got {stderr:?}"
                );
            }
            other => panic!("expected Closed, got {other:?}"),
        }
        let _ = conn.shutdown(Duration::from_millis(100));
    }

    #[test]
    fn wake_pipe_sets_cloexec_and_nonblocking() {
        let wp = WakePipe::new().unwrap();
        for fd in [wp.read_end.as_raw_fd(), wp.write_end.as_raw_fd()] {
            let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(fd_flags >= 0);
            assert_ne!(fd_flags & libc::FD_CLOEXEC, 0, "expected FD_CLOEXEC");
            let fl_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            assert!(fl_flags >= 0);
            assert_ne!(fl_flags & libc::O_NONBLOCK, 0, "expected O_NONBLOCK");
        }
        wp.wake();
        wp.drain();
    }
}
