use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};
use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

struct TestEnv {
    dir: PathBuf,
    socket: PathBuf,
    xdg_runtime: PathBuf,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("thb-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let xdg_runtime = dir.join("run");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&xdg_runtime)
            .unwrap();
        let socket = dir.join("s.sock");
        Self {
            dir,
            socket,
            xdg_runtime,
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct TestDaemon {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<Vec<(String, Value)>>>,
}

impl TestDaemon {
    fn start(
        listener: UnixListener,
        handler: impl Fn(&str, Value) -> Result<Value, String> + Send + 'static,
    ) -> Self {
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut calls = Vec::new();
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
                            let result = match env.request {
                                Request::Hello { .. } => Ok(Response::Hello {
                                    version: thurm_proto::PROTOCOL_VERSION,
                                    daemon_pid: std::process::id(),
                                    restored: false,
                                    build: thurm_proto::BUILD.into(),
                                    capabilities: thurm_proto::CAPABILITIES
                                        .iter()
                                        .map(|s| (*s).to_owned())
                                        .collect(),
                                }),
                                Request::Ext { method, params } => {
                                    let parsed: Value =
                                        serde_json::from_str(&params).unwrap_or(Value::Null);
                                    calls.push((method.clone(), parsed.clone()));
                                    handler(&method, parsed)
                                        .map(|v| Response::Text(v.to_string()))
                                }
                                other => Err(format!("unexpected request: {other:?}")),
                            };
                            codec::write_message(
                                &mut stream,
                                &ServerMessage::Response { id: env.id, result },
                            )
                            .unwrap();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            calls
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> Vec<(String, Value)> {
        self.stop.store(true, Ordering::Release);
        self.handle.take().unwrap().join().unwrap()
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn thurm_cmd(env: &TestEnv) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_thurm"));
    cmd.env("THURM_SOCKET", &env.socket)
        .env("XDG_RUNTIME_DIR", &env.xdg_runtime)
        .env("THURM_PANE_ID", "42");
    cmd
}

#[test]
fn browser_open_navigate_reload_list_and_close_roundtrip() {
    // 1. `thurm browser open` with split + reuse + plain output.
    {
        let env = TestEnv::new("open-plain");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = TestDaemon::start(listener, |method, params| {
            assert_eq!(method, "browser.open");
            assert_eq!(params["url"], "http://localhost:5173/app");
            assert_eq!(params["pane"], 42);
            assert_eq!(params["split"], "right");
            assert_eq!(params["reuse"], true);
            Ok(json!({
                "id": "b-1",
                "url": "http://localhost:5173/app",
                "logical_url": "http://localhost:5173/app",
                "mode": "split",
                "minimized": false,
                "pane": 42
            }))
        });
        let out = thurm_cmd(&env)
            .args([
                "browser",
                "open",
                "HTTP://localhost:5173/app",
                "--split",
                "right",
                "--reuse",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "b-1\n");
        let calls = srv.finish();
        assert_eq!(calls.len(), 1);
    }

    // 2. `thurm browser open --json` with float + frame + minimized + background.
    {
        let env = TestEnv::new("open-json");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = TestDaemon::start(listener, |method, params| {
            assert_eq!(method, "browser.open");
            assert_eq!(params["id"], "card-1");
            assert_eq!(params["pane"], 9);
            assert_eq!(params["float"], true);
            assert_eq!(params["minimized"], true);
            assert_eq!(params["background"], true);
            assert_eq!(params["frame"], json!([0.1, 0.2, 0.5, 0.6]));
            Ok(json!({
                "id": "card-1",
                "url": "https://example.com",
                "logical_url": "https://example.com",
                "mode": "float",
                "minimized": true,
                "pane": 9
            }))
        });
        let out = thurm_cmd(&env)
            .args([
                "--json",
                "browser",
                "open",
                "https://example.com",
                "--id",
                "card-1",
                "--pane",
                "9",
                "--float",
                "--minimized",
                "--frame",
                "0.1,0.2,0.5,0.6",
                "--background",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(parsed["id"], "card-1");
        assert_eq!(parsed["minimized"], true);
        assert_eq!(srv.finish().len(), 1);
    }

    // 3. `navigate` (`go` alias), `reload --hard`, `close`, and `list` (plain sanitizing bidi).
    {
        let env = TestEnv::new("nav-reload-list-close");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = TestDaemon::start(listener, |method, params| match method {
            "browser.navigate" => {
                assert_eq!(params["id"], "b-1");
                assert_eq!(params["url"], "https://example.org/next");
                Ok(json!({ "id": "b-1", "url": "https://example.org/next" }))
            }
            "browser.reload" => {
                assert_eq!(params["id"], "b-1");
                assert_eq!(params["hard"], true);
                Ok(json!({ "id": "b-1" }))
            }
            "browser.list" => Ok(json!([
                {
                    "id": "b-1",
                    "mode": "float",
                    "minimized": true,
                    "host": "devbox",
                    "pane": 42,
                    "logical_url": "http://localhost:5173",
                    "title": "App\u{202E}Title\nLine"
                }
            ])),
            "browser.close" => {
                assert_eq!(params["id"], "b-1");
                Ok(json!({ "closed": true }))
            }
            other => panic!("unexpected {other}"),
        });

        let nav = thurm_cmd(&env)
            .args(["browser", "go", "--id", "b-1", "HTTPS://example.org/next"])
            .output()
            .unwrap();
        assert!(nav.status.success());

        let rel = thurm_cmd(&env)
            .args(["browser", "--id", "b-1", "reload", "--hard"])
            .output()
            .unwrap();
        assert!(rel.status.success());

        let list = thurm_cmd(&env).args(["browser", "list"]).output().unwrap();
        assert!(list.status.success());
        let text = String::from_utf8_lossy(&list.stdout);
        assert!(text.contains("ID") && text.contains("MODE") && text.contains("TITLE"));
        assert!(text.contains("float(min)") && text.contains("devbox"));
        assert!(!text.contains('\u{202E}'), "bidi char must be escaped");
        assert!(text.contains("\\u{202E}"), "{text}");

        let close = thurm_cmd(&env)
            .args(["browser", "close", "--id", "b-1"])
            .output()
            .unwrap();
        assert!(close.status.success());

        let calls = srv.finish();
        assert_eq!(calls.len(), 4);
    }
}

#[test]
fn browser_validation_rejects_bad_urls_ids_and_conflicts_before_rpc() {
    for (name, args) in [
        ("js-url", vec!["browser", "open", "javascript:alert(1)"]),
        ("file-url", vec!["browser", "open", "file:///etc/passwd"]),
        (
            "octal-ipv4",
            vec!["browser", "navigate", "http://0177.0.0.1:3000"],
        ),
        (
            "bidi-smuggle",
            vec!["browser", "open", "http://localhost:3000/%E2%80%AE"],
        ),
        (
            "bad-id",
            vec!["browser", "reload", "--id", "bad id with spaces"],
        ),
        (
            "split-float",
            vec![
                "browser",
                "open",
                "http://localhost:3000",
                "--split",
                "right",
                "--float",
            ],
        ),
        (
            "tab-minimized",
            vec![
                "browser",
                "open",
                "http://localhost:3000",
                "--tab",
                "--minimized",
            ],
        ),
        (
            "dash-json",
            vec!["--json", "browser", "screenshot", "-o", "-"],
        ),
        ("wait-empty", vec!["browser", "wait"]),
        (
            "click-ctrl",
            vec!["browser", "click", "button\n.evil"],
        ),
    ] {
        let env = TestEnv::new(name);
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = TestDaemon::start(listener, |_, _| Ok(Value::Null));
        let out = thurm_cmd(&env).args(&args).output().unwrap();
        assert!(!out.status.success(), "{name} unexpectedly succeeded");
        let calls = srv.finish();
        assert!(
            calls.is_empty(),
            "{name} should fail client-side without calling daemon: {calls:?}"
        );
    }
}

#[test]
fn browser_screenshot_writes_private_default_atomic_output_and_stdout() {
    let png_payload = b"\x89PNG\r\n\x1a\nfake-png-body";
    let b64 = base64::engine::general_purpose::STANDARD.encode(png_payload);

    // 1. Default output (no `-o`) lands in private runtime screenshots dir with mode 0600.
    {
        let env = TestEnv::new("shot-default");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let b64_clone = b64.clone();
        let srv = TestDaemon::start(listener, move |method, params| {
            assert_eq!(method, "browser.screenshot");
            assert_eq!(params["selector"], "#hero");
            assert_eq!(params["full_page"], true);
            Ok(json!({
                "png_base64": b64_clone,
                "width": 800,
                "height": 600,
                "id": "b-1",
                "url": "http://localhost:5173/"
            }))
        });

        let out = thurm_cmd(&env)
            .args(["browser", "screenshot", "--selector", "#hero", "--full-page"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let path_str = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let saved = PathBuf::from(&path_str);
        assert!(saved.starts_with(&env.xdg_runtime), "{path_str}");
        assert!(path_str.contains("screenshots/shot-"), "{path_str}");
        assert_eq!(std::fs::read(&saved).unwrap(), png_payload);
        assert_eq!(
            std::fs::symlink_metadata(&saved)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let shots_dir = saved.parent().unwrap();
        assert_eq!(
            std::fs::symlink_metadata(shots_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(srv.finish().len(), 1);
    }

    // 2. `-o PATH --json` writes atomically without following symlinks and prints metadata JSON.
    {
        let env = TestEnv::new("shot-out-json");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let b64_clone = b64.clone();
        let srv = TestDaemon::start(listener, move |_, _| {
            Ok(json!({
                "png_base64": b64_clone,
                "width": 640,
                "height": 480,
                "id": "b-2",
                "url": "https://example.com"
            }))
        });
        let secret = env.dir.join("untouched.txt");
        std::fs::write(&secret, b"secret").unwrap();
        let target = env.dir.join("capture.png");
        std::os::unix::fs::symlink(&secret, &target).unwrap();

        let out = thurm_cmd(&env)
            .args([
                "--json",
                "browser",
                "screenshot",
                "-o",
                target.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(std::fs::read(&secret).unwrap(), b"secret");
        assert!(!std::fs::symlink_metadata(&target).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), png_payload);
        let meta: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(meta["path"], target.to_string_lossy().as_ref());
        assert_eq!(meta["width"], 640);
        assert_eq!(meta["height"], 480);
        assert_eq!(meta["id"], "b-2");
        assert_eq!(srv.finish().len(), 1);
    }

    // 3. `-o -` with piped stdout outputs raw PNG bytes.
    {
        let env = TestEnv::new("shot-stdout");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let b64_clone = b64.clone();
        let srv = TestDaemon::start(listener, move |_, _| {
            Ok(json!({
                "png_base64": b64_clone,
                "width": 100,
                "height": 100,
                "id": "b-1",
                "url": "http://localhost:3000"
            }))
        });
        let out = thurm_cmd(&env)
            .args(["browser", "screenshot", "-o", "-"])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, png_payload);
        assert_eq!(srv.finish().len(), 1);
    }

    // 4. Oversized PNG (> 5 MiB) is rejected.
    {
        let env = TestEnv::new("shot-oversized");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let huge_b64 = base64::engine::general_purpose::STANDARD
            .encode(vec![0u8; 5 * 1024 * 1024 + 1]);
        let srv = TestDaemon::start(listener, move |_, _| {
            Ok(json!({
                "png_base64": huge_b64,
                "width": 1000,
                "height": 1000,
                "id": "b-1",
                "url": "http://localhost:3000"
            }))
        });
        let out = thurm_cmd(&env)
            .args(["browser", "screenshot", "-o", "-"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert_eq!(srv.finish().len(), 1);
    }
}

#[test]
fn browser_console_network_eval_click_and_wait_exit_124() {
    // 1. Console & Network formatting + Eval inline and stdin (bounded 64 KiB).
    {
        let env = TestEnv::new("inspect");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = TestDaemon::start(listener, |method, params| match method {
            "browser.console" => {
                assert_eq!(params["level"], "error");
                assert_eq!(params["limit"], 10);
                assert_eq!(params["clear"], true);
                Ok(json!({
                    "entries": [
                        { "level": "error", "message": "Boom", "source": "app.js", "line": 12 }
                    ]
                }))
            }
            "browser.network" => {
                assert_eq!(params["status"], "5xx");
                assert_eq!(params["failed"], true);
                Ok(json!({
                    "entries": [
                        {
                            "method": "POST",
                            "status": 502,
                            "durationMs": 41,
                            "resourceType": "fetch",
                            "url": "http://localhost:5173/api",
                            "error": "Bad Gateway"
                        }
                    ]
                }))
            }
            "browser.eval" => {
                assert_eq!(params["script"], "1 + 1");
                Ok(json!({ "value": 2, "type": "number" }))
            }
            "browser.click" => {
                assert_eq!(params["selector"], "button.go");
                assert_eq!(params["timeout_ms"], 2500);
                Ok(json!({ "clicked": true, "tag": "BUTTON", "selector": "button.go" }))
            }
            other => panic!("unexpected {other}"),
        });

        let con = thurm_cmd(&env)
            .args(["browser", "console", "--level", "error", "--limit", "10", "--clear"])
            .output()
            .unwrap();
        assert!(con.status.success());
        assert_eq!(
            String::from_utf8_lossy(&con.stdout),
            "[ERROR] Boom (app.js:12)\n"
        );

        let net = thurm_cmd(&env)
            .args(["browser", "network", "--status", "5xx", "--failed"])
            .output()
            .unwrap();
        assert!(net.status.success());
        assert_eq!(
            String::from_utf8_lossy(&net.stdout),
            "POST 502 41ms fetch http://localhost:5173/api [Bad Gateway]\n"
        );

        let mut child = thurm_cmd(&env)
            .args(["--json", "browser", "eval", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"1 + 1").unwrap();
        let ev = child.wait_with_output().unwrap();
        assert!(ev.status.success());
        let ev_json: Value = serde_json::from_slice(&ev.stdout).unwrap();
        assert_eq!(ev_json, json!({ "value": 2, "type": "number" }));

        let clk = thurm_cmd(&env)
            .args(["browser", "click", "--timeout", "2.5", "button.go"])
            .output()
            .unwrap();
        assert!(clk.status.success());
        assert_eq!(srv.finish().len(), 4);
    }

    // 2. `eval -` rejects stdin > 64 KiB before RPC.
    {
        let env = TestEnv::new("eval-too-big");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = TestDaemon::start(listener, |_, _| Ok(Value::Null));
        let mut child = thurm_cmd(&env)
            .args(["browser", "eval", "-"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&vec![b'x'; 65_537])
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("64 KiB"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(srv.finish().is_empty());
    }

    // 3. `browser wait` returns 0 on satisfied, 124 on timed_out: true, and 124 on daemon timeout error.
    {
        let env = TestEnv::new("wait-codes");
        let listener = UnixListener::bind(&env.socket).unwrap();
        let srv = TestDaemon::start(listener, |_method, params| match params.get("selector").and_then(Value::as_str) {
            Some("#ok") => Ok(json!({ "satisfied": true, "url": "http://localhost:3000", "title": "Ok" })),
            Some("#slow") => Ok(json!({ "satisfied": false, "timed_out": true })),
            Some("#hang") => Err("the app did not answer".into()),
            other => panic!("unexpected {other:?}"),
        });

        let ok = thurm_cmd(&env)
            .args(["browser", "wait", "--selector", "#ok", "--visible", "-t", "5"])
            .output()
            .unwrap();
        assert_eq!(ok.status.code(), Some(0));

        let slow = thurm_cmd(&env)
            .args(["browser", "wait", "--selector", "#slow", "-t", "1"])
            .output()
            .unwrap();
        assert_eq!(slow.status.code(), Some(124));

        let hang = thurm_cmd(&env)
            .args(["--json", "browser", "wait", "--selector", "#hang", "-t", "1"])
            .output()
            .unwrap();
        assert_eq!(hang.status.code(), Some(124));
        let hang_json: Value = serde_json::from_slice(&hang.stdout).unwrap();
        assert_eq!(hang_json["timed_out"], true);

        assert_eq!(srv.finish().len(), 3);
    }
}

#[test]
fn browser_open_address_bar_flags() {
    let env = TestEnv::new("open-address-bar-flags");
    let listener = UnixListener::bind(&env.socket).unwrap();
    let srv = TestDaemon::start(listener, |method, params| {
        assert_eq!(method, "browser.open");
        let hide = params.get("hide_address_bar").and_then(Value::as_bool);
        Ok(json!({
            "id": params.get("id").and_then(Value::as_str).unwrap_or("b-1"),
            "url": params["url"],
            "logical_url": params["url"],
            "mode": "split",
            "minimized": false,
            "hide_address_bar": hide.unwrap_or(false),
        }))
    });

    // Default omits hide_address_bar from RPC params.
    let out_default = thurm_cmd(&env)
        .args(["browser", "open", "http://localhost:5173/a", "--id", "b-def"])
        .output()
        .unwrap();
    assert!(out_default.status.success());

    // --hide-address-bar sends true.
    let out_hide = thurm_cmd(&env)
        .args([
            "--json",
            "browser",
            "open",
            "http://localhost:5173/b",
            "--id",
            "b-hide",
            "--hide-address-bar",
        ])
        .output()
        .unwrap();
    assert!(out_hide.status.success());
    let parsed_hide: Value = serde_json::from_slice(&out_hide.stdout).unwrap();
    assert_eq!(parsed_hide["hide_address_bar"], true);

    // --show-address-bar sends false (for overriding reused surfaces).
    let out_show = thurm_cmd(&env)
        .args([
            "browser",
            "open",
            "http://localhost:5173/b",
            "--id",
            "b-hide",
            "--reuse",
            "--show-address-bar",
        ])
        .output()
        .unwrap();
    assert!(out_show.status.success());

    // Combining --hide-address-bar and --show-address-bar fails locally before RPC.
    let out_conflict = thurm_cmd(&env)
        .args([
            "browser",
            "open",
            "http://localhost:5173/c",
            "--hide-address-bar",
            "--show-address-bar",
        ])
        .output()
        .unwrap();
    assert!(!out_conflict.status.success());

    let calls = srv.finish();
    assert_eq!(calls.len(), 3);
    assert!(calls[0].1.get("hide_address_bar").is_none());
    assert_eq!(calls[1].1["hide_address_bar"], true);
    assert_eq!(calls[2].1["hide_address_bar"], false);
}
