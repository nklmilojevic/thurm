use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use thurm_proto::{CAP_REPLAY, Envelope, ReplayCast, Request, Response, ServerMessage, codec};

struct TestEnv {
    dir: PathBuf,
    socket: PathBuf,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("thurm-cli-replay-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("daemon.sock");
        Self { dir, socket }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn spawn_fake_daemon(
    listener: UnixListener,
    with_replay_cap: bool,
    export_response: Result<Response, String>,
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
                        .filter(|&&c| with_replay_cap || c != CAP_REPLAY)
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
                req @ Request::ExportReplay { .. } => {
                    requests.push(req);
                    export_response.clone()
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

fn assert_valid_asciicast_v2(cast: &str) {
    let mut lines = cast.lines();
    let header_line = lines.next().expect("missing asciicast header");
    let header: serde_json::Value = serde_json::from_str(header_line).expect("invalid header JSON");
    assert_eq!(header["version"], 2);
    assert!(header["width"].as_u64().unwrap_or(0) > 0);
    assert!(header["height"].as_u64().unwrap_or(0) > 0);

    let mut prev_dt = -1.0_f64;
    for ev_line in lines {
        let ev: serde_json::Value = serde_json::from_str(ev_line).expect("invalid event JSON");
        let arr = ev.as_array().expect("event must be JSON array");
        assert_eq!(arr.len(), 3);
        let dt = arr[0].as_f64().expect("event timestamp must be f64");
        assert!(
            dt >= 0.0 && dt >= prev_dt,
            "non-monotonic dt: {dt} < {prev_dt}"
        );
        prev_dt = dt;
        let kind = arr[1].as_str().expect("event type must be string");
        assert!(matches!(kind, "o" | "r" | "i"), "unexpected kind: {kind}");
        assert!(arr[2].is_string(), "event payload must be string");
    }
}

#[test]
fn replay_export_writes_valid_0600_cast_and_json() {
    use std::os::unix::fs::PermissionsExt;

    let sample_cast = concat!(
        "{\"version\":2,\"width\":100,\"height\":30,\"timestamp\":1700000000,\"title\":\"zsh\",\"env\":{\"TERM\":\"xterm-256color\"}}\n",
        "[0.01,\"o\",\"hello world\\r\\n\"]\n",
        "[0.05,\"r\",\"120x40\"]\n",
        "[0.10,\"o\",\"ACCESS_TOKEN=[REDACTED]\\r\\n\"]\n",
    );

    // 1. Explicit file output (`0o600` mode, valid asciicast v2, tightens existing `0o644` regular file).
    {
        let env = TestEnv::new("file");
        let out_path = env.dir.join("session.cast");
        std::fs::write(&out_path, "stale").unwrap();
        std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(
            listener,
            true,
            Ok(Response::ReplayCast(ReplayCast {
                pane: 7,
                cast: sample_cast.to_owned(),
                truncated: false,
            })),
        );
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["--json", "replay", "export", "--pane", "7", "--output"])
            .arg(&out_path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "replay export failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reqs = srv.join().unwrap();
        assert!(matches!(
            reqs.as_slice(),
            [Request::ExportReplay { pane: 7 }]
        ));

        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(parsed["pane"], 7);
        assert_eq!(parsed["path"], out_path.display().to_string());
        assert_eq!(parsed["bytes"], sample_cast.len());
        assert_eq!(parsed["truncated"], false);
        assert!(parsed.get("cast").is_none());

        let meta = std::fs::symlink_metadata(&out_path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let content = std::fs::read_to_string(&out_path).unwrap();
        assert_eq!(content, sample_cast);
        assert_valid_asciicast_v2(&content);
    }

    // 2. Default output filename (`pane-<id>-<unix>.cast` in cwd) via `$THURM_PANE_ID`.
    {
        let env = TestEnv::new("default-name");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(
            listener,
            true,
            Ok(Response::ReplayCast(ReplayCast {
                pane: 12,
                cast: sample_cast.to_owned(),
                truncated: true,
            })),
        );
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .current_dir(&env.dir)
            .env("THURM_SOCKET", &env.socket)
            .env("THURM_PANE_ID", "12")
            .args(["replay", "export"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "default replay export failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reqs = srv.join().unwrap();
        assert!(matches!(
            reqs.as_slice(),
            [Request::ExportReplay { pane: 12 }]
        ));

        let printed = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        assert!(
            printed.starts_with("pane-12-") && printed.ends_with(".cast"),
            "{printed}"
        );
        let written = env.dir.join(&printed);
        let meta = std::fs::symlink_metadata(&written).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&written).unwrap(), sample_cast);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("truncated"),
            "expected truncation notice on stderr"
        );
    }

    // 3. Stdout (`-o -`) in plain mode and `--json` mode.
    {
        let env = TestEnv::new("stdout-plain");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(
            listener,
            true,
            Ok(Response::ReplayCast(ReplayCast {
                pane: 5,
                cast: sample_cast.to_owned(),
                truncated: false,
            })),
        );
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["replay", "export", "-p", "5", "-o", "-"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let _ = srv.join().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout, sample_cast);
        assert_valid_asciicast_v2(&stdout);
    }
    {
        let env = TestEnv::new("stdout-json");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(
            listener,
            true,
            Ok(Response::ReplayCast(ReplayCast {
                pane: 5,
                cast: sample_cast.to_owned(),
                truncated: true,
            })),
        );
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["--json", "replay", "export", "-p", "5", "-o", "-"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let _ = srv.join().unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(parsed["pane"], 5);
        assert_eq!(parsed["path"], "-");
        assert_eq!(parsed["bytes"], sample_cast.len());
        assert_eq!(parsed["truncated"], true);
        assert_eq!(parsed["cast"], sample_cast);
    }
}

#[test]
fn replay_export_refuses_symlinks_non_regular_files_and_errors_cleanly() {
    let sample_cast = "{\"version\":2,\"width\":80,\"height\":24}\n[0.01,\"o\",\"ok\"]\n";

    // 1. Live symlink target is refused and target file stays untouched.
    {
        let env = TestEnv::new("symlink-live");
        let real_target = env.dir.join("real.txt");
        std::fs::write(&real_target, "untouched").unwrap();
        let link = env.dir.join("link.cast");
        std::os::unix::fs::symlink(&real_target, &link).unwrap();

        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(
            listener,
            true,
            Ok(Response::ReplayCast(ReplayCast {
                pane: 3,
                cast: sample_cast.to_owned(),
                truncated: false,
            })),
        );
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["replay", "export", "-p", "3", "-o"])
            .arg(&link)
            .output()
            .unwrap();
        assert!(!out.status.success(), "live symlink must be refused");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("symlink"), "{stderr}");
        assert_eq!(std::fs::read_to_string(&real_target).unwrap(), "untouched");
        let _ = srv.join().unwrap();
    }

    // 2. Dangling symlink target is refused.
    {
        let env = TestEnv::new("symlink-dangling");
        let missing = env.dir.join("missing.txt");
        let link = env.dir.join("dangling.cast");
        std::os::unix::fs::symlink(&missing, &link).unwrap();

        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(
            listener,
            true,
            Ok(Response::ReplayCast(ReplayCast {
                pane: 3,
                cast: sample_cast.to_owned(),
                truncated: false,
            })),
        );
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["replay", "export", "-p", "3", "-o"])
            .arg(&link)
            .output()
            .unwrap();
        assert!(!out.status.success(), "dangling symlink must be refused");
        assert!(!missing.exists());
        let _ = srv.join().unwrap();
    }

    // 3. Directory target is refused.
    {
        let env = TestEnv::new("dir-target");
        let subdir = env.dir.join("subdir");
        std::fs::create_dir(&subdir).unwrap();

        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(
            listener,
            true,
            Ok(Response::ReplayCast(ReplayCast {
                pane: 3,
                cast: sample_cast.to_owned(),
                truncated: false,
            })),
        );
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["replay", "export", "-p", "3", "-o"])
            .arg(&subdir)
            .output()
            .unwrap();
        assert!(!out.status.success(), "directory target must be refused");
        let _ = srv.join().unwrap();
    }

    // 4. Daemon missing pane returns clear error.
    {
        let env = TestEnv::new("missing-pane");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(listener, true, Err("no pane 999".into()));
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["replay", "export", "-p", "999", "-o", "-"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("no pane 999"), "{stderr}");
        let reqs = srv.join().unwrap();
        assert!(matches!(
            reqs.as_slice(),
            [Request::ExportReplay { pane: 999 }]
        ));
    }

    // 5. Older daemon without CAP_REPLAY fails closed before sending ExportReplay.
    {
        let env = TestEnv::new("unsupported-daemon");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = spawn_fake_daemon(listener, false, Ok(Response::Ok));
        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &env.socket)
            .args(["replay", "export", "-p", "3", "-o", "-"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("replay"), "{stderr}");
        let reqs = srv.join().unwrap();
        assert!(
            reqs.is_empty(),
            "must not send ExportReplay when CAP_REPLAY absent"
        );
    }
}
