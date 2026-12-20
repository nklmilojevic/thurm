use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use thurm_proto::layout::Workspace;
use thurm_proto::{
    Envelope, Layout, LayoutNode, PaneId, PaneInfo, PaneSize, Request, Response, ServerMessage,
    SplitDir, TabLayout, UiCommand, WindowLayout, codec,
};

struct TestDir {
    dir: PathBuf,
    socket: PathBuf,
}

impl TestDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("thmcp-http-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("daemon.sock");
        Self { dir, socket }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn simple_tab(root: LayoutNode, focused: PaneId) -> TabLayout {
    TabLayout {
        title: None,
        root,
        focused,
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
    }
}

fn two_workspace_layout() -> Layout {
    Layout {
        windows: vec![WindowLayout {
            tabs: vec![simple_tab(
                LayoutNode::Split {
                    dir: SplitDir::Right,
                    ratio: 0.5,
                    first: Box::new(LayoutNode::local(1)),
                    second: Box::new(LayoutNode::local(2)),
                },
                1,
            )],
            workspace: 1,
            ..Default::default()
        }],
        workspaces: vec![
            Workspace {
                id: 1,
                name: "alpha".into(),
                ..Default::default()
            },
            Workspace {
                id: 2,
                name: "beta".into(),
                tabs: vec![simple_tab(LayoutNode::local(3), 3)],
                ..Default::default()
            },
        ],
        quick: None,
    }
}

struct FakeDaemonState {
    panes: Vec<PaneInfo>,
    layout: Layout,
    next_pane_id: PaneId,
}

impl Default for FakeDaemonState {
    fn default() -> Self {
        Self {
            panes: vec![1, 2, 3]
                .into_iter()
                .map(|id| PaneInfo {
                    id,
                    title: format!("pane-{id}"),
                    alive: true,
                    size: PaneSize::default(),
                    ..Default::default()
                })
                .collect(),
            layout: two_workspace_layout(),
            next_pane_id: 10,
        }
    }
}

struct FakeDaemon {
    state: Arc<Mutex<FakeDaemonState>>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl FakeDaemon {
    fn start(socket: &PathBuf) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(FakeDaemonState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&state);
        let sp = Arc::clone(&stop);
        let join = std::thread::spawn(move || {
            let mut conns = Vec::new();
            while !sp.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let st_c = Arc::clone(&st);
                        conns.push(std::thread::spawn(move || {
                            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream)
                            {
                                let result = {
                                    let mut s = st_c.lock().unwrap();
                                    match env.request {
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
                                        Request::ListPanes => Ok(Response::Panes(s.panes.clone())),
                                        Request::PaneInfo { pane } => s
                                            .panes
                                            .iter()
                                            .find(|p| p.id == pane)
                                            .cloned()
                                            .map(Response::PaneInfo)
                                            .ok_or_else(|| format!("no pane {pane}")),
                                        Request::FocusHistory => {
                                            Ok(Response::FocusHistory(Vec::new()))
                                        }
                                        Request::GetLayout => Ok(Response::Layout(Some(
                                            serde_json::to_string(&s.layout).unwrap(),
                                        ))),
                                        Request::CreatePane(_) => {
                                            let id = s.next_pane_id;
                                            s.next_pane_id += 1;
                                            s.panes.push(PaneInfo {
                                                id,
                                                title: format!("pane-{id}"),
                                                alive: true,
                                                size: PaneSize::default(),
                                                ..Default::default()
                                            });
                                            Ok(Response::PaneCreated { pane: id })
                                        }
                                        Request::Ui(UiCommand::Open { .. }) => Ok(Response::Ok),
                                        Request::Capture { pane, .. } => {
                                            Ok(Response::Text(format!("captured-{pane}")))
                                        }
                                        other => Err(format!("unexpected request: {other:?}")),
                                    }
                                };
                                if codec::write_message(
                                    &mut stream,
                                    &ServerMessage::Response { id: env.id, result },
                                )
                                .is_err()
                                {
                                    break;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for c in conns {
                let _ = c.join();
            }
        });
        Self {
            state,
            stop,
            join: Some(join),
        }
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn send_http(addr: SocketAddr, req: &[u8]) -> (u16, String, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(req).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status_line = head.lines().next().unwrap();
    let code: u16 = status_line.split(' ').nth(1).unwrap().parse().unwrap();
    (code, head.to_owned(), body.to_owned())
}

fn post_mcp(
    addr: SocketAddr,
    token: &str,
    session_id: Option<&str>,
    body: &str,
) -> (u16, String, String) {
    let mut req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(sid) = session_id {
        req.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    send_http(addr, req.as_bytes())
}

fn parse_url_addr(url_line: &str) -> SocketAddr {
    let url = url_line.strip_prefix("THURM_MCP_URL=").unwrap().trim();
    let rest = url.strip_prefix("http://").unwrap();
    let host_port = rest.strip_suffix("/mcp").unwrap();
    host_port.parse().unwrap()
}

#[test]
fn http_e2e_security_sessions_drift_and_delete() {
    let dir = TestDir::new("e2e");
    let daemon = FakeDaemon::start(&dir.socket);

    let mut child = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &dir.socket)
        .env("THURM_PANE_ID", "1")
        .args(["mcp", "--http"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stderr_reader = BufReader::new(child.stderr.take().unwrap());
    let mut url_line = String::new();
    let mut tok_line = String::new();
    stderr_reader.read_line(&mut url_line).unwrap();
    stderr_reader.read_line(&mut tok_line).unwrap();
    let pid = child.id();
    let _child = ChildGuard(child);

    let addr = parse_url_addr(&url_line);
    assert!(addr.ip().is_loopback());
    let token = tok_line
        .strip_prefix("THURM_MCP_TOKEN=")
        .unwrap()
        .trim()
        .to_owned();
    assert_eq!(token.len(), 64);

    // Token must never appear in process argv.
    if let Ok(ps_out) = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "args="])
        .output()
    {
        let argv = String::from_utf8_lossy(&ps_out.stdout);
        assert!(!argv.contains(&token), "bearer token exposed in argv: {argv}");
    }

    // 1. Missing / wrong bearer token -> 401.
    let (code, head, _) = send_http(
        addr,
        format!("POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}")
            .as_bytes(),
    );
    assert_eq!(code, 401);
    assert!(head.contains("WWW-Authenticate: Bearer"));
    let (code, _, _) = post_mcp(addr, &"0".repeat(64), None, "{}");
    assert_eq!(code, 401);

    // 2. Origin (non-empty or empty) -> 403.
    let (code, _, _) = send_http(
        addr,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .as_bytes(),
    );
    assert_eq!(code, 403);
    let (code, _, _) = send_http(
        addr,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nOrigin:\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .as_bytes(),
    );
    assert_eq!(code, 403);

    // 3. Missing / duplicate / bad Host -> 400/403.
    let (code, _, _) = send_http(
        addr,
        format!("POST /mcp HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}")
            .as_bytes(),
    );
    assert_eq!(code, 400);
    for bad_host in ["evil.com", "127.0.0.1@evil.com"] {
        let (code, _, _) = send_http(
            addr,
            format!(
                "POST /mcp HTTP/1.1\r\nHost: {bad_host}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
            )
            .as_bytes(),
        );
        assert_eq!(code, 403, "host {bad_host}");
    }

    // 4. Transfer-Encoding and duplicate Content-Length -> 501 / 400.
    let (code, _, _) = send_http(
        addr,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\n\r\n0\r\n\r\n"
        )
        .as_bytes(),
    );
    assert_eq!(code, 501);
    let (code, _, _) = send_http(
        addr,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .as_bytes(),
    );
    assert_eq!(code, 400);

    // 5. GET /mcp -> 405; oversized body (> 2 MiB) -> 413.
    let (code, _, _) = send_http(
        addr,
        format!("GET /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\r\n")
            .as_bytes(),
    );
    assert_eq!(code, 405);
    let too_big = 2 * 1024 * 1024 + 1;
    let (code, _, _) = send_http(
        addr,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {too_big}\r\n\r\n{{}}"
        )
        .as_bytes(),
    );
    assert_eq!(code, 413);

    // 6. Missing Mcp-Session-Id on non-initialize -> 400; unknown -> 404.
    let (code, _, _) = post_mcp(
        addr,
        &token,
        None,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
    );
    assert_eq!(code, 400);
    let (code, _, _) = post_mcp(
        addr,
        &token,
        Some("nonexistent-session"),
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
    );
    assert_eq!(code, 404);

    // 7. Full MCP lifecycle: initialize -> notifications/initialized (202) -> tools/list -> tools/call.
    let (code, head, body) = post_mcp(
        addr,
        &token,
        None,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
    );
    assert_eq!(code, 200);
    let sid = head
        .lines()
        .find_map(|l| l.strip_prefix("Mcp-Session-Id: "))
        .unwrap()
        .trim()
        .to_owned();
    let init_json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(init_json["result"]["protocolVersion"], "2025-06-18");

    let (code, _, body) = post_mcp(
        addr,
        &token,
        Some(&sid),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    );
    assert_eq!(code, 202);
    assert!(body.is_empty());

    let (code, _, body) = post_mcp(
        addr,
        &token,
        Some(&sid),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    );
    assert_eq!(code, 200);
    let listed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 16);

    // pane_split creates pane 10 -> pane_capture(10) succeeds before GetLayout updates.
    let (code, _, body) = post_mcp(
        addr,
        &token,
        Some(&sid),
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "pane_split", "arguments": { "pane": 1 } }
        })
        .to_string(),
    );
    assert_eq!(code, 200);
    let split_resp: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(split_resp["result"]["structuredContent"]["pane"], 10);

    let (code, _, body) = post_mcp(
        addr,
        &token,
        Some(&sid),
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "pane_capture", "arguments": { "pane": 10 } }
        })
        .to_string(),
    );
    assert_eq!(code, 200);
    let cap_ok: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(cap_ok["result"]["isError"], false);

    // Drift: move pane 10 into Workspace B (ws=2) in GetLayout -> pane_capture(10) denied!
    {
        let mut st = daemon.state.lock().unwrap();
        st.layout.workspaces[1]
            .tabs
            .push(simple_tab(LayoutNode::local(10), 10));
    }
    let (code, _, body) = post_mcp(
        addr,
        &token,
        Some(&sid),
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "pane_capture", "arguments": { "pane": 10 } }
        })
        .to_string(),
    );
    assert_eq!(code, 200);
    let cap_denied: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(cap_denied["result"]["isError"], true);
    let err_inner: Value = serde_json::from_str(
        cap_denied["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(err_inner["error"]["code"], "FORBIDDEN_WORKSPACE");

    // 8. DELETE /mcp terminates session -> subsequent POST returns 404.
    let (code, _, _) = send_http(
        addr,
        format!(
            "DELETE /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nMcp-Session-Id: {sid}\r\n\r\n"
        )
        .as_bytes(),
    );
    assert_eq!(code, 204);

    let (code, _, _) = post_mcp(
        addr,
        &token,
        Some(&sid),
        r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#,
    );
    assert_eq!(code, 404);
}

#[test]
fn http_token_file_suppresses_stderr_enforces_0600_and_refuses_symlinks() {
    let dir = TestDir::new("tokfile");
    let _daemon = FakeDaemon::start(&dir.socket);

    // 1. Pre-existing 0o644 file -> tightened to 0o600 and token suppressed from stderr.
    let tok_file = dir.dir.join("mcp.tok");
    std::fs::write(&tok_file, "stale").unwrap();
    std::fs::set_permissions(&tok_file, std::fs::Permissions::from_mode(0o644)).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &dir.socket)
        .env("THURM_PANE_ID", "1")
        .args([
            "mcp",
            "--http",
            "127.0.0.1:0",
            "--token-file",
            tok_file.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stderr_reader = BufReader::new(child.stderr.take().unwrap());
    let mut url_line = String::new();
    let mut file_line = String::new();
    stderr_reader.read_line(&mut url_line).unwrap();
    stderr_reader.read_line(&mut file_line).unwrap();
    let _child = ChildGuard(child);

    let addr = parse_url_addr(&url_line);
    assert!(file_line.starts_with("THURM_MCP_TOKEN_FILE="), "{file_line}");
    assert!(!url_line.contains("THURM_MCP_TOKEN="));
    assert!(!file_line.contains("THURM_MCP_TOKEN="));

    let token = std::fs::read_to_string(&tok_file).unwrap();
    assert_eq!(token.len(), 64);
    assert!(!url_line.contains(&token));
    assert!(!file_line.contains(&token));
    let mode = std::fs::symlink_metadata(&tok_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    // Token from file authenticates successfully.
    let (code, _, _) = post_mcp(
        addr,
        &token,
        None,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
    );
    assert_eq!(code, 200);

    // 2. Symlink --token-file is rejected at startup (O_NOFOLLOW).
    let victim = dir.dir.join("victim");
    std::fs::write(&victim, "untouched").unwrap();
    let sym = dir.dir.join("sym.tok");
    std::os::unix::fs::symlink(&victim, &sym).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &dir.socket)
        .env("THURM_PANE_ID", "1")
        .args([
            "mcp",
            "--http",
            "127.0.0.1:0",
            "--token-file",
            sym.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");

    // 3. --token CLI flag does not exist (never accepts token via argv).
    let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &dir.socket)
        .env("THURM_PANE_ID", "1")
        .args(["mcp", "--http", "--token", "secret"])
        .output()
        .unwrap();
    assert!(!out.status.success());
}
