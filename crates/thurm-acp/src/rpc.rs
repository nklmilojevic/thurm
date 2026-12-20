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
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::traffic::{Direction, TrafficMessage, TrafficRecorder};

/// Maximum byte length accepted for a single stdout JSON-RPC line (16 MiB).
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of stderr lines retained for exit diagnostics.
const STDERR_LINES: usize = 40;

/// Maximum byte length retained per stderr line.
const MAX_STDERR_LINE_BYTES: usize = 4096;

/// Outbound writer queue bound so a stalled agent cannot cause unbounded memory growth.
const OUTBOUND_QUEUE_CAP: usize = 1024;

/// Graceful exit window after closing stdin before signaling the child.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// Time between SIGTERM and SIGKILL during shutdown.
const KILL_GRACE: Duration = Duration::from_secs(1);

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
pub fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<LineRead> {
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

/// Errors produced when spawning or communicating with an ACP subprocess.
#[derive(Debug)]
pub enum RpcTransportError {
    Spawn { program: String, source: io::Error },
    Thread(io::Error),
    MissingPipes,
    Disconnected,
    QueueFull,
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

struct Shared {
    child: StdMutex<ChildOwner>,
    reaped_cv: Condvar,
    stderr: Mutex<VecDeque<String>>,
    traffic: TrafficRecorder,
    closed: AtomicBool,
}

impl Shared {
    fn lock_child(&self) -> std::sync::MutexGuard<'_, ChildOwner> {
        match self.child.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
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
    out_tx: Mutex<Option<Sender<Vec<u8>>>>,
    stop_tx: Mutex<Option<Sender<()>>>,
    next_id: AtomicU64,
    shared: Arc<Shared>,
    incoming_rx: Mutex<Option<Receiver<Incoming>>>,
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

        let shared = Arc::new(Shared {
            child: StdMutex::new(ChildOwner {
                child: Some(child),
                own_pgid: true,
                status: None,
                reaped: false,
            }),
            reaped_cv: Condvar::new(),
            stderr: Mutex::new(VecDeque::with_capacity(STDERR_LINES)),
            traffic: TrafficRecorder::new(),
            closed: AtomicBool::new(false),
        });

        let (out_tx, out_rx) = bounded::<Vec<u8>>(OUTBOUND_QUEUE_CAP);
        let (in_tx, in_rx) = bounded::<Incoming>(OUTBOUND_QUEUE_CAP);
        let (stop_tx, stop_rx) = bounded::<()>(1);

        let mut handles: Vec<JoinHandle<()>> = Vec::with_capacity(3);
        let cleanup_on_err = |out_tx: Sender<Vec<u8>>,
                              stop_tx: Sender<()>,
                              in_rx: Receiver<Incoming>,
                              shared: &Arc<Shared>,
                              handles: Vec<JoinHandle<()>>,
                              err: io::Error| {
            drop(out_tx);
            drop(stop_tx);
            drop(in_rx);
            shared.force_reap();
            for handle in handles {
                let _ = handle.join();
            }
            RpcTransportError::Thread(err)
        };

        let writer_handle = {
            let s = Arc::clone(&shared);
            match std::thread::Builder::new()
                .name("acp-writer".into())
                .spawn(move || writer_loop(stdin, out_rx, s))
            {
                Ok(h) => h,
                Err(err) => {
                    return Err(cleanup_on_err(out_tx, stop_tx, in_rx, &shared, handles, err));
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
                    return Err(cleanup_on_err(out_tx, stop_tx, in_rx, &shared, handles, err));
                }
            }
        };
        handles.push(stderr_handle);

        let reader_handle = {
            let s = Arc::clone(&shared);
            match std::thread::Builder::new()
                .name("acp-reader".into())
                .spawn(move || reader_loop(stdout, in_tx, stop_rx, s))
            {
                Ok(h) => h,
                Err(err) => {
                    return Err(cleanup_on_err(out_tx, stop_tx, in_rx, &shared, handles, err));
                }
            }
        };
        handles.push(reader_handle);

        Ok(Self {
            out_tx: Mutex::new(Some(out_tx)),
            stop_tx: Mutex::new(Some(stop_tx)),
            next_id: AtomicU64::new(1),
            shared,
            incoming_rx: Mutex::new(Some(in_rx)),
            threads: Mutex::new(handles),
        })
    }

    /// Cloned receiver for decoded incoming JSON-RPC messages and `Incoming::Closed`.
    /// Returns `None` after shutdown/close.
    pub fn incoming(&self) -> Option<Receiver<Incoming>> {
        self.incoming_rx.lock().clone()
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
        let guard = self.out_tx.lock();
        let tx = guard.as_ref().ok_or(RpcTransportError::Disconnected)?;
        let mut line = serde_json::to_vec(&value).map_err(RpcTransportError::Serialize)?;
        self.shared
            .traffic
            .record_value(Direction::Out, line.len(), value);
        line.push(b'\n');
        tx.try_send(line).map_err(|err| match err {
            crossbeam_channel::TrySendError::Full(_) => RpcTransportError::QueueFull,
            crossbeam_channel::TrySendError::Disconnected(_) => RpcTransportError::Disconnected,
        })
    }

    /// Return redacted traffic messages recorded after `since_seq`.
    pub fn traffic_since(&self, since_seq: u64) -> Vec<TrafficMessage> {
        self.shared.traffic.since(since_seq)
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Close stdin, signal reader teardown, drop `incoming_rx`, and terminate/reap the child.
    /// Safe to invoke through `&self` (e.g. from `Arc<AcpClient>`) and idempotent.
    pub fn close(&self, grace: Duration) -> Option<ExitStatus> {
        self.out_tx.lock().take();
        // Drop stop_tx and incoming_rx before joining reader_handle so a full incoming buffer
        // can never deadlock teardown.
        self.stop_tx.lock().take();
        self.incoming_rx.lock().take();
        self.shared.closed.store(true, Ordering::Release);

        let status = if let Some(st) = self.shared.wait_bounded(grace) {
            Some(st)
        } else {
            self.shared.lock_child().signal_group(libc::SIGTERM);
            self.shared
                .wait_bounded(KILL_GRACE)
                .or_else(|| self.shared.force_reap())
        };
        let handles = std::mem::take(&mut *self.threads.lock());
        for handle in handles {
            let _ = handle.join();
        }
        status
    }

    /// Close stdin and gracefully terminate/reap the agent subprocess.
    pub fn shutdown(&mut self, grace: Duration) -> Option<ExitStatus> {
        self.close(grace)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.close(Duration::from_millis(250));
    }
}

fn writer_loop(mut stdin: impl Write, rx: Receiver<Vec<u8>>, shared: Arc<Shared>) {
    while let Ok(line) = rx.recv() {
        if let Err(err) = stdin.write_all(&line).and_then(|()| stdin.flush()) {
            log::debug!("acp writer stopped: {err}");
            break;
        }
    }
    drop(stdin);
    shared.closed.store(true, Ordering::Release);
}

fn stderr_loop(stderr: impl std::io::Read, shared: Arc<Shared>) {
    let mut reader = BufReader::new(stderr);
    loop {
        match read_bounded_line(&mut reader, MAX_STDERR_LINE_BYTES) {
            Ok(LineRead::Eof) | Err(_) => break,
            Ok(LineRead::Line(bytes)) => {
                let line = String::from_utf8_lossy(&bytes).into_owned();
                let mut buf = shared.stderr.lock();
                if buf.len() >= STDERR_LINES {
                    buf.pop_front();
                }
                buf.push_back(line);
            }
            Ok(LineRead::TooLong(n)) => {
                let mut buf = shared.stderr.lock();
                if buf.len() >= STDERR_LINES {
                    buf.pop_front();
                }
                buf.push_back(format!("[stderr line truncated: {n} bytes]"));
            }
        }
    }
}

fn reader_loop(
    stdout: impl std::io::Read,
    tx: Sender<Incoming>,
    stop_rx: Receiver<()>,
    shared: Arc<Shared>,
) {
    let send_or_stop = |msg: Incoming| -> bool {
        crossbeam_channel::select! {
            send(tx, msg) -> res => res.is_ok(),
            recv(stop_rx) -> _ => false,
        }
    };
    let mut reader = BufReader::new(stdout);
    loop {
        if shared.closed.load(Ordering::Acquire) {
            break;
        }
        match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
            Ok(LineRead::Eof) => break,
            Ok(LineRead::TooLong(n)) => {
                log::warn!("acp stdout line exceeded {MAX_LINE_BYTES} bytes ({n} bytes); dropped");
                shared.traffic.record_note(
                    Direction::In,
                    n,
                    format!("[dropped oversized line: {n} bytes]"),
                );
            }
            Ok(LineRead::Line(bytes)) => {
                if bytes.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                let Ok(text) = std::str::from_utf8(&bytes) else {
                    shared
                        .traffic
                        .record_raw_line(Direction::In, &String::from_utf8_lossy(&bytes));
                    continue;
                };
                match serde_json::from_str::<Value>(text) {
                    Ok(val) => {
                        shared.traffic.record_value(Direction::In, bytes.len(), val.clone());
                        if let Some(msg) = classify_incoming(val)
                            && !send_or_stop(msg)
                        {
                            break;
                        }
                    }
                    Err(_) => {
                        shared.traffic.record_raw_line(Direction::In, text);
                    }
                }
            }
            Err(err) => {
                log::debug!("acp reader error: {err}");
                break;
            }
        }
    }

    shared.closed.store(true, Ordering::Release);
    let status = shared
        .wait_bounded(SHUTDOWN_GRACE)
        .or_else(|| shared.force_reap());
    let stderr = shared.stderr.lock().iter().cloned().collect();
    let _ = send_or_stop(Incoming::Closed { status, stderr });
}

fn classify_incoming(val: Value) -> Option<Incoming> {
    let obj = val.as_object()?;
    let method = obj.get("method").and_then(Value::as_str);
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
            if let Some(err_val) = obj.get("error").filter(|e| !e.is_null()) {
                let err = serde_json::from_value::<RpcError>(err_val.clone()).unwrap_or_else(|_| {
                    RpcError::new(RpcError::INTERNAL, err_val.to_string())
                });
                Some(Incoming::Response {
                    id: id_num,
                    result: Err(err),
                })
            } else {
                Some(Incoming::Response {
                    id: id_num,
                    result: Ok(obj.get("result").cloned().unwrap_or(Value::Null)),
                })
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
        // Emit well over OUTBOUND_QUEUE_CAP (1024) JSON notifications without reading stdin.
        cmd.args([
            "-c",
            "i=0; while [ $i -lt 2500 ]; do printf '{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"i\":%d}}\\n' $i; i=$((i+1)); done; sleep 10",
        ]);
        let mut conn = Connection::spawn(cmd).unwrap();
        // Wait briefly so the 1024-item incoming buffer fills and blocks reader_loop.
        std::thread::sleep(Duration::from_millis(250));
        let start = Instant::now();
        let _ = conn.shutdown(Duration::from_millis(200));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "shutdown took too long: {:?}",
            start.elapsed()
        );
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
    }
}
