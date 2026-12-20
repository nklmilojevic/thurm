use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use thurm_proto::ext::method;
use thurm_proto::layout::Workspace;
use thurm_proto::{
    Envelope, GitCommitInfo, GitDiff, GitDiffFile, GitFileStatus, Layout, LayoutNode, PaneId,
    PaneInfo, PanePorts, PaneSize, PortEntry, Request, Response, ServerMessage, SplitDir,
    TabLayout, TodoList, TodoListKey, UiCommand, WaitOutcome, WallOrigin, WindowLayout, codec,
};

struct TestSocket {
    dir: PathBuf,
    socket: PathBuf,
}

impl TestSocket {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("thmcp-stdio-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("daemon.sock");
        Self { dir, socket }
    }
}

impl Drop for TestSocket {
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

/// Layout matching SPEC §6:
/// - Workspace A (id=1, "alpha"): shown in WindowLayout.tabs, panes [1, 2],
///   plus remote leaf (host="devbox", id=99), plus wall backup (id=98).
/// - Workspace B (id=2, "beta"): hidden in Workspace.tabs, panes [3, 4].
/// - Quick terminal: pane 5.
/// - Remote workspace (id=3, host="devbox"): pane 6.
fn spec_layout() -> Layout {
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
    ui_open_err: Option<String>,
    ui_split_err: Option<String>,
    next_pane_id: PaneId,
    todos: HashMap<TodoListKey, TodoList>,
    capture_ansi_text: String,
    capture_plain_text: String,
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
        todos.insert(
            TodoListKey::Named("sprint".into()),
            TodoList::new(TodoListKey::Named("sprint".into())),
        );
        Self {
            panes,
            layout: Some(spec_layout()),
            ui_open_err: None,
            ui_split_err: None,
            next_pane_id: 10,
            todos,
            capture_ansi_text: concat!(
                "visible ",
                "\x1b[8mSECRET_A\x1b[28m ",
                "\x1b[8mSECRET_B\x1b[m ",
                "\x1b[8;38;5;28mSECRET_C\x1b[0m ",
                "\x1b[38;2;8;0;0mok\x1b[0m ",
                "\x1b[38:2:8:0:0mok2\x1b[0m ",
                "\x1b]8;;https://example.com\x07link\x1b]8;;\x07"
            )
            .into(),
            capture_plain_text: "visible                                  ok ok2 link".into(),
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
            let mut client_threads = Vec::new();
            while !sp.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let st_conn = Arc::clone(&st);
                        client_threads.push(std::thread::spawn(move || {
                            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream)
                            {
                                let result = handle_daemon_request(&st_conn, env.request);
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
            for t in client_threads {
                let _ = t.join();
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

    fn clear_recorded(&self) {
        self.state.lock().unwrap().recorded.clear();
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

fn handle_daemon_request(
    state: &Arc<Mutex<FakeDaemonState>>,
    req: Request,
) -> Result<Response, String> {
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
        Request::Ui(UiCommand::Open { .. }) => match &s.ui_open_err {
            Some(e) => Err(e.clone()),
            None => Ok(Response::Ok),
        },
        Request::Ui(UiCommand::Split { .. }) => match &s.ui_split_err {
            Some(e) => Err(e.clone()),
            None => Ok(Response::Ok),
        },
        Request::Input { .. } | Request::Paste { .. } => Ok(Response::Ok),
        Request::Wait { .. } => Ok(Response::Wait(WaitOutcome::Satisfied)),
        Request::Capture { opts, .. } => {
            if opts.ansi {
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
                ports: vec![PortEntry {
                    port: 3000,
                    address: "127.0.0.1".into(),
                    pid: 42,
                    command: "node".into(),
                }],
                complete: true,
            }],
            None => vec![
                PanePorts {
                    pane: 1,
                    ports: vec![],
                    complete: true,
                },
                PanePorts {
                    pane: 3,
                    ports: vec![],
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
        other => Err(format!("unexpected daemon request: {other:?}")),
    }
}

fn run_stdio_session(
    socket: &PathBuf,
    args: &[&str],
    envs: &[(&str, &str)],
    lines: &[&str],
) -> (std::process::ExitStatus, Vec<Value>, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_thurm"));
    cmd.env("THURM_SOCKET", socket)
        .env_remove("THURM_PANE_ID")
        .env_remove("THURM_TODO_LIST")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        for line in lines {
            writeln!(stdin, "{line}").unwrap();
        }
    }
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    let stdout_str = String::from_utf8(output.stdout).unwrap();
    let stderr_str = String::from_utf8(output.stderr).unwrap();

    // Stdout framing purity: every non-empty line MUST parse as valid JSON-RPC 2.0 JSON.
    let mut responses = Vec::new();
    for line in stdout_str.lines() {
        assert!(!line.is_empty(), "empty line on stdout: {stdout_str:?}");
        let v: Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("stdout contained non-JSON line {line:?}: {e}"));
        assert_eq!(v["jsonrpc"], "2.0", "non-JSONRPC line on stdout: {line}");
        responses.push(v);
    }
    (output.status, responses, stderr_str)
}

#[test]
fn cli_startup_fail_closed_and_unreachable_socket() {
    let ts = TestSocket::new("startup");
    let _daemon = FakeDaemon::start(&ts.socket, FakeDaemonState::default());

    // 1. No $THURM_PANE_ID & no flags -> exits non-zero.
    let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &ts.socket)
        .env_remove("THURM_PANE_ID")
        .args(["mcp"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());

    // 2. --remote without --pane/--workspace/--allow-all-workspaces -> exits non-zero.
    let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &ts.socket)
        .env("THURM_PANE_ID", "1")
        .args(["--remote", "devbox", "mcp"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());

    // 3. --workspace missing, ambiguous, remote -> exits non-zero.
    for ws in ["missing", "0", "3", "devbox"] {
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &ts.socket)
            .args(["mcp", "--workspace", ws])
            .output()
            .unwrap();
        assert!(!out.status.success(), "--workspace {ws} should fail");
    }

    // Ambiguous workspace name.
    let mut amb_state = FakeDaemonState::default();
    amb_state
        .layout
        .as_mut()
        .unwrap()
        .workspaces
        .push(Workspace {
            id: 9,
            name: "alpha".into(),
            ..Default::default()
        });
    let amb_sock = TestSocket::new("ambig");
    let _amb_daemon = FakeDaemon::start(&amb_sock.socket, amb_state);
    let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &amb_sock.socket)
        .args(["mcp", "--workspace", "alpha"])
        .output()
        .unwrap();
    assert!(!out.status.success());

    // 4. --workspace + --pane mismatch -> exits non-zero.
    let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &ts.socket)
        .args(["mcp", "--workspace", "alpha", "--pane", "3"])
        .output()
        .unwrap();
    assert!(!out.status.success());

    // 5. --workspace + --allow-all-workspaces rejected by clap.
    let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &ts.socket)
        .args(["mcp", "--workspace", "alpha", "--allow-all-workspaces"])
        .output()
        .unwrap();
    assert!(!out.status.success());

    // 6. --http non-loopback rejected before bind/connect.
    let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &ts.socket)
        .args(["mcp", "--allow-all-workspaces", "--http", "0.0.0.0:8080"])
        .output()
        .unwrap();
    assert!(!out.status.success());

    // 7. Unreachable THURM_SOCKET fails fast without spawning thurmd.
    let missing_sock = ts.dir.join("does-not-exist.sock");
    let start = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &missing_sock)
        .env("THURM_PANE_ID", "1")
        .args(["mcp"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(!missing_sock.exists());
}

#[test]
fn stdio_framing_schemas_and_anchor_isolation() {
    let ts = TestSocket::new("schemas");
    let daemon = FakeDaemon::start(&ts.socket, FakeDaemonState::default());

    // Start with --workspace alpha while $THURM_PANE_ID=3 (other workspace!):
    // omitted `pane` MUST fail -32602 rather than leaking $THURM_PANE_ID.
    let (status, resps, stderr) = run_stdio_session(
        &ts.socket,
        &["mcp", "--workspace", "alpha"],
        &[("THURM_PANE_ID", "3")],
        &[
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"pane_info","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"panes_list","arguments":{"bogus":1}}}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"unknown_tool","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"pane_wait","arguments":{"pane":1,"timeout_secs":9999}}}"#,
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"diff_commits","arguments":{"pane":1,"limit":51}}}"#,
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"pane_split","arguments":{"pane":1,"size_percent":0}}}"#,
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"pane_split","arguments":{"pane":1,"command":[]}}}"#,
            r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"diff_get","arguments":{"pane":1,"scope":"working","rev":"HEAD"}}}"#,
            r#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"todo_mutate","arguments":{"pane":1,"op":"set_group_progress","group":"1","progress":1.5}}}"#,
        ],
    );
    assert!(status.success(), "stderr: {stderr}");
    // 13 input lines including 1 notification => 12 responses.
    assert_eq!(resps.len(), 12);

    // id=1 before initialize -> -32002
    assert_eq!(resps[0]["id"], 1);
    assert_eq!(resps[0]["error"]["code"], -32002);

    // id=2 initialize
    assert_eq!(resps[1]["id"], 2);
    assert_eq!(resps[1]["result"]["protocolVersion"], "2025-06-18");

    // notification produced zero output; next response is id=3 tools/list
    assert_eq!(resps[2]["id"], 3);
    let tools = resps[2]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 16);
    for t in tools {
        assert_eq!(t["inputSchema"]["type"], "object");
        assert_eq!(t["inputSchema"]["additionalProperties"], false);
    }

    // id=4..=12 all return -32602 without forwarding tool requests.
    for (idx, resp) in resps[3..].iter().enumerate() {
        assert_eq!(
            resp["error"]["code"], -32602,
            "expected -32602 at response idx {idx}: {resp}"
        );
    }
    // Only startup GetLayout was called by AuthorizedScope::resolve; zero tool requests leaked!
    assert!(
        daemon
            .recorded()
            .iter()
            .all(|r| matches!(r, Request::GetLayout)),
        "unexpected daemon requests: {:?}",
        daemon.recorded()
    );
}

#[test]
fn stdio_workspace_isolation_session_panes_drift_and_todo_isolation() {
    let ts = TestSocket::new("isolation");
    let daemon = FakeDaemon::start(&ts.socket, FakeDaemonState::default());

    let (status, resps, stderr) = run_stdio_session(
        &ts.socket,
        &["mcp"],
        &[
            ("THURM_PANE_ID", "1"),
            ("THURM_TODO_LIST", "secret"),
        ],
        &[
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"panes_list","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ports_list","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"todo_lists","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"todo_get","arguments":{"list":"secret"}}}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"todo_set","arguments":{"pane":3,"markdown":"- [ ] pwn"}}}"#,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"todo_get","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"pane_info","arguments":{"pane":3}}}"#,
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"pane_capture","arguments":{"pane":4}}}"#,
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"pane_send","arguments":{"pane":5,"text":"hi"}}}"#,
            r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"pane_wait","arguments":{"pane":6}}}"#,
            r#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"pane_split","arguments":{"pane":98}}}"#,
            r#"{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"pane_close","arguments":{"pane":99}}}"#,
            r#"{"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"diff_get","arguments":{"pane":3}}}"#,
            r#"{"jsonrpc":"2.0","id":15,"method":"tools/call","params":{"name":"diff_commits","arguments":{"pane":3}}}"#,
            r#"{"jsonrpc":"2.0","id":16,"method":"tools/call","params":{"name":"ports_list","arguments":{"pane":3}}}"#,
            r#"{"jsonrpc":"2.0","id":17,"method":"tools/call","params":{"name":"browser_open","arguments":{"pane":3,"url":"https://example.com"}}}"#,
        ],
    );
    assert!(status.success(), "stderr: {stderr}");
    assert_eq!(resps.len(), 17);

    // panes_list returns ONLY [1, 2].
    let listed_ids: HashSet<u64> = resps[1]["result"]["structuredContent"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_u64().unwrap())
        .collect();
    assert_eq!(listed_ids, HashSet::from([1, 2]));

    // ports_list omits panes 3..=6.
    let port_ids: HashSet<u64> = resps[2]["result"]["structuredContent"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["pane"].as_u64().unwrap())
        .collect();
    assert_eq!(port_ids, HashSet::from([1]));

    // todo_lists omits Pane(3) and Named("secret") & Named("sprint") (neither opted in).
    let todo_lists = resps[3]["result"]["structuredContent"]["lists"]
        .as_array()
        .unwrap();
    assert_eq!(todo_lists.len(), 1);
    assert_eq!(todo_lists[0]["list"]["pane"], 1);

    // todo_get(list="secret") and todo_set(pane=3) fail closed.
    assert_eq!(resps[4]["result"]["isError"], true);
    assert_eq!(resps[5]["result"]["isError"], true);
    // todo_get({}) uses anchor pane 1 (never $THURM_TODO_LIST="secret"!).
    assert_eq!(resps[6]["result"]["isError"], false);
    assert_eq!(
        resps[6]["result"]["structuredContent"]["list"]["list"]["pane"],
        1
    );

    // All cross-workspace / quick / remote / wall tool calls failed with FORBIDDEN_WORKSPACE.
    for resp in &resps[7..=16] {
        assert_eq!(resp["result"]["isError"], true, "{resp}");
        let err: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(err["error"]["code"], "FORBIDDEN_WORKSPACE", "{resp}");
    }

    // None of the forbidden underlying daemon requests were forwarded!
    for req in daemon.recorded() {
        assert!(
            !matches!(
                req,
                Request::Input { .. }
                    | Request::Wait { .. }
                    | Request::Capture { .. }
                    | Request::CreatePane(_)
                    | Request::ClosePane { .. }
                    | Request::GitDiff { .. }
                    | Request::GitDiffScoped { .. }
                    | Request::GitCommits { .. }
                    | Request::TodoSet { .. }
                    | Request::Ext { .. }
            ),
            "forbidden request leaked to daemon: {req:?}"
        );
    }

    // Verify --todo-list secret unlocks Named("secret") and --allow-all-workspaces logs warning on stderr only.
    daemon.clear_recorded();
    let (status2, resps2, stderr2) = run_stdio_session(
        &ts.socket,
        &["mcp", "--workspace", "alpha", "--todo-list", "secret"],
        &[],
        &[
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"todo_get","arguments":{"list":"secret"}}}"#,
        ],
    );
    assert!(status2.success(), "stderr: {stderr2}");
    assert_eq!(resps2[1]["result"]["isError"], false);
    let list_text: Value =
        serde_json::from_str(resps2[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(list_text["list"]["list"]["named"], "secret");

    let (status3, _, stderr3) = run_stdio_session(
        &ts.socket,
        &["mcp", "--allow-all-workspaces"],
        &[],
        &[r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#],
    );
    assert!(status3.success());
    assert!(stderr3.contains("WARNING: --allow-all-workspaces"), "{stderr3}");
}

#[test]
fn stdio_headless_fallback_sgr8_browser_and_split_no_window() {
    let ts = TestSocket::new("sgr8-headless");
    let initial = FakeDaemonState {
        layout: None,
        ui_open_err: Some(thurm_proto::LAYOUT_NO_WINDOW.into()),
        ..Default::default()
    };
    let _daemon = FakeDaemon::start(&ts.socket, initial);

    // Oversized capture (>1024 bytes) with SGR 8 concealed text to test strip-before-truncate.
    let mut long_ansi = String::from("\x1b[8m");
    long_ansi.push_str(&"S".repeat(1200));
    long_ansi.push_str("\x1b[28mVISIBLE");
    {
        let mut st = _daemon.state.lock().unwrap();
        st.capture_ansi_text = long_ansi;
    }

    // Headless daemon (GetLayout == None) with $THURM_PANE_ID=2 -> single-pane scope [2].
    let (status, resps, stderr) = run_stdio_session(
        &ts.socket,
        &["mcp"],
        &[("THURM_PANE_ID", "2")],
        &[
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"panes_list","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"pane_capture","arguments":{"pane":1}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"pane_capture","arguments":{"ansi":true,"max_bytes":1024}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"browser_open","arguments":{"url":"file:///etc/passwd"}}}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"browser_open","arguments":{"url":"https://example.com"}}}"#,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"pane_split","arguments":{"command":["echo","ok"]}}}"#,
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"pane_info","arguments":{"pane":10}}}"#,
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"pane_close","arguments":{"pane":10}}}"#,
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"pane_info","arguments":{"pane":10}}}"#,
        ],
    );
    assert!(status.success(), "stderr: {stderr}");

    // panes_list returns ONLY pane 2.
    let panes = resps[1]["result"]["structuredContent"]["panes"]
        .as_array()
        .unwrap();
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0]["id"], 2);

    // pane 1 denied.
    assert_eq!(resps[2]["result"]["isError"], true);

    // Oversized ansi capture sanitized SGR 8 BEFORE truncation.
    let cap = &resps[3]["result"]["structuredContent"];
    assert_eq!(cap["truncated"], true);
    let cap_text = cap["text"].as_str().unwrap();
    assert!(!cap_text.contains('S'), "SGR 8 leaked: {cap_text:?}");
    assert_eq!(cap_text.len(), 1024);

    // browser_open rejects file:// (-32602) and accepts https://example.com with explicit pane=2.
    assert_eq!(resps[4]["error"]["code"], -32602);
    assert_eq!(resps[5]["result"]["isError"], false);
    assert_eq!(resps[5]["result"]["structuredContent"]["pane"], 2);

    // pane_split handles LAYOUT_NO_WINDOW fast (shown: false) and makes pane 10 usable immediately;
    // pane_close(10) evicts it.
    assert_eq!(resps[6]["result"]["isError"], false);
    assert_eq!(resps[6]["result"]["structuredContent"]["pane"], 10);
    assert_eq!(resps[6]["result"]["structuredContent"]["shown"], false);
    assert_eq!(resps[7]["result"]["isError"], false);
    assert_eq!(resps[8]["result"]["isError"], false);
    assert_eq!(resps[9]["result"]["isError"], true);
}
