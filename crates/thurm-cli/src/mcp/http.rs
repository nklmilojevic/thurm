//! Loopback-only, fail-closed Streamable-HTTP/1.1 transport for `thurm mcp --http`.
//!
//! Security & framing invariants:
//! - Loopback bind only (`127.0.0.0/8` or `::1`).
//! - Per-launch 256-bit CSPRNG bearer token (`/dev/urandom`), never passed via `argv`,
//!   written with `O_NOFOLLOW | O_CREAT | O_WRONLY | O_NONBLOCK | O_CLOEXEC`, `fstat` regular-file
//!   check, `fchmod(0o600)`, `ftruncate(0)`, and `sync_all` when `--token-file` is used.
//! - Security check order on every request:
//!   `Origin -> Host -> Bearer Auth -> Method/Path -> Framing/Headers -> Session -> Body`.
//! - Bounded headers (`16 KiB`, `64` headers), bounded body (`2 MiB`), zero `Transfer-Encoding`,
//!   duplicate security/framing headers rejected, `30 s` total per-request wall-clock deadline,
//!   `Connection: close` on every response, bounded concurrent connections (`32`) via fallible
//!   `std::thread::Builder::spawn`, and bounded `Mcp-Session-Id` table (`16` sessions).

use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use thurm_client::Client;

use super::protocol::{McpSessionState, handle_jsonrpc_message};
use super::scope::AuthorizedScope;

pub(crate) const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
pub(crate) const MAX_HTTP_HEADERS: usize = 64;
pub(crate) const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_HTTP_CONNECTIONS: usize = 32;
pub(crate) const MAX_HTTP_SESSIONS: usize = 16;
pub(crate) const DEFAULT_REQUEST_DEADLINE: Duration = Duration::from_secs(30);
const BUSY_WRITE_TIMEOUT: Duration = Duration::from_millis(500);

/// Runs the Streamable-HTTP/1.1 MCP server on `addr` (must be loopback).
pub(crate) fn serve_http(
    client: Arc<Client>,
    scope: Arc<AuthorizedScope>,
    addr: SocketAddr,
    token_file: Option<&Path>,
) -> crate::R {
    if !addr.ip().is_loopback() {
        return Err(format!(
            "--http address {addr} must be a loopback IP (127.0.0.0/8 or ::1)"
        )
        .into());
    }

    let token = generate_hex_token::<32>()?;
    let listener = TcpListener::bind(addr)?;
    let bound_addr = listener.local_addr()?;

    if let Some(path) = token_file {
        write_token_file_private(path, &token)?;
        eprintln!("THURM_MCP_URL=http://{bound_addr}/mcp");
        eprintln!("THURM_MCP_TOKEN_FILE={}", path.display());
    } else {
        eprintln!("THURM_MCP_URL=http://{bound_addr}/mcp");
        eprintln!("THURM_MCP_TOKEN={token}");
    }

    let state = Arc::new(HttpServerState {
        client,
        scope,
        token,
        sessions: Mutex::new(SessionTable::new(MAX_HTTP_SESSIONS)),
        active_connections: AtomicUsize::new(0),
        request_deadline: DEFAULT_REQUEST_DEADLINE,
    });

    accept_loop(listener, state, None)?;
    Ok(ExitCode::SUCCESS)
}

struct HttpServerState {
    client: Arc<Client>,
    scope: Arc<AuthorizedScope>,
    token: String,
    sessions: Mutex<SessionTable>,
    active_connections: AtomicUsize,
    request_deadline: Duration,
}

struct ConnectionGuard {
    counter: Arc<HttpServerState>,
}

impl ConnectionGuard {
    fn try_acquire(state: Arc<HttpServerState>) -> Option<Self> {
        let mut cur = state.active_connections.load(Ordering::Acquire);
        loop {
            if cur >= MAX_HTTP_CONNECTIONS {
                return None;
            }
            match state.active_connections.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self { counter: state }),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.counter
            .active_connections
            .fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone)]
struct HttpSession {
    state: McpSessionState,
    last_used: Instant,
    created_seq: u64,
}

struct SessionTable {
    max_sessions: usize,
    next_seq: u64,
    sessions: HashMap<String, HttpSession>,
}

impl SessionTable {
    fn new(max_sessions: usize) -> Self {
        Self {
            max_sessions,
            next_seq: 0,
            sessions: HashMap::new(),
        }
    }

    fn insert(&mut self, sid: String, state: McpSessionState) {
        if self.sessions.len() >= self.max_sessions
            && !self.sessions.contains_key(&sid)
            && let Some(evict_key) = self
                .sessions
                .iter()
                .min_by_key(|(_, entry)| (entry.last_used, entry.created_seq))
                .map(|(k, _)| k.clone())
        {
            self.sessions.remove(&evict_key);
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.sessions.insert(
            sid,
            HttpSession {
                state,
                last_used: Instant::now(),
                created_seq: seq,
            },
        );
    }

    fn get_and_touch(&mut self, sid: &str) -> Option<McpSessionState> {
        let entry = self.sessions.get_mut(sid)?;
        entry.last_used = Instant::now();
        Some(entry.state.clone())
    }

    fn update_if_present(&mut self, sid: &str, state: McpSessionState) {
        if let Some(entry) = self.sessions.get_mut(sid) {
            entry.state = state;
            entry.last_used = Instant::now();
        }
    }

    fn remove(&mut self, sid: &str) -> bool {
        self.sessions.remove(sid).is_some()
    }
}

fn accept_loop(
    listener: TcpListener,
    state: Arc<HttpServerState>,
    shutdown: Option<Arc<AtomicBool>>,
) -> std::io::Result<()> {
    if shutdown.is_some() {
        listener.set_nonblocking(true)?;
    }

    loop {
        if shutdown
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            return Ok(());
        }

        match listener.accept() {
            Ok((mut stream, _peer)) => {
                if shutdown.is_some() {
                    // Accepted socket inherits nonblocking on some platforms; reset to blocking.
                    let _ = stream.set_nonblocking(false);
                }

                let Some(guard) = ConnectionGuard::try_acquire(Arc::clone(&state)) else {
                    send_busy_503(&mut stream);
                    continue;
                };

                let st = Arc::clone(&state);
                let spawn_res = std::thread::Builder::new()
                    .name("thurm-mcp-http".to_owned())
                    .spawn(move || {
                        let _guard = guard;
                        handle_connection(stream, &st);
                    });

                if let Err(err) = spawn_res {
                    eprintln!("thurm mcp: failed to spawn HTTP worker thread: {err}");
                    // Failed spawn drops the closure, releasing `ConnectionGuard` and closing the
                    // socket without a response.
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn send_busy_503(stream: &mut TcpStream) {
    let _ = stream.set_write_timeout(Some(BUSY_WRITE_TIMEOUT));
    // Briefly wait for any already-in-flight request bytes (e.g. client `write_all` racing with
    // `accept`) and drain them before closing, so closing the socket does not emit a TCP RST
    // that masks the 503 response on the client.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
    let mut drain = [0u8; 1024];
    let _ = stream.read(&mut drain);
    let _ = stream.set_nonblocking(true);
    for _ in 0..16 {
        match stream.read(&mut drain) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    let _ = stream.set_nonblocking(false);
    let _ = write_http_response(
        stream,
        "503 Service Unavailable",
        &[("Content-Type", "text/plain; charset=utf-8")],
        b"too many concurrent connections\n",
    );
}

fn handle_connection(mut stream: TcpStream, state: &HttpServerState) {
    let deadline = Instant::now() + state.request_deadline;

    let (req_head, body_prefix) = match read_http_head(&mut stream, deadline) {
        Ok(parsed) => parsed,
        Err(HeadReadError::EmptyEof) => return,
        Err(HeadReadError::Timeout) => {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "408 Request Timeout",
                "request deadline exceeded\n",
            );
            return;
        }
        Err(HeadReadError::HeadersTooLarge) => {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "431 Request Header Fields Too Large",
                "request headers exceed limit\n",
            );
            return;
        }
        Err(HeadReadError::BadRequest(msg)) => {
            let _ = send_text_error(&mut stream, deadline, "400 Bad Request", msg);
            return;
        }
    };

    // Security check order:
    // Origin -> Host -> Bearer Auth -> Method/Path -> Framing/Headers -> Session -> Body.

    // 1. Origin: reject ANY Origin header (empty, non-empty, or duplicate) with 403 Forbidden.
    if req_head
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("origin"))
    {
        let _ = send_text_error(
            &mut stream,
            deadline,
            "403 Forbidden",
            "Origin header is not permitted\n",
        );
        return;
    }

    // 2. Host: require a single loopback Host header.
    let host_headers: Vec<&str> = req_head
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("host"))
        .map(|(_, val)| val.as_str())
        .collect();
    match host_headers.as_slice() {
        [] => {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "400 Bad Request",
                "missing Host header\n",
            );
            return;
        }
        [host] => {
            if !is_valid_loopback_host(host) {
                let _ = send_text_error(
                    &mut stream,
                    deadline,
                    "403 Forbidden",
                    "Host must be a loopback address\n",
                );
                return;
            }
        }
        _ => {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "400 Bad Request",
                "duplicate Host header\n",
            );
            return;
        }
    }

    // 3. Bearer Auth: single Authorization: Bearer <token>, checked in constant time.
    let auth_headers: Vec<&str> = req_head
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, val)| val.as_str())
        .collect();
    if auth_headers.len() != 1 || !verify_bearer_header(auth_headers[0], &state.token) {
        let _ = send_unauthorized(&mut stream, deadline);
        return;
    }

    // 4. Method / Path check.
    if req_head.target.contains('#') {
        let _ = send_text_error(
            &mut stream,
            deadline,
            "400 Bad Request",
            "request target must not contain fragment\n",
        );
        return;
    }
    let path = req_head
        .target
        .split('?')
        .next()
        .unwrap_or(req_head.target.as_str());
    if path != "/mcp" {
        let _ = send_text_error(&mut stream, deadline, "404 Not Found", "not found\n");
        return;
    }

    match req_head.method.as_str() {
        "GET" => {
            let _ = send_method_not_allowed(&mut stream, deadline);
            return;
        }
        "POST" | "DELETE" => {}
        _ => {
            let _ = send_method_not_allowed(&mut stream, deadline);
            return;
        }
    }

    // 5. Framing & single-header checks.
    if req_head
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"))
    {
        let _ = send_text_error(
            &mut stream,
            deadline,
            "501 Not Implemented",
            "Transfer-Encoding is not supported\n",
        );
        return;
    }

    let content_lengths: Vec<&str> = req_head
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, val)| val.as_str())
        .collect();
    let content_length = match content_lengths.as_slice() {
        [] => None,
        [raw] => match parse_strict_content_length(raw) {
            Some(n) => Some(n),
            None => {
                let _ = send_text_error(
                    &mut stream,
                    deadline,
                    "400 Bad Request",
                    "invalid Content-Length header\n",
                );
                return;
            }
        },
        _ => {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "400 Bad Request",
                "duplicate Content-Length header\n",
            );
            return;
        }
    };

    let session_headers: Vec<&str> = req_head
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("mcp-session-id"))
        .map(|(_, val)| val.as_str())
        .collect();
    let session_id = match session_headers.as_slice() {
        [] => None,
        [sid] if !sid.is_empty() => Some((*sid).to_owned()),
        [_] => {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "400 Bad Request",
                "empty Mcp-Session-Id header\n",
            );
            return;
        }
        _ => {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "400 Bad Request",
                "duplicate Mcp-Session-Id header\n",
            );
            return;
        }
    };

    if req_head.method == "DELETE" {
        if content_length.is_some_and(|n| n > 0) {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "400 Bad Request",
                "DELETE must not include a body\n",
            );
            return;
        }
        let Some(sid) = session_id else {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "400 Bad Request",
                "missing Mcp-Session-Id header\n",
            );
            return;
        };
        let removed = {
            let mut guard = state
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.remove(&sid)
        };
        if removed {
            set_write_deadline(&mut stream, deadline);
            let _ = write_http_response(&mut stream, "204 No Content", &[], b"");
        } else {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "404 Not Found",
                "unknown or terminated session\n",
            );
        }
        return;
    }

    // POST /mcp framing checks: Content-Length required, <= 2 MiB, Content-Type application/json.
    let Some(content_length) = content_length else {
        let _ = send_text_error(
            &mut stream,
            deadline,
            "411 Length Required",
            "Content-Length header is required\n",
        );
        return;
    };
    if content_length > MAX_HTTP_BODY_BYTES {
        let _ = send_text_error(
            &mut stream,
            deadline,
            "413 Payload Too Large",
            "request body exceeds 2 MiB limit\n",
        );
        return;
    }

    let content_types: Vec<&str> = req_head
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, val)| val.as_str())
        .collect();
    match content_types.as_slice() {
        [ct] if is_application_json(ct) => {}
        [_, ..] if content_types.len() > 1 => {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "400 Bad Request",
                "duplicate Content-Type header\n",
            );
            return;
        }
        _ => {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "415 Unsupported Media Type",
                "Content-Type must be application/json\n",
            );
            return;
        }
    }

    // 6. Session validation when Mcp-Session-Id is provided.
    let existing_session = if let Some(ref sid) = session_id {
        let maybe_session = {
            let mut guard = state
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.get_and_touch(sid)
        };
        let Some(sess) = maybe_session else {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "404 Not Found",
                "unknown or terminated session\n",
            );
            return;
        };
        Some(sess)
    } else {
        None
    };

    // 7. Bounded Body Read (with remaining wall-clock deadline).
    let body_bytes = match read_exact_body(&mut stream, body_prefix, content_length, deadline) {
        Ok(b) => b,
        Err(BodyReadError::Timeout) => {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "408 Request Timeout",
                "request deadline exceeded\n",
            );
            return;
        }
        Err(BodyReadError::UnexpectedEof) => {
            let _ = send_text_error(
                &mut stream,
                deadline,
                "400 Bad Request",
                "unexpected EOF while reading body\n",
            );
            return;
        }
    };

    let Ok(body_str) = std::str::from_utf8(&body_bytes) else {
        let _ = send_text_error(
            &mut stream,
            deadline,
            "400 Bad Request",
            "request body must be valid UTF-8\n",
        );
        return;
    };

    match (session_id, existing_session) {
        (Some(sid), Some(mut sess)) => {
            let resp_opt =
                handle_jsonrpc_message(body_str, &mut sess, &state.client, &state.scope);
            {
                let mut guard = state
                    .sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.update_if_present(&sid, sess);
            }
            match resp_opt {
                None => {
                    set_write_deadline(&mut stream, deadline);
                    let _ = write_http_response(
                        &mut stream,
                        "202 Accepted",
                        &[("Content-Length", "0")],
                        b"",
                    );
                }
                Some(resp) => send_json_response(&mut stream, deadline, &resp, None),
            }
        }
        (None, None) => {
            // Only a valid `initialize` request (with an `id`) may omit `Mcp-Session-Id`.
            let Ok(parsed) = serde_json::from_str::<Value>(body_str) else {
                let _ = send_text_error(
                    &mut stream,
                    deadline,
                    "400 Bad Request",
                    "missing Mcp-Session-Id header\n",
                );
                return;
            };
            let is_init_request = parsed.as_object().is_some_and(|obj| {
                obj.get("method").and_then(Value::as_str) == Some("initialize")
                    && obj.get("id").is_some()
            });
            if !is_init_request {
                let _ = send_text_error(
                    &mut stream,
                    deadline,
                    "400 Bad Request",
                    "missing Mcp-Session-Id header\n",
                );
                return;
            }

            let mut new_sess = McpSessionState::default();
            let Some(resp) =
                handle_jsonrpc_message(body_str, &mut new_sess, &state.client, &state.scope)
            else {
                let _ = send_text_error(
                    &mut stream,
                    deadline,
                    "400 Bad Request",
                    "initialize must be a JSON-RPC request with id\n",
                );
                return;
            };

            if resp.get("error").is_some() || !new_sess.initialized {
                send_json_response(&mut stream, deadline, &resp, None);
                return;
            }

            let new_sid = match generate_hex_token::<16>() {
                Ok(id) => id,
                Err(e) => {
                    let _ = send_text_error(
                        &mut stream,
                        deadline,
                        "500 Internal Server Error",
                        &format!("failed to generate session id: {e}\n"),
                    );
                    return;
                }
            };
            {
                let mut guard = state
                    .sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.insert(new_sid.clone(), new_sess);
            }
            send_json_response(&mut stream, deadline, &resp, Some(&new_sid));
        }
        _ => unreachable!(),
    }
}

struct ParsedHttpHead {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

enum HeadReadError {
    EmptyEof,
    Timeout,
    HeadersTooLarge,
    BadRequest(&'static str),
}

fn read_http_head(
    stream: &mut TcpStream,
    deadline: Instant,
) -> Result<(ParsedHttpHead, Vec<u8>), HeadReadError> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    let mut scanned_up_to = 0usize;

    let header_end = loop {
        let search_start = scanned_up_to.saturating_sub(3);
        if let Some(rel) = buf[search_start..].windows(4).position(|w| w == b"\r\n\r\n") {
            let end = search_start + rel;
            if end > MAX_HTTP_HEADER_BYTES {
                return Err(HeadReadError::HeadersTooLarge);
            }
            break end;
        }
        scanned_up_to = buf.len();
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err(HeadReadError::HeadersTooLarge);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(HeadReadError::Timeout);
        }
        let _ = stream.set_read_timeout(Some(remaining));

        match stream.read(&mut tmp) {
            Ok(0) => {
                if buf.is_empty() {
                    return Err(HeadReadError::EmptyEof);
                }
                return Err(HeadReadError::BadRequest("incomplete HTTP headers\n"));
            }
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(HeadReadError::Timeout);
            }
            Err(_) => {
                return Err(HeadReadError::BadRequest("failed to read HTTP request\n"));
            }
        }
    };

    let head_bytes = &buf[..header_end];
    let body_prefix = buf[header_end + 4..].to_vec();

    let head_str = std::str::from_utf8(head_bytes)
        .map_err(|_| HeadReadError::BadRequest("HTTP headers must be UTF-8\n"))?;

    let mut lines = head_str.split("\r\n");
    let req_line = lines
        .next()
        .ok_or(HeadReadError::BadRequest("missing HTTP request line\n"))?;
    if req_line.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(HeadReadError::BadRequest("invalid characters in request line\n"));
    }

    let mut parts = req_line.split(' ');
    let method = parts
        .next()
        .filter(|s| !s.is_empty() && is_http_token(s))
        .ok_or(HeadReadError::BadRequest("invalid HTTP method\n"))?;
    let target = parts
        .next()
        .filter(|s| s.starts_with('/') && !s.bytes().any(|b| b <= 0x20 || b == 0x7f))
        .ok_or(HeadReadError::BadRequest("invalid HTTP request target\n"))?;
    let version = parts
        .next()
        .ok_or(HeadReadError::BadRequest("missing HTTP version\n"))?;
    if parts.next().is_some() || !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(HeadReadError::BadRequest("unsupported HTTP version\n"));
    }

    let mut headers = Vec::new();
    for line in lines {
        if headers.len() >= MAX_HTTP_HEADERS {
            return Err(HeadReadError::HeadersTooLarge);
        }
        if line.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(HeadReadError::BadRequest("bare CR/LF/NUL in header\n"));
        }
        // Reject obs-fold (lines starting with SP or HTAB).
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(HeadReadError::BadRequest("obsolete header folding is rejected\n"));
        }
        let Some((name, raw_val)) = line.split_once(':') else {
            return Err(HeadReadError::BadRequest("malformed HTTP header line\n"));
        };
        if name.is_empty() || !is_http_token(name) {
            return Err(HeadReadError::BadRequest("invalid HTTP header name\n"));
        }
        let val = raw_val.trim_matches(|c| c == ' ' || c == '\t');
        if val.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
            return Err(HeadReadError::BadRequest("control char in header value\n"));
        }
        headers.push((name.to_owned(), val.to_owned()));
    }

    Ok((
        ParsedHttpHead {
            method: method.to_owned(),
            target: target.to_owned(),
            headers,
        },
        body_prefix,
    ))
}

enum BodyReadError {
    Timeout,
    UnexpectedEof,
}

fn read_exact_body(
    stream: &mut TcpStream,
    prefix: Vec<u8>,
    content_length: usize,
    deadline: Instant,
) -> Result<Vec<u8>, BodyReadError> {
    if content_length == 0 {
        return Ok(Vec::new());
    }
    if prefix.len() >= content_length {
        return Ok(prefix[..content_length].to_vec());
    }

    let mut body = Vec::with_capacity(content_length.min(64 * 1024));
    body.extend_from_slice(&prefix);
    let mut tmp = [0u8; 16 * 1024];

    while body.len() < content_length {
        let remaining_time = deadline.saturating_duration_since(Instant::now());
        if remaining_time.is_zero() {
            return Err(BodyReadError::Timeout);
        }
        let _ = stream.set_read_timeout(Some(remaining_time));

        let want = (content_length - body.len()).min(tmp.len());
        match stream.read(&mut tmp[..want]) {
            Ok(0) => return Err(BodyReadError::UnexpectedEof),
            Ok(n) => body.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(BodyReadError::Timeout);
            }
            Err(_) => return Err(BodyReadError::UnexpectedEof),
        }
    }

    Ok(body)
}

fn set_write_deadline(stream: &mut TcpStream, deadline: Instant) {
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(50));
    let _ = stream.set_write_timeout(Some(remaining));
}

fn send_text_error(
    stream: &mut TcpStream,
    deadline: Instant,
    status: &str,
    msg: &str,
) -> std::io::Result<()> {
    set_write_deadline(stream, deadline);
    write_http_response(
        stream,
        status,
        &[("Content-Type", "text/plain; charset=utf-8")],
        msg.as_bytes(),
    )
}

fn send_unauthorized(stream: &mut TcpStream, deadline: Instant) -> std::io::Result<()> {
    set_write_deadline(stream, deadline);
    write_http_response(
        stream,
        "401 Unauthorized",
        &[
            ("WWW-Authenticate", "Bearer"),
            ("Content-Type", "text/plain; charset=utf-8"),
        ],
        b"unauthorized\n",
    )
}

fn send_method_not_allowed(stream: &mut TcpStream, deadline: Instant) -> std::io::Result<()> {
    set_write_deadline(stream, deadline);
    write_http_response(
        stream,
        "405 Method Not Allowed",
        &[
            ("Allow", "POST, DELETE"),
            ("Content-Type", "text/plain; charset=utf-8"),
        ],
        b"method not allowed\n",
    )
}

fn send_json_response(
    stream: &mut TcpStream,
    deadline: Instant,
    value: &Value,
    session_id: Option<&str>,
) {
    let Ok(body) = serde_json::to_vec(value) else {
        let _ = send_text_error(
            stream,
            deadline,
            "500 Internal Server Error",
            "failed to serialize response\n",
        );
        return;
    };
    set_write_deadline(stream, deadline);
    if let Some(sid) = session_id {
        let _ = write_http_response(
            stream,
            "200 OK",
            &[
                ("Content-Type", "application/json"),
                ("Mcp-Session-Id", sid),
            ],
            &body,
        );
    } else {
        let _ = write_http_response(
            stream,
            "200 OK",
            &[("Content-Type", "application/json")],
            &body,
        );
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    let mut has_content_length = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    if !has_content_length && !status.starts_with("204") {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");

    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

fn is_http_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn parse_strict_content_length(raw: &str) -> Option<usize> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<usize>().ok()
}

fn is_application_json(raw: &str) -> bool {
    let media_type = raw.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

/// Validates a `Host` header against loopback targets only (`127.0.0.1[:port]`, `[::1][:port]`,
/// or case-insensitive `localhost[:port]` / `*.localhost[:port]`), rejecting `@` userinfo,
/// paths/whitespace, or invalid port suffixes.
pub(crate) fn is_valid_loopback_host(host: &str) -> bool {
    if host.is_empty()
        || host
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'@' | b'/' | b'?' | b'#' | b'\\'))
    {
        return false;
    }

    if let Some(after_open) = host.strip_prefix('[') {
        let Some((ip_str, rest)) = after_open.split_once(']') else {
            return false;
        };
        if !rest.is_empty() {
            let Some(port_str) = rest.strip_prefix(':') else {
                return false;
            };
            if !is_valid_port(port_str) {
                return false;
            }
        }
        return ip_str
            .parse::<Ipv6Addr>()
            .is_ok_and(|ip| ip.is_loopback());
    }

    let (name, port_opt) = match host.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (host, None),
    };
    if let Some(port_str) = port_opt
        && !is_valid_port(port_str)
    {
        return false;
    }
    if name.is_empty() {
        return false;
    }

    if let Ok(ip) = name.parse::<Ipv4Addr>() {
        return ip.is_loopback();
    }

    is_localhost_domain(name)
}

fn is_valid_port(port_str: &str) -> bool {
    !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
        && port_str.parse::<u16>().is_ok_and(|p| p > 0)
}

fn is_localhost_domain(name: &str) -> bool {
    let labels: Vec<&str> = name.split('.').collect();
    if labels.is_empty() {
        return false;
    }
    let Some(last) = labels.last() else {
        return false;
    };
    if !last.eq_ignore_ascii_case("localhost") {
        return false;
    }
    labels.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn verify_bearer_header(header_val: &str, expected_token: &str) -> bool {
    let Some(scheme_prefix) = header_val.get(..7) else {
        return false;
    };
    if !scheme_prefix.eq_ignore_ascii_case("bearer ") {
        return false;
    }
    let candidate = header_val[7..].trim_matches(|c| c == ' ' || c == '\t');
    constant_time_eq(candidate.as_bytes(), expected_token.as_bytes())
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (i, &yb) in b.iter().enumerate() {
        let xa = a.get(i).copied().unwrap_or(0);
        diff |= usize::from(xa ^ yb);
    }
    std::hint::black_box(diff) == 0
}

pub(crate) fn generate_hex_token<const N_BYTES: usize>() -> std::io::Result<String> {
    let mut bytes = [0u8; N_BYTES];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut out = String::with_capacity(N_BYTES * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

/// Writes `token` to `path` by traversing every directory component from `/` with
/// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` (normalizing only fixed macOS root aliases
/// `/tmp`, `/var`, `/etc` -> `/private/*`) and opening the final component with
/// `openat(..., O_NOFOLLOW | O_CREAT | O_WRONLY | O_NONBLOCK | O_CLOEXEC, 0o600)`, then verifying
/// `fstat` is a regular file, enforcing `0o600` via `fchmod`, truncating via `ftruncate`,
/// writing `token`, and flushing via `sync_all`.
pub(crate) fn write_token_file_private(path: &Path, token: &str) -> std::io::Result<()> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    #[cfg(target_os = "macos")]
    let abs = {
        let mut rewritten = abs;
        for (alias, real) in [
            ("/tmp", "/private/tmp"),
            ("/var", "/private/var"),
            ("/etc", "/private/etc"),
        ] {
            if let Ok(rest) = rewritten.strip_prefix(alias) {
                rewritten = Path::new(real).join(rest);
                break;
            }
        }
        rewritten
    };

    let mut parts: Vec<CString> = Vec::new();
    for comp in abs.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "token-file path must not contain '..'",
                ));
            }
            Component::Normal(seg) => {
                let c = CString::new(seg.as_bytes()).map_err(|_| {
                    std::io::Error::new(
                        ErrorKind::InvalidInput,
                        "token-file path contains interior NUL byte",
                    )
                })?;
                parts.push(c);
            }
            Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "unsupported token-file path prefix",
                ));
            }
        }
    }
    let Some((file_name, dir_parts)) = parts.split_last() else {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "token-file path must name a file",
        ));
    };

    let root_c = CString::new("/").expect("static root path");
    // SAFETY: `root_c` is static NUL-terminated `"/"`.
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `root_fd` is a newly opened descriptor owned exclusively here.
    let mut cur_dir = unsafe { OwnedFd::from_raw_fd(root_fd) };

    for seg in dir_parts {
        // SAFETY: `cur_dir` is a valid directory fd and `seg` is a single NUL-terminated component.
        let next_fd = unsafe {
            libc::openat(
                cur_dir.as_raw_fd(),
                seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOTDIR) && is_symlink_at(&cur_dir, seg) {
                return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
            }
            return Err(err);
        }
        // SAFETY: `next_fd` is a newly opened directory fd owned exclusively here.
        cur_dir = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }

    // SAFETY: `cur_dir` is a verified non-symlink directory fd; flags omit O_TRUNC so a
    // pre-existing non-regular file cannot be truncated before `fstat` validates S_ISREG.
    let raw_fd = unsafe {
        libc::openat(
            cur_dir.as_raw_fd(),
            file_name.as_ptr(),
            libc::O_NOFOLLOW | libc::O_CREAT | libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is a newly opened owned file descriptor.
    let owned_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    // SAFETY: `st` is zero-initialized and `fstat` operates on a valid open FD.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned_fd.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "token-file path is not a regular file",
        ));
    }

    if unsafe { libc::fchmod(owned_fd.as_raw_fd(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::ftruncate(owned_fd.as_raw_fd(), 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }

    let mut file = File::from(owned_fd);
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn is_symlink_at(dir_fd: &OwnedFd, seg: &CString) -> bool {
    // SAFETY: `st` is zero-initialized and `fstatat` checks `AT_SYMLINK_NOFOLLOW`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            seg.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        ) == 0
            && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use thurm_proto::layout::Workspace;
    use thurm_proto::{
        Envelope, Layout, LayoutNode, PaneInfo, PaneSize, Request, Response, ServerMessage,
        TabLayout, WindowLayout, codec,
    };

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("th-mcp-http-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_client_and_scope() -> (
        Arc<Client>,
        Arc<AuthorizedScope>,
        std::thread::JoinHandle<()>,
    ) {
        let layout = Layout {
            windows: vec![WindowLayout {
                tabs: vec![TabLayout {
                    title: None,
                    root: LayoutNode::local(1),
                    focused: 1,
                    zoomed: None,
                    handoff: None,
                    wall: None,
                    floating: Vec::new(),
                    floating_hidden: false,
                    pinned: false,
                    muted: false,
                    unread: false,
                    floating_browsers: Vec::new(),
                    focused_browser: None,
                    zoomed_browser: None,
                    floating_plugin_blocks: Vec::new(),
                    focused_plugin_block: None,
                    zoomed_plugin_block: None,
                    floating_order: Vec::new(),
                    focused_plugin_block_host: None,
                    zoomed_plugin_block_host: None,
                }],
                workspace: 1,
                ..Default::default()
            }],
            workspaces: vec![Workspace {
                id: 1,
                name: "alpha".into(),
                ..Default::default()
            }],
            quick: None,
        };
        let layout_json = serde_json::to_string(&layout).unwrap();
        let panes = vec![PaneInfo {
            id: 1,
            title: "p1".into(),
            alive: true,
            size: PaneSize::default(),
            ..Default::default()
        }];
        let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
        let srv = std::thread::spawn(move || {
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut server_sock) {
                let result = match env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: std::process::id(),
                        restored: false,
                        build: thurm_proto::BUILD.into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                    Request::ListPanes => Ok(Response::Panes(panes.clone())),
                    Request::PaneInfo { pane } => panes
                        .iter()
                        .find(|p| p.id == pane)
                        .cloned()
                        .map(Response::PaneInfo)
                        .ok_or_else(|| format!("no pane {pane}")),
                    Request::FocusHistory => Ok(Response::FocusHistory(Vec::new())),
                    Request::GetLayout => Ok(Response::Layout(Some(layout_json.clone()))),
                    other => Err(format!("unexpected request: {other:?}")),
                };
                if codec::write_message(
                    &mut server_sock,
                    &ServerMessage::Response { id: env.id, result },
                )
                .is_err()
                {
                    break;
                }
            }
        });
        let client =
            Client::from_stream(client_sock, "test-mcp-http", false, &[], |_| {}, || {}).unwrap();
        let scope = Arc::new(
            AuthorizedScope::resolve_from_parts(
                None,
                None,
                false,
                false,
                Some(1),
                HashSet::new(),
                Some(&layout),
                true,
            )
            .unwrap(),
        );
        (client, scope, srv)
    }

    struct HttpTestServer {
        addr: SocketAddr,
        token: String,
        state: Option<Arc<HttpServerState>>,
        shutdown: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
        client: Option<Arc<Client>>,
        daemon_join: Option<std::thread::JoinHandle<()>>,
    }

    impl HttpTestServer {
        fn start(deadline: Duration) -> Self {
            let (client, scope, daemon_join) = test_client_and_scope();
            let token = generate_hex_token::<32>().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));
            let state = Arc::new(HttpServerState {
                client: Arc::clone(&client),
                scope,
                token: token.clone(),
                sessions: Mutex::new(SessionTable::new(MAX_HTTP_SESSIONS)),
                active_connections: AtomicUsize::new(0),
                request_deadline: deadline,
            });
            let sh = Arc::clone(&shutdown);
            let st = Arc::clone(&state);
            let join = std::thread::spawn(move || {
                let _ = accept_loop(listener, st, Some(sh));
            });
            Self {
                addr,
                token,
                state: Some(state),
                shutdown,
                join: Some(join),
                client: Some(client),
                daemon_join: Some(daemon_join),
            }
        }

        fn state(&self) -> &HttpServerState {
            self.state.as_ref().unwrap()
        }
    }

    impl Drop for HttpTestServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Release);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
            drop(self.state.take());
            drop(self.client.take());
            if let Some(d) = self.daemon_join.take() {
                let _ = d.join();
            }
        }
    }

    fn send_raw_http(addr: SocketAddr, req: &[u8]) -> (u16, String, String) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(req).unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        let text = String::from_utf8(resp).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let status_line = head.lines().next().unwrap();
        let code: u16 = status_line.split(' ').nth(1).unwrap().parse().unwrap();
        (code, head.to_owned(), body.to_owned())
    }

    #[test]
    fn loopback_host_validation_rejects_dns_rebinding_and_userinfo() {
        for ok in [
            "127.0.0.1",
            "127.0.0.1:8080",
            "127.0.0.42:3000",
            "[::1]",
            "[::1]:9000",
            "localhost",
            "LOCALHOST:5173",
            "mcp.localhost",
            "a.b.LOCALHOST:1234",
        ] {
            assert!(is_valid_loopback_host(ok), "expected valid Host: {ok}");
        }

        for bad in [
            "",
            "evil.com",
            "evil.com:8080",
            "localhost.evil.com",
            ".localhost",
            "a..localhost",
            "-bad.localhost",
            "127.0.0.1@evil.com",
            "user@localhost",
            "127.0.0.1/mcp",
            "127.0.0.1:0",
            "127.0.0.1:99999",
            "127.0.0.1:",
            "[::1",
            "[::1]:0",
            "[::ffff:127.0.0.1]",
            "[fe80::1]",
            "localhost extra",
        ] {
            assert!(!is_valid_loopback_host(bad), "expected invalid Host: {bad}");
        }
    }

    #[test]
    fn token_file_refuses_symlinks_and_enforces_0600() {
        let dir = TestDir::new("token-file");
        let tok_path = dir.0.join("mcp.token");

        // Pre-existing 0o644 file is tightened to 0o600 and overwritten.
        std::fs::write(&tok_path, "stale-content-longer-than-token").unwrap();
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let token = generate_hex_token::<32>().unwrap();
        assert_eq!(token.len(), 64);
        write_token_file_private(&tok_path, &token).unwrap();

        let meta = std::fs::symlink_metadata(&tok_path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&tok_path).unwrap(), token);

        // Symlink target is refused via O_NOFOLLOW.
        let victim = dir.0.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let link = dir.0.join("link.token");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let err = write_token_file_private(&link, &token).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");

        // Intermediate parent directory symlink (`dir_symlink/tok`) is also refused.
        let victim_dir = dir.0.join("victim_dir");
        std::fs::create_dir_all(&victim_dir).unwrap();
        let victim_tok = victim_dir.join("tok");
        std::fs::write(&victim_tok, "keep-dir").unwrap();
        let dir_link = dir.0.join("dir_symlink");
        std::os::unix::fs::symlink(&victim_dir, &dir_link).unwrap();
        let err = write_token_file_private(&dir_link.join("tok"), &token).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
        assert_eq!(std::fs::read_to_string(&victim_tok).unwrap(), "keep-dir");
    }

    #[test]
    fn http_security_checks_order_sessions_and_eviction() {
        let srv = HttpTestServer::start(Duration::from_secs(5));
        let host = srv.addr.to_string();

        // Unauthenticated caller with Origin -> 403 (Origin checked before Auth).
        let (code, head, _) = send_raw_http(
            srv.addr,
            format!(
                "POST /mcp HTTP/1.1\r\nHost: {host}\r\nOrigin: https://evil.example\r\nContent-Length: 2\r\nContent-Type: application/json\r\n\r\n{{}}"
            )
            .as_bytes(),
        );
        assert_eq!(code, 403);
        assert!(head.contains("Connection: close"));

        // Empty Origin -> 403.
        let (code, _, _) = send_raw_http(
            srv.addr,
            format!(
                "POST /mcp HTTP/1.1\r\nHost: {host}\r\nOrigin:\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nContent-Type: application/json\r\n\r\n{{}}",
                srv.token
            )
            .as_bytes(),
        );
        assert_eq!(code, 403);

        // Bad Host -> 403; duplicate Host -> 400.
        let (code, _, _) = send_raw_http(
            srv.addr,
            format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1@evil.com\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nContent-Type: application/json\r\n\r\n{{}}",
                srv.token
            )
            .as_bytes(),
        );
        assert_eq!(code, 403);
        let (code, _, _) = send_raw_http(
            srv.addr,
            format!(
                "POST /mcp HTTP/1.1\r\nHost: {host}\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nContent-Type: application/json\r\n\r\n{{}}",
                srv.token
            )
            .as_bytes(),
        );
        assert_eq!(code, 400);

        // Missing/wrong auth on GET /mcp -> 401 (Auth checked before Method/Path).
        let (code, head, _) = send_raw_http(
            srv.addr,
            format!("GET /mcp HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes(),
        );
        assert_eq!(code, 401);
        assert!(head.contains("WWW-Authenticate: Bearer"));

        // Valid auth on GET /mcp -> 405; on /other -> 404.
        let (code, _, _) = send_raw_http(
            srv.addr,
            format!(
                "GET /mcp HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\n\r\n",
                srv.token
            )
            .as_bytes(),
        );
        assert_eq!(code, 405);
        let (code, _, _) = send_raw_http(
            srv.addr,
            format!(
                "POST /other HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nContent-Type: application/json\r\n\r\n{{}}",
                srv.token
            )
            .as_bytes(),
        );
        assert_eq!(code, 404);

        // Session table bounds (16 max sessions): creating 17 evicts the 1st.
        let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#;
        let mut sids = Vec::new();
        for _ in 0..17 {
            let (code, head, _) = send_raw_http(
                srv.addr,
                format!(
                    "POST /mcp HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{init_body}",
                    srv.token,
                    init_body.len()
                )
                .as_bytes(),
            );
            assert_eq!(code, 200);
            let sid = head
                .lines()
                .find_map(|l| l.strip_prefix("Mcp-Session-Id: "))
                .unwrap()
                .trim()
                .to_owned();
            assert_eq!(sid.len(), 32);
            sids.push(sid);
        }

        // 1st session was evicted -> 404; 17th session is alive -> 200.
        let ping_body = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
        let (code, _, _) = send_raw_http(
            srv.addr,
            format!(
                "POST /mcp HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nMcp-Session-Id: {}\r\nContent-Length: {}\r\n\r\n{ping_body}",
                srv.token,
                sids[0],
                ping_body.len()
            )
            .as_bytes(),
        );
        assert_eq!(code, 404);

        let (code, _, body) = send_raw_http(
            srv.addr,
            format!(
                "POST /mcp HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nMcp-Session-Id: {}\r\nContent-Length: {}\r\n\r\n{ping_body}",
                srv.token,
                sids[16],
                ping_body.len()
            )
            .as_bytes(),
        );
        assert_eq!(code, 200);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["id"], 2);
    }

    #[test]
    fn http_slowloris_hits_wall_clock_deadline() {
        let srv = HttpTestServer::start(Duration::from_millis(150));
        let mut s = TcpStream::connect(srv.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"POST /mcp HTTP/1.1\r\n").unwrap();

        // Trickle 1 byte every 30ms — individual reads never stall, so only a true total
        // wall-clock deadline cuts this Slowloris connection off at ~150ms.
        let start = Instant::now();
        let drip = format!("Host: {}\r\nAuthorization: Bearer {}\r\n", srv.addr, srv.token);
        for b in drip.as_bytes() {
            if s.write_all(&[*b]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
            if start.elapsed() > Duration::from_secs(2) {
                panic!("Slowloris connection did not time out");
            }
        }
        let mut resp = Vec::new();
        let _ = s.read_to_end(&mut resp);
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 408 Request Timeout"),
            "expected 408 timeout, got: {text:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn http_rejects_33rd_concurrent_connection_with_503() {
        let srv = HttpTestServer::start(Duration::from_secs(3));

        // Hold 32 connections open with incomplete headers.
        let mut held = Vec::with_capacity(MAX_HTTP_CONNECTIONS);
        for _ in 0..MAX_HTTP_CONNECTIONS {
            let mut s = TcpStream::connect(srv.addr).unwrap();
            s.write_all(b"POST /mcp HTTP/1.1\r\n").unwrap();
            held.push(s);
        }

        // Wait until all 32 worker threads have accepted.
        let deadline = Instant::now() + Duration::from_secs(2);
        while srv.state().active_connections.load(Ordering::Acquire) < MAX_HTTP_CONNECTIONS {
            assert!(Instant::now() < deadline, "timed out waiting for 32 active connections");
            std::thread::sleep(Duration::from_millis(5));
        }

        // 33rd connection must get 503 Service Unavailable immediately.
        let (code, _, _) = send_raw_http(srv.addr, b"POST /mcp HTTP/1.1\r\n\r\n");
        assert_eq!(code, 503);

        drop(held);
    }
}
