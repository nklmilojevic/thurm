use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use thurm_proto::{Envelope, PaneInfo, Request, Response, ServerMessage, codec};

struct TestSocket {
    dir: PathBuf,
    socket: PathBuf,
}

impl TestSocket {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("thundo-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s");
        Self { dir, socket }
    }
}

impl Drop for TestSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn spawn_fake_daemon(
    listener: UnixListener,
    with_undo_cap: bool,
    undo_response: Result<Response, String>,
) -> std::thread::JoinHandle<Vec<Request>> {
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut requests = Vec::new();
        while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
            let result = match env.request {
                Request::Hello { .. } => {
                    let capabilities: Vec<String> = thurm_proto::CAPABILITIES
                        .iter()
                        .filter(|&&c| with_undo_cap || c != thurm_proto::CAP_UNDO_CLOSE)
                        .map(|c| (*c).to_owned())
                        .collect();
                    Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: std::process::id(),
                        restored: false,
                        build: thurm_proto::BUILD.into(),
                        capabilities,
                    })
                }
                Request::UndoClose => {
                    requests.push(Request::UndoClose);
                    undo_response.clone()
                }
                req => {
                    requests.push(req);
                    Ok(Response::Ok)
                }
            };
            codec::write_message(&mut stream, &ServerMessage::Response { id: env.id, result })
                .unwrap();
        }
        requests
    })
}

#[test]
fn close_undoable_and_undo_close_cli_roundtrip() {
    // 1. `thurm close --undoable` (default 120s), `--undoable 5` (pane 5!), `--undoable 5 6`, and `--undoable=60`.
    for (name, args, expected) in [
        (
            "default-ttl",
            vec!["close", "--undoable", "-p", "7"],
            Request::ClosePaneUndoable {
                pane: 7,
                undoable_for_secs: 120,
            },
        ),
        (
            "positional-pane-after-undoable",
            vec!["close", "--undoable", "5"],
            Request::ClosePaneUndoable {
                pane: 5,
                undoable_for_secs: 120,
            },
        ),
        (
            "positional-panes-after-undoable",
            vec!["close", "--undoable", "5", "6"],
            Request::ClosePanesUndoable {
                panes: vec![5, 6],
                undoable_for_secs: 120,
            },
        ),
        (
            "explicit-ttl",
            vec!["close", "--undoable=60", "5"],
            Request::ClosePaneUndoable {
                pane: 5,
                undoable_for_secs: 60,
            },
        ),
        (
            "group-ttl",
            vec!["close", "--undoable=45", "3", "4"],
            Request::ClosePanesUndoable {
                panes: vec![3, 4],
                undoable_for_secs: 45,
            },
        ),
        (
            "plain-close",
            vec!["close", "7"],
            Request::ClosePane { pane: 7 },
        ),
    ] {
        let env = TestSocket::new(name);
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(listener, true, Ok(Response::Ok));
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(&args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{name} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reqs = srv.join().unwrap();
        assert_eq!(reqs.len(), 1, "{name}");
        assert_eq!(
            serde_json::to_value(&reqs[0]).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "{name}"
        );
    }

    // 2. Out-of-range TTL fails clearly before/without succeeding.
    for (name, ttl) in [("zero-ttl", "0"), ("over-ttl", "601")] {
        let env = TestSocket::new(name);
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(listener, true, Ok(Response::Ok));
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["close", &format!("--undoable={ttl}"), "-p", "7"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{name} should fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("between 1 and 600"), "{name}: {stderr}");
        let reqs = srv.join().unwrap();
        assert!(reqs.is_empty(), "{name} should not send request");
    }

    // 3. Older daemon without CAP_UNDO_CLOSE fails cleanly for both `--undoable` and `undo-close`.
    for (name, args) in [
        ("legacy-close", vec!["close", "--undoable", "-p", "7"]),
        ("legacy-undo", vec!["undo-close"]),
    ] {
        let env = TestSocket::new(name);
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(listener, false, Ok(Response::Ok));
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(&args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{name} should fail on legacy daemon");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("undo_close"), "{name}: {stderr}");
        let reqs = srv.join().unwrap();
        assert!(reqs.is_empty());
    }

    // 4. `thurm undo-close` plain output and `--json` output.
    let restored = vec![
        PaneInfo {
            id: 11,
            title: "zsh".into(),
            cwd: Some("/tmp".into()),
            alive: true,
            ..Default::default()
        },
        PaneInfo {
            id: 12,
            title: "nvim".into(),
            cwd: Some("/tmp".into()),
            alive: true,
            ..Default::default()
        },
    ];
    {
        let env = TestSocket::new("undo-plain");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(
            listener,
            true,
            Ok(Response::UndoRestored {
                panes: restored.clone(),
            }),
        );
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["undo-close"])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "11\n12\n");
        let reqs = srv.join().unwrap();
        assert!(matches!(reqs.as_slice(), [Request::UndoClose]));
    }
    {
        let env = TestSocket::new("undo-json");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(
            listener,
            true,
            Ok(Response::UndoRestored { panes: restored }),
        );
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["--json", "undo-close"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["id"], 11);
        assert_eq!(arr[0]["title"], "zsh");
        assert_eq!(arr[1]["id"], 12);
        let reqs = srv.join().unwrap();
        assert!(matches!(reqs.as_slice(), [Request::UndoClose]));
    }

    // 5. Empty undo stack exits non-zero with clear message.
    {
        let env = TestSocket::new("undo-empty");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(listener, true, Err("nothing to undo close".into()));
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["undo-close"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("nothing to undo close"), "{stderr}");
        let _ = srv.join().unwrap();
    }
}
