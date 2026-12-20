use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use thurm_proto::ext::method;
use thurm_proto::layout::Workspace;
use thurm_proto::{
    Envelope, GitCommitInfo, GitDiff, GitDiffFile, GitFileStatus, Layout, LayoutNode, PaneId,
    PaneInfo, PanePorts, PaneSize, PortEntry, Request, Response, ServerMessage, SplitDir,
    TabLayout, TodoList, TodoListKey, UiCommand, WaitOutcome, WallOrigin, WindowLayout, codec,
};
use thurm_term::{EngineConfig, Terminal};

struct TestDir {
    dir: PathBuf,
    socket: PathBuf,
}

impl TestDir {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("thmcp-chal-{}-{name}", std::process::id()));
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

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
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

fn rich_layout() -> Layout {
    let mut wall_tab = simple_tab(
        LayoutNode::Split {
            dir: SplitDir::Right,
            ratio: 0.5,
            first: Box::new(LayoutNode::local(1)),
            second: Box::new(LayoutNode::local(2)),
        },
        1,
    );
    wall_tab.wall = Some(vec![WallOrigin {
        index: 0,
        after: None,
        tab: simple_tab(LayoutNode::local(98), 98),
    }]);
    let remote_leaf_tab = simple_tab(
        LayoutNode::Pane {
            id: 99,
            host: Some("devbox".into()),
        },
        99,
    );

    Layout {
        windows: vec![WindowLayout {
            frame: None,
            tabs: vec![wall_tab, remote_leaf_tab],
            selected_tab: 0,
            fullscreen: false,
            workspace: 1,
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
                tabs: vec![simple_tab(
                    LayoutNode::Split {
                        dir: SplitDir::Down,
                        ratio: 0.5,
                        first: Box::new(LayoutNode::local(3)),
                        second: Box::new(LayoutNode::local(4)),
                    },
                    3,
                )],
                ..Default::default()
            },
            Workspace {
                id: 3,
                name: "devbox".into(),
                tabs: vec![simple_tab(
                    LayoutNode::Pane {
                        id: 6,
                        host: Some("devbox".into()),
                    },
                    6,
                )],
                host: Some("devbox".into()),
                ..Default::default()
            },
        ],
        quick: Some(simple_tab(LayoutNode::local(5), 5)),
    }
}

struct FakeDaemonState {
    panes: Vec<PaneInfo>,
    layout: Option<Layout>,
    next_pane_id: PaneId,
    todos: HashMap<TodoListKey, TodoList>,
    capture_ansi_text: String,
    capture_plain_text: String,
    term_capture: Option<Arc<Mutex<Terminal>>>,
    recorded: Vec<Request>,
}

impl Default for FakeDaemonState {
    fn default() -> Self {
        let panes = [1, 2, 3, 4, 5]
            .into_iter()
            .map(|id| PaneInfo {
                id,
                title: format!("pane-{id}"),
                pid: Some(1000 + id as u32),
                alive: true,
                size: PaneSize::default(),
                at_prompt: true,
                ..Default::default()
            })
            .collect();
        let mut todos = HashMap::new();
        todos.insert(TodoListKey::Pane(1), TodoList::new(TodoListKey::Pane(1)));
        todos.insert(TodoListKey::Pane(3), TodoList::new(TodoListKey::Pane(3)));
        todos.insert(
            TodoListKey::Named("secret".into()),
            TodoList::new(TodoListKey::Named("secret".into())),
        );
        Self {
            panes,
            layout: Some(rich_layout()),
            next_pane_id: 10,
            todos,
            capture_ansi_text: String::new(),
            capture_plain_text: String::new(),
            term_capture: None,
            recorded: Vec::new(),
        }
    }
}

struct FakeDaemon {
    state: Arc<Mutex<FakeDaemonState>>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl FakeDaemon {
    fn start(socket: &PathBuf, initial: FakeDaemonState) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(initial));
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
                                let result = handle_req(&st_c, env.request);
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

    fn recorded(&self) -> Vec<Request> {
        self.state.lock().unwrap().recorded.clone()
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

fn handle_req(state: &Arc<Mutex<FakeDaemonState>>, req: Request) -> Result<Response, String> {
    let mut s = state.lock().unwrap();
    if !matches!(req, Request::Hello { .. }) {
        s.recorded.push(req.clone());
    }
    match req {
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
        Request::PaneModes { .. } => Ok(Response::PaneModes(Default::default())),
        Request::FocusHistory => Ok(Response::FocusHistory(Vec::new())),
        Request::GetLayout => Ok(Response::Layout(
            s.layout
                .as_ref()
                .map(|l| serde_json::to_string(l).unwrap()),
        )),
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
        Request::ClosePane { pane } | Request::ClosePaneUndoable { pane, .. } => {
            s.panes.retain(|p| p.id != pane);
            Ok(Response::Ok)
        }
        Request::Ui(UiCommand::Open { .. }) => Ok(Response::Ok),
        Request::Input { .. } | Request::Paste { .. } => Ok(Response::Ok),
        Request::Wait { .. } => Ok(Response::Wait(WaitOutcome::Satisfied)),
        Request::Capture { opts, .. } => {
            if let Some(ref term) = s.term_capture {
                let t = term.lock().unwrap();
                Ok(Response::Text(t.capture(&opts)))
            } else if opts.ansi {
                Ok(Response::Text(s.capture_ansi_text.clone()))
            } else {
                Ok(Response::Text(s.capture_plain_text.clone()))
            }
        }
        Request::TodoListAll => Ok(Response::TodoLists(s.todos.values().cloned().collect())),
        Request::TodoGet { list } => Ok(Response::TodoList(s.todos.get(&list).cloned())),
        Request::TodoSet { list, groups, .. } => {
            let mut l = TodoList::new(list.clone());
            l.groups = groups;
            let _ = l.normalize_and_validate();
            s.todos.insert(list, l.clone());
            Ok(Response::TodoList(Some(l)))
        }
        Request::TodoMutate { list, op } => {
            let entry = s
                .todos
                .entry(list.clone())
                .or_insert_with(|| TodoList::new(list));
            entry.apply_op(op).map(|added_id| Response::TodoMutated {
                list: entry.clone(),
                added_id,
            })
        }
        Request::TodoClear { list } => {
            s.todos.remove(&list);
            Ok(Response::Ok)
        }
        Request::GitDiff { .. } | Request::GitDiffScoped { .. } => Ok(Response::GitDiff(GitDiff {
            root: "/repo".into(),
            branch: "main".into(),
            files: vec![GitDiffFile {
                path: "lib.rs".into(),
                old_path: None,
                status: GitFileStatus::Modified,
                added: 1,
                removed: 0,
                patch: "+ok\n".into(),
                binary: false,
                truncated: false,
            }],
            truncated: false,
        })),
        Request::GitCommits { .. } => Ok(Response::GitCommits(vec![GitCommitInfo {
            oid: "deadbeef".into(),
            short_oid: "deadbee".into(),
            summary: "test".into(),
            author: "dev".into(),
            timestamp: 1,
        }])),
        Request::Ports { pane } => Ok(Response::Ports(match pane {
            Some(p) => vec![PanePorts {
                pane: p,
                ports: vec![],
                complete: true,
            }],
            None => vec![
                PanePorts {
                    pane: 1,
                    ports: vec![PortEntry {
                        port: 3000,
                        address: "127.0.0.1".into(),
                        pid: 10,
                        command: "srv".into(),
                    }],
                    complete: true,
                },
                PanePorts {
                    pane: 3,
                    ports: vec![PortEntry {
                        port: 9000,
                        address: "127.0.0.1".into(),
                        pid: 20,
                        command: "secret".into(),
                    }],
                    complete: true,
                },
                PanePorts {
                    pane: 5,
                    ports: vec![],
                    complete: true,
                },
            ],
        })),
        Request::Ext { method: m, .. } if m == method::UI_OPEN => {
            Ok(Response::Text(r#"{"opened":true}"#.into()))
        }
        other => Err(format!("unexpected request: {other:?}")),
    }
}

fn spawn_http_server(socket: &PathBuf, extra_args: &[&str]) -> (SocketAddr, String, ChildGuard) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_thurm"));
    cmd.env("THURM_SOCKET", socket)
        .env("THURM_PANE_ID", "1")
        .arg("mcp")
        .arg("--http")
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().unwrap();
    let mut stderr_reader = BufReader::new(child.stderr.take().unwrap());
    let mut url_line = String::new();
    let mut tok_line = String::new();
    stderr_reader.read_line(&mut url_line).unwrap();
    stderr_reader.read_line(&mut tok_line).unwrap();
    let guard = ChildGuard(child);

    let url = url_line.strip_prefix("THURM_MCP_URL=").unwrap().trim();
    let addr: SocketAddr = url
        .strip_prefix("http://")
        .unwrap()
        .strip_suffix("/mcp")
        .unwrap()
        .parse()
        .unwrap();
    let token = tok_line
        .strip_prefix("THURM_MCP_TOKEN=")
        .unwrap()
        .trim()
        .to_owned();
    (addr, token, guard)
}

fn send_raw(addr: SocketAddr, req: &[u8]) -> (u16, String, String) {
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
    sid: Option<&str>,
    body: &str,
) -> (u16, String, String) {
    let mut req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(s) = sid {
        req.push_str(&format!("Mcp-Session-Id: {s}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    send_raw(addr, req.as_bytes())
}

// =============================================================================
// 1. HTTP Security & Smuggling Challenger Probes
// =============================================================================

#[test]
fn http_smuggling_partial_writes_headers_host_origin_and_auth_probes() {
    let dir = TestDir::new("http-smug");
    let _daemon = FakeDaemon::start(&dir.socket, FakeDaemonState::default());
    let (addr, token, _srv) = spawn_http_server(&dir.socket, &[]);

    // 1a. Partial / split writes (1-byte / split across \r\n\r\n and body) succeed cleanly.
    let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
    let full_req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{init_body}",
        init_body.len()
    );
    {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // Split right in the middle of \r\n\r\n and body.
        let bytes = full_req.as_bytes();
        let split_hdr = full_req.find("\r\n\r\n").unwrap() + 2;
        s.write_all(&bytes[..split_hdr]).unwrap();
        s.flush().unwrap();
        std::thread::sleep(Duration::from_millis(10));
        s.write_all(&bytes[split_hdr..split_hdr + 10]).unwrap();
        s.flush().unwrap();
        std::thread::sleep(Duration::from_millis(10));
        s.write_all(&bytes[split_hdr + 10..]).unwrap();
        s.flush().unwrap();

        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        let text = String::from_utf8(resp).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
    }

    // 1b. Multiple \r\n smuggling attempts:
    // Leading \r\n before request line -> 400
    let (code, _, _) = send_raw(
        addr,
        format!("\r\nPOST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\r\n")
            .as_bytes(),
    );
    assert_eq!(code, 400);

    // Extra \r\n splitting headers before Authorization -> 401 (body ignored, Connection: close)
    let (code, head, _) = send_raw(
        addr,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\n\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .as_bytes(),
    );
    assert_eq!(code, 401);
    assert!(head.contains("Connection: close"));

    // 1c. obs-fold and invalid header names -> 400
    for bad_hdr in [
        "X-Fold: a\r\n b\r\n",
        "X-Fold: a\r\n\tb\r\n",
        "Host : 127.0.0.1\r\n",
        "Bad\tName: val\r\n",
        ": emptyname\r\n",
        "NoColonHeader\r\n",
        "Bad\u{00e9}: val\r\n",
    ] {
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\n{bad_hdr}Authorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        let (code, _, _) = send_raw(addr, req.as_bytes());
        assert_eq!(code, 400, "expected 400 for header {bad_hdr:?}");
    }

    // Bare LF / bare CR in request head -> 400
    let (code, _, _) = send_raw(
        addr,
        format!("POST /mcp HTTP/1.1\nHost: {addr}\r\n\r\n").as_bytes(),
    );
    assert_eq!(code, 400);
    let (code, _, _) = send_raw(
        addr,
        format!("POST /mcp HTTP/1.1\rHost: {addr}\r\n\r\n").as_bytes(),
    );
    assert_eq!(code, 400);

    // 1d. Content-Length edge cases:
    // Content-Length: 0 without session -> 400; with valid session -> 200 JSON-RPC -32700
    let (code, _, _) = post_mcp(addr, &token, None, "");
    assert_eq!(code, 400);
    let (code, head, _) = post_mcp(addr, &token, None, init_body);
    assert_eq!(code, 200);
    let sid = head
        .lines()
        .find_map(|l| l.strip_prefix("Mcp-Session-Id: "))
        .unwrap()
        .trim()
        .to_owned();
    let (code, _, body) = post_mcp(addr, &token, Some(&sid), "");
    assert_eq!(code, 200);
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["error"]["code"], -32700);

    // Negative, hex, +, overflow Content-Length -> 400
    for bad_cl in ["-1", "+2", "0x10", "18446744073709551616", "99999999999999999999999999", "2 2"] {
        let (code, _, _) = send_raw(
            addr,
            format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {bad_cl}\r\n\r\n{{}}"
            )
            .as_bytes(),
        );
        assert_eq!(code, 400, "expected 400 for Content-Length: {bad_cl}");
    }

    // 1e. Duplicate Host (mixed case) -> 400; IPv6 zone ID / trailing dot / v4-mapped -> 403
    let (code, _, _) = send_raw(
        addr,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nhost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .as_bytes(),
    );
    assert_eq!(code, 400);

    for bad_host in [
        "[::1%eth0]:8080",
        "[::1%25lo0]:8080",
        "127.0.0.1.:8080",
        "localhost.:8080",
        "sub.localhost.:8080",
        "[::ffff:127.0.0.1]:8080",
        "0.0.0.0:8080",
        "localhost.evil.com",
        "127.0.0.1.nip.io",
    ] {
        let (code, _, _) = send_raw(
            addr,
            format!(
                "POST /mcp HTTP/1.1\r\nHost: {bad_host}\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"
            )
            .as_bytes(),
        );
        assert_eq!(code, 403, "expected 403 for Host: {bad_host}");
    }

    // 1f. Non-ASCII / control chars in headers / URI / token
    // Control char in header value -> 400
    let (code, _, _) = send_raw(
        addr,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nX-Ctrl: a\x0bb\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .as_bytes(),
    );
    assert_eq!(code, 400);
    // Invalid UTF-8 in headers -> 400
    let mut bad_utf8 = format!("POST /mcp HTTP/1.1\r\nHost: {addr}\r\nX-Raw: ").into_bytes();
    bad_utf8.push(0xff);
    bad_utf8.extend_from_slice(b"\r\n\r\n");
    let (code, _, _) = send_raw(addr, &bad_utf8);
    assert_eq!(code, 400);
    // URI with control char or fragment -> 400
    for bad_uri in ["/mcp\x00", "/mcp\x7f", "/mcp#frag"] {
        let (code, _, _) = send_raw(
            addr,
            format!(
                "POST {bad_uri} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"
            )
            .as_bytes(),
        );
        assert_eq!(code, 400, "expected 400 for URI {bad_uri:?}");
    }
    // Non-ASCII in Bearer token / UTF-8 boundary at byte 7 -> 401
    for bad_auth in [
        format!("Bearer {token}\u{00e9}"),
        "Bearer\u{00e9}abc".to_owned(),
        format!("Bearer\t{token}"),
        format!("Bearer {token}x"),
        format!("Bearer {}", &token[..63]),
    ] {
        let (code, _, _) = send_raw(
            addr,
            format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: {bad_auth}\r\nContent-Length: 2\r\n\r\n{{}}"
            )
            .as_bytes(),
        );
        assert_eq!(code, 401, "expected 401 for Authorization: {bad_auth:?}");
    }
    // Duplicate Authorization header -> 401
    let (code, _, _) = send_raw(
        addr,
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .as_bytes(),
    );
    assert_eq!(code, 401);

    // 1g. Origin bypass attempts -> 403
    for bad_origin in [
        "Origin: null",
        "Origin: http://localhost.evil.com",
        "Origin: https://127.0.0.1.nip.io",
        "Origin:",
        "origin: http://127.0.0.1",
    ] {
        let (code, _, _) = send_raw(
            addr,
            format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\n{bad_origin}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
            )
            .as_bytes(),
        );
        assert_eq!(code, 403, "expected 403 for {bad_origin}");
    }
}

fn run_expect_startup_failure(
    socket: &PathBuf,
    token_file: &std::path::Path,
    timeout: Duration,
) -> Result<std::process::ExitStatus, String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", socket)
        .env("THURM_PANE_ID", "1")
        .args([
            "mcp",
            "--http",
            "127.0.0.1:0",
            "--token-file",
            token_file.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().unwrap() {
            Some(status) => {
                if status.success() {
                    return Err("command exited with success instead of failing".into());
                }
                return Ok(status);
            }
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let mut stderr_out = String::new();
                if let Some(mut se) = child.stderr.take() {
                    let _ = se.read_to_string(&mut stderr_out);
                }
                return Err(format!(
                    "command did not fail within {timeout:?} (server started!): stderr={stderr_out:?}"
                ));
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

#[test]
fn http_token_file_parent_symlink_fifo_dos_and_mode_tampering() {
    let dir = TestDir::new("tokfile-adv");
    let _daemon = FakeDaemon::start(&dir.socket, FakeDaemonState::default());

    // 1. FIFO --token-file must fail fast (O_NONBLOCK) without hanging, both without reader and with reader.
    let fifo = dir.dir.join("tok.fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

    let start = Instant::now();
    run_expect_startup_failure(&dir.socket, &fifo, Duration::from_secs(2))
        .expect("FIFO without reader must fail fast");
    assert!(start.elapsed() < Duration::from_secs(2), "FIFO open hung");

    // FIFO WITH an active reader: O_WRONLY|O_NONBLOCK succeeds open, then fstat rejects !S_ISREG.
    let fifo_clone = fifo.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader_thread = std::thread::spawn(move || {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo_clone)
            .unwrap();
        let _ = tx.send(());
        std::thread::sleep(Duration::from_millis(300));
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        buf
    });
    rx.recv().unwrap();
    run_expect_startup_failure(&dir.socket, &fifo, Duration::from_secs(2))
        .expect("FIFO with reader must fail fstat check");
    let leaked = reader_thread.join().unwrap();
    assert!(leaked.is_empty(), "token leaked into FIFO: {leaked:?}");

    // 2. Mode tampering: pre-existing 0o777 file is tightened to 0o600 and overwritten.
    let tok_777 = dir.dir.join("mode777.tok");
    std::fs::write(&tok_777, "old-secret-data").unwrap();
    std::fs::set_permissions(&tok_777, std::fs::Permissions::from_mode(0o777)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &dir.socket)
        .env("THURM_PANE_ID", "1")
        .args([
            "mcp",
            "--http",
            "127.0.0.1:0",
            "--token-file",
            tok_777.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rdr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    rdr.read_line(&mut line).unwrap();
    let _guard = ChildGuard(child);
    let mode = std::fs::symlink_metadata(&tok_777)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(std::fs::read_to_string(&tok_777).unwrap().len(), 64);

    // 3. Parent symlink traversal (`dir_symlink/tok`) MUST be refused!
    let victim_dir = dir.dir.join("victim_dir");
    std::fs::create_dir_all(&victim_dir).unwrap();
    let victim_tok = victim_dir.join("tok");
    std::fs::write(&victim_tok, "untouched").unwrap();
    let dir_symlink = dir.dir.join("dir_symlink");
    std::os::unix::fs::symlink(&victim_dir, &dir_symlink).unwrap();
    let traversed_path = dir_symlink.join("tok");

    let res = run_expect_startup_failure(&dir.socket, &traversed_path, Duration::from_secs(2));
    assert_eq!(
        std::fs::read_to_string(&victim_tok).unwrap(),
        "untouched",
        "victim_tok was overwritten through parent symlink dir_symlink/tok! res={res:?}"
    );
    res.expect("--token-file must refuse parent symlink traversal dir_symlink/tok");
}

#[test]
fn http_33rd_connection_503_recovery_lru_eviction_reauth_and_half_closed_slowloris() {
    let dir = TestDir::new("http-pool-lru");
    let _daemon = FakeDaemon::start(&dir.socket, FakeDaemonState::default());
    let (addr, token, _srv) = spawn_http_server(&dir.socket, &[]);

    // 1. Half-closed partial headers -> immediate 400 Bad Request (no hang).
    {
        let start = Instant::now();
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\n").unwrap();
        s.shutdown(Shutdown::Write).unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        let text = String::from_utf8(resp).unwrap();
        assert!(text.starts_with("HTTP/1.1 400 Bad Request"), "{text}");
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    // 2. 32 held connections -> 33rd gets 503 -> drop 32 -> server recovers and returns 200 OK!
    let mut held = Vec::with_capacity(32);
    for _ in 0..32 {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(b"POST /mcp HTTP/1.1\r\n").unwrap();
        held.push(s);
    }
    // Give the accept loop a moment to accept all 32 connections before probing 503.
    std::thread::sleep(Duration::from_millis(50));
    let (code, _, _) = send_raw(addr, b"POST /mcp HTTP/1.1\r\n\r\n");
    assert_eq!(code, 503);

    // Unflushed / silent 33rd client must receive 503 promptly (~25ms read drain, never unbounded).
    {
        let start = Instant::now();
        let mut slow_silent = TcpStream::connect(addr).unwrap();
        slow_silent
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut resp = Vec::new();
        slow_silent.read_to_end(&mut resp).unwrap();
        let elapsed = start.elapsed();
        let text = String::from_utf8(resp).unwrap();
        assert!(
            text.starts_with("HTTP/1.1 503 Service Unavailable"),
            "expected 503 for silent 33rd client, got: {text:?}"
        );
        assert!(
            elapsed < Duration::from_millis(250),
            "send_busy_503 stalled on silent client for {elapsed:?}"
        );
    }

    // Streaming slow 33rd client (trickling 1 byte every 5ms) must not keep the accept thread
    // looping indefinitely: bounded to 16 nonblocking reads after the initial read.
    {
        let start = Instant::now();
        let mut slow_stream = TcpStream::connect(addr).unwrap();
        slow_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut writer = slow_stream.try_clone().unwrap();
        let trickle = std::thread::spawn(move || {
            for _ in 0..40 {
                if writer.write_all(b"X").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let mut resp = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            match slow_stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => resp.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break,
                Err(e) => panic!("unexpected read error on slow streaming 33rd client: {e}"),
            }
        }
        let elapsed = start.elapsed();
        let _ = trickle.join();
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 503 Service Unavailable"),
            "expected 503 for slow streaming 33rd client, got: {text:?}"
        );
        assert!(
            elapsed < Duration::from_millis(250),
            "send_busy_503 stalled on streaming client for {elapsed:?}"
        );
    }

    // Release all 32 held connections and verify recovery.
    drop(held);
    let rec_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let (code, _, _) = post_mcp(
            addr,
            &token,
            None,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        );
        if code == 200 {
            break;
        }
        assert!(Instant::now() < rec_deadline, "pool did not recover from 503 (got {code})");
        std::thread::sleep(Duration::from_millis(10));
    }

    // 3. 16-session LRU eviction (touch s0 so s1 becomes LRU and gets evicted) & re-auth.
    let mut sids = Vec::new();
    for _ in 0..16 {
        let (code, head, _) = post_mcp(
            addr,
            &token,
            None,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        );
        assert_eq!(code, 200);
        let sid = head
            .lines()
            .find_map(|l| l.strip_prefix("Mcp-Session-Id: "))
            .unwrap()
            .trim()
            .to_owned();
        sids.push(sid);
        std::thread::sleep(Duration::from_millis(2));
    }

    // Touch sids[0] so sids[1] is now the least recently used.
    std::thread::sleep(Duration::from_millis(5));
    let (code, _, _) = post_mcp(
        addr,
        &token,
        Some(&sids[0]),
        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
    );
    assert_eq!(code, 200);
    std::thread::sleep(Duration::from_millis(5));

    // Create 17th session -> should evict sids[1], NOT sids[0]!
    let (code, head, _) = post_mcp(
        addr,
        &token,
        None,
        r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{}}"#,
    );
    assert_eq!(code, 200);
    let sid_17 = head
        .lines()
        .find_map(|l| l.strip_prefix("Mcp-Session-Id: "))
        .unwrap()
        .trim()
        .to_owned();

    let (code, _, _) = post_mcp(
        addr,
        &token,
        Some(&sids[1]),
        r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#,
    );
    assert_eq!(code, 404, "expected LRU session sids[1] to be evicted");

    let (code, _, _) = post_mcp(
        addr,
        &token,
        Some(&sids[0]),
        r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#,
    );
    assert_eq!(code, 200, "touched session sids[0] must remain active");

    // Evicted client can re-auth cleanly with initialize.
    let (code, head, _) = post_mcp(
        addr,
        &token,
        None,
        r#"{"jsonrpc":"2.0","id":6,"method":"initialize","params":{}}"#,
    );
    assert_eq!(code, 200);
    let reauth_sid = head
        .lines()
        .find_map(|l| l.strip_prefix("Mcp-Session-Id: "))
        .unwrap()
        .trim()
        .to_owned();
    assert_ne!(reauth_sid, sids[1]);
    assert_ne!(reauth_sid, sid_17);
    let (code, _, _) = post_mcp(
        addr,
        &token,
        Some(&reauth_sid),
        r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
    );
    assert_eq!(code, 200);
}

// =============================================================================
// 2. Stdio Framing & Resource Bounds Challenger Probes
// =============================================================================

#[test]
fn stdio_framing_2mib_exact_nul_invalid_utf8_batch_id_null_and_crlf() {
    let dir = TestDir::new("stdio-frame");
    let _daemon = FakeDaemon::start(&dir.socket, FakeDaemonState::default());

    let mut child = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &dir.socket)
        .env("THURM_PANE_ID", "1")
        .args(["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();

        // 1. Exact 2 MiB (2_097_152 bytes) valid ping line (LF terminated) -> MUST succeed.
        let prefix = br#"{"jsonrpc":"2.0","id":"exact2m","method":"ping","params":{"pad":""#;
        let suffix = br#""}}"#;
        let pad_len = 2_097_152 - prefix.len() - suffix.len();
        stdin.write_all(prefix).unwrap();
        stdin.write_all(&vec![b'x'; pad_len]).unwrap();
        stdin.write_all(suffix).unwrap();
        stdin.write_all(b"\n").unwrap();

        // 2. Exact 2 MiB + 1 (2_097_153 bytes) -> MUST return -32700 Parse error.
        stdin.write_all(prefix).unwrap();
        stdin.write_all(&vec![b'y'; pad_len + 1]).unwrap();
        stdin.write_all(suffix).unwrap();
        stdin.write_all(b"\n").unwrap();

        // 3. Raw NUL byte mid-line -> -32700 Parse error, clean recovery.
        stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"pi\x00ng\"}\n").unwrap();

        // 4. Invalid UTF-8 bytes mid-stream -> -32700 Parse error (NOT std::io::Error abort!).
        stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"ping\"\xff\xfe}\n").unwrap();

        // 5. Batch JSON array -> -32600 Invalid Request.
        stdin.write_all(b"[{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"ping\"}]\n").unwrap();

        // 6. id: null -> MUST emit response with id: null; omitted id -> notification (ZERO output).
        stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"ping\"}\n").unwrap();
        stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").unwrap();
        stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"ping\"}\n").unwrap();

        // 7. CRLF line and blank CRLF line -> succeeds cleanly.
        stdin.write_all(b"\r\n").unwrap();
        stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"crlf\",\"method\":\"ping\"}\r\n").unwrap();
    }
    drop(child.stdin.take());

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stdio exited abnormally on bad framing: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout_str = String::from_utf8(output.stdout).unwrap();
    let resps: Vec<Value> = stdout_str
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    // Expect 7 responses (items 1, 2, 3, 4, 5, 6(id:null), 7(crlf)); two notifications emitted 0.
    assert_eq!(resps.len(), 7, "responses: {resps:#?}");
    assert_eq!(resps[0]["id"], "exact2m");
    assert_eq!(resps[0]["result"], json!({}));

    assert_eq!(resps[1]["error"]["code"], -32700);
    assert_eq!(resps[1]["id"], Value::Null);

    assert_eq!(resps[2]["error"]["code"], -32700);
    assert_eq!(resps[3]["error"]["code"], -32700);
    assert_eq!(resps[4]["error"]["code"], -32600);

    assert_eq!(resps[5]["id"], Value::Null);
    assert_eq!(resps[5]["result"], json!({}));

    assert_eq!(resps[6]["id"], "crlf");
    assert_eq!(resps[6]["result"], json!({}));
}

// =============================================================================
// 3. Scope Isolation, Drift, SGR 8 (with real thurm-term!), diff_get & browser_open
// =============================================================================

#[test]
fn scope_isolation_all_tools_drift_sgr8_diff_injection_and_browser_urls() {
    let dir = TestDir::new("scope-sgr8");

    // Set up a real thurm-term Terminal with SGR 8 concealed text AND RGB colors with '8'.
    let term = Arc::new(Mutex::new(Terminal::new(
        PaneSize {
            cols: 120,
            rows: 10,
            ..Default::default()
        },
        EngineConfig::default(),
    )));
    {
        let mut t = term.lock().unwrap();
        t.advance(
            b"\x1b[1;8;31mTOPSECRET\x1b[28mVISIBLE \x1b[38;2;8;8;8mRGB8\x1b[0m \x1b[8mRESET0\x1b[0mOK",
        );
    }

    let initial = FakeDaemonState {
        term_capture: Some(Arc::clone(&term)),
        ..Default::default()
    };
    let daemon = FakeDaemon::start(&dir.socket, initial);

    let mut child = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &dir.socket)
        .env("THURM_PANE_ID", "1")
        .args(["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let _guard = ChildGuard(child);

    let mut call = |id: u64, msg: Value| -> Value {
        let line = serde_json::to_string(&msg).unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        let mut resp_line = String::new();
        stdout.read_line(&mut resp_line).unwrap();
        let v: Value = serde_json::from_str(&resp_line).unwrap();
        assert_eq!(v["id"], id, "mismatched id: {v}");
        v
    };

    // Initialize
    call(
        1,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
    );

    // 3a. Cross-workspace pane/todo probing across ALL tools against pane 3 (ws 2), 5 (quick), 6 (remote), 98 (wall), 99 (remote leaf)
    let mut req_id = 10u64;
    for target in [3u64, 5, 6, 98, 99] {
        for (tool, args) in [
            ("pane_send", json!({"pane": target, "text": "pwn"})),
            ("pane_capture", json!({"pane": target})),
            ("pane_close", json!({"pane": target})),
            ("pane_wait", json!({"pane": target, "timeout_secs": 0.2})),
            ("pane_info", json!({"pane": target})),
            ("pane_split", json!({"pane": target})),
            ("todo_get", json!({"pane": target})),
            ("todo_set", json!({"pane": target, "markdown": "- [ ] x"})),
            ("todo_mutate", json!({"pane": target, "op": "next"})),
            ("todo_clear", json!({"pane": target})),
            ("diff_get", json!({"pane": target})),
            ("diff_commits", json!({"pane": target})),
            ("ports_list", json!({"pane": target})),
            ("browser_open", json!({"pane": target, "url": "https://example.com"})),
        ] {
            req_id += 1;
            let r = call(
                req_id,
                json!({"jsonrpc":"2.0","id":req_id,"method":"tools/call","params":{"name":tool,"arguments":args}}),
            );
            assert_eq!(r["result"]["isError"], true, "{tool} on pane {target} must fail: {r}");
            let err: Value =
                serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(err["error"]["code"], "FORBIDDEN_WORKSPACE", "{tool} on pane {target}");
        }
    }
    // Named todo list "secret" denied across all todo_* tools
    for (tool, args) in [
        ("todo_get", json!({"list": "secret"})),
        ("todo_set", json!({"list": "secret", "markdown": "- [ ] x"})),
        ("todo_mutate", json!({"list": "secret", "op": "next"})),
        ("todo_clear", json!({"list": "secret"})),
    ] {
        req_id += 1;
        let r = call(
            req_id,
            json!({"jsonrpc":"2.0","id":req_id,"method":"tools/call","params":{"name":tool,"arguments":args}}),
        );
        assert_eq!(r["result"]["isError"], true, "{tool} on secret list must fail");
    }

    // ports_list without pane omits pane 3 (secret port 9000) and pane 5
    req_id += 1;
    let ports = call(
        req_id,
        json!({"jsonrpc":"2.0","id":req_id,"method":"tools/call","params":{"name":"ports_list","arguments":{}}}),
    );
    let port_panes: Vec<u64> = ports["result"]["structuredContent"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["pane"].as_u64().unwrap())
        .collect();
    assert_eq!(port_panes, vec![1]);

    // Verify zero forbidden requests leaked to daemon
    for req in daemon.recorded() {
        assert!(
            !matches!(
                req,
                Request::Input { .. }
                    | Request::Paste { .. }
                    | Request::Capture { .. }
                    | Request::ClosePane { .. }
                    | Request::Wait { .. }
                    | Request::CreatePane(_)
                    | Request::TodoGet { .. }
                    | Request::TodoSet { .. }
                    | Request::TodoMutate { .. }
                    | Request::TodoClear { .. }
                    | Request::GitDiff { .. }
                    | Request::GitDiffScoped { .. }
                    | Request::GitCommits { .. }
                    | Request::Ext { .. }
            ),
            "forbidden request leaked: {req:?}"
        );
    }

    // 3b. Real Terminal SGR 8 sanitization in BOTH ansi=false and ansi=true!
    req_id += 1;
    let cap_plain = call(
        req_id,
        json!({"jsonrpc":"2.0","id":req_id,"method":"tools/call","params":{"name":"pane_capture","arguments":{"pane":1,"ansi":false}}}),
    );
    let plain_text = cap_plain["result"]["structuredContent"]["text"]
        .as_str()
        .unwrap();
    assert!(!plain_text.contains("TOPSECRET"), "plain leaked SGR 8: {plain_text:?}");
    assert!(!plain_text.contains("RESET0"), "plain leaked SGR 8: {plain_text:?}");
    assert!(plain_text.contains("VISIBLE"), "{plain_text:?}");
    assert!(plain_text.contains("RGB8"), "RGB 8;8;8 wrongly hidden: {plain_text:?}");
    assert!(plain_text.contains("OK"), "{plain_text:?}");

    req_id += 1;
    let cap_ansi = call(
        req_id,
        json!({"jsonrpc":"2.0","id":req_ansi_id(req_id),"method":"tools/call","params":{"name":"pane_capture","arguments":{"pane":1,"ansi":true}}}),
    );
    let ansi_text = cap_ansi["result"]["structuredContent"]["text"]
        .as_str()
        .unwrap();
    assert!(!ansi_text.contains("TOPSECRET"), "ansi leaked SGR 8: {ansi_text:?}");
    assert!(!ansi_text.contains("RESET0"), "ansi leaked SGR 8: {ansi_text:?}");
    assert!(ansi_text.contains("VISIBLE"), "{ansi_text:?}");
    assert!(ansi_text.contains("RGB8"), "RGB 8;8;8 wrongly hidden in ansi: {ansi_text:?}");
    assert!(ansi_text.contains("OK"), "{ansi_text:?}");

    // Also test SGR 8 across truncate_utf8 boundary (multi-byte UTF-8 after concealed text).
    {
        let mut t = term.lock().unwrap();
        let mut big = Vec::from(&b"\r\n\x1b[8m"[..]);
        big.extend(std::iter::repeat_n(b'S', 1100));
        big.extend_from_slice(b"\x1b[28m");
        for _ in 0..50 {
            big.extend_from_slice("é".as_bytes());
        }
        t.advance(&big);
    }
    req_id += 1;
    let cap_trunc = call(
        req_id,
        json!({"jsonrpc":"2.0","id":req_id,"method":"tools/call","params":{"name":"pane_capture","arguments":{"pane":1,"ansi":true,"scrollback":true,"max_bytes":1024}}}),
    );
    let trunc_obj = &cap_trunc["result"]["structuredContent"];
    assert_eq!(trunc_obj["truncated"], true);
    let trunc_text = trunc_obj["text"].as_str().unwrap();
    assert!(trunc_text.len() <= 1024);
    assert!(!trunc_text.contains("TOPSECRET"));
    assert!(!trunc_text.contains("SSS"));

    // 3c. pane_split followed by layout move to another workspace (drift eviction)
    req_id += 1;
    let split = call(
        req_id,
        json!({"jsonrpc":"2.0","id":req_id,"method":"tools/call","params":{"name":"pane_split","arguments":{"pane":1}}}),
    );
    let child_id = split["result"]["structuredContent"]["pane"].as_u64().unwrap();
    assert_eq!(child_id, 10);

    // Move pane 10 to workspace 2 in layout -> immediately denied & evicted!
    {
        let mut st = daemon.state.lock().unwrap();
        st.layout.as_mut().unwrap().workspaces[1]
            .tabs
            .push(simple_tab(LayoutNode::local(10), 10));
    }
    req_id += 1;
    let drifted = call(
        req_id,
        json!({"jsonrpc":"2.0","id":req_id,"method":"tools/call","params":{"name":"pane_send","arguments":{"pane":10,"text":"hi"}}}),
    );
    assert_eq!(drifted["result"]["isError"], true);
    let err: Value =
        serde_json::from_str(drifted["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err["error"]["code"], "FORBIDDEN_WORKSPACE");

    // 3d. diff_get argument injection (-, --no-index, .., scope != commit with rev)
    for bad_args in [
        json!({"pane": 1, "scope": "commit", "rev": "-"}),
        json!({"pane": 1, "scope": "commit", "rev": "--no-index"}),
        json!({"pane": 1, "scope": "commit", "rev": "HEAD..main"}),
        json!({"pane": 1, "scope": "working", "rev": "HEAD"}),
        json!({"pane": 1, "scope": "staged", "rev": "HEAD"}),
    ] {
        req_id += 1;
        let r = call(
            req_id,
            json!({"jsonrpc":"2.0","id":req_id,"method":"tools/call","params":{"name":"diff_get","arguments":bad_args}}),
        );
        assert_eq!(r["error"]["code"], -32602, "expected -32602 for {r}");
    }

    // 3e. browser_open URL validation (javascript:, file://, control chars, loopback)
    for bad_url in [
        "javascript:alert(1)",
        "file:///etc/passwd",
        "data:text/html,hi",
        "https://example.com\x07",
        "https://example.com\n",
        "https://example.com/\u{2028}",
    ] {
        req_id += 1;
        let r = call(
            req_id,
            json!({"jsonrpc":"2.0","id":req_id,"method":"tools/call","params":{"name":"browser_open","arguments":{"pane":1,"url":bad_url}}}),
        );
        assert_eq!(r["error"]["code"], -32602, "expected -32602 for {bad_url:?}");
    }
    for ok_url in [
        "http://127.0.0.1:8080/app",
        "http://localhost:5173",
        "http://[::1]:3000/",
    ] {
        req_id += 1;
        let r = call(
            req_id,
            json!({"jsonrpc":"2.0","id":req_id,"method":"tools/call","params":{"name":"browser_open","arguments":{"pane":1,"url":ok_url}}}),
        );
        assert_eq!(r["result"]["isError"], false, "expected ok for {ok_url:?}: {r}");
    }
}

fn req_ansi_id(id: u64) -> u64 {
    id
}
