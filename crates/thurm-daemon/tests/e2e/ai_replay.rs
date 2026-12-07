use super::*;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};

fn spawn_mock_ai_server(
    expected_auth: Option<&str>,
) -> (String, Arc<AtomicBool>, std::sync::mpsc::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let saw_secret_leak = Arc::new(AtomicBool::new(false));
    let leak_flag = Arc::clone(&saw_secret_leak);
    let expected_auth = expected_auth.map(str::to_owned);
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();

    std::thread::spawn(move || loop {
        if stop_rx.try_recv().is_ok() {
            break;
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end;
                loop {
                    let n = match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                let content_len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < header_end + content_len {
                    let n = match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    raw.extend_from_slice(&buf[..n]);
                }
                let body =
                    String::from_utf8_lossy(&raw[header_end..header_end + content_len]).into_owned();
                if body.contains("sk-proj-e2e-secret-999999999")
                    || body.contains("e2e-bearer-secret-xyz")
                {
                    leak_flag.store(true, Ordering::SeqCst);
                }
                if let Some(ref want_auth) = expected_auth {
                    let want = format!("authorization: bearer {want_auth}");
                    assert!(
                        head.to_ascii_lowercase().contains(&want),
                        "missing expected auth header in:\n{head}"
                    );
                }

                let req_line = head.lines().next().unwrap_or("");
                let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let sys = parsed["messages"][0]["content"].as_str().unwrap_or("");
                let reply_text = if sys.contains("Respond with exactly one of:") {
                    "no"
                } else if sys.contains("read terminal output") {
                    if req_line.contains("/api/chat") {
                        "Ollama explained the failure."
                    } else {
                        "OpenAI explained the failure."
                    }
                } else if sys.contains("name terminal tabs") {
                    "Fix config issue"
                } else if sys.contains("just finished a turn") {
                    "Checked config and reported error"
                } else {
                    "Needs confirmation"
                };

                let resp_json = if req_line.contains("/api/chat") {
                    serde_json::json!({
                        "message": { "role": "assistant", "content": reply_text }
                    })
                    .to_string()
                } else {
                    serde_json::json!({
                        "choices": [{ "message": { "content": reply_text } }]
                    })
                    .to_string()
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_json.len(),
                    resp_json
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    });

    (format!("http://{addr}"), saw_secret_leak, stop_tx)
}

#[test]
fn pluggable_ai_backends_reload_and_secret_redaction_e2e() {
    let (mock_url, leak_flag, stop_tx) = spawn_mock_ai_server(Some("e2e-bearer-secret-xyz"));
    let env = Env::new("ai-pluggable");
    std::fs::write(
        env.dir.join("config/config.toml"),
        format!(
            "[terminal]\nshell = [\"/bin/sh\"]\n[ai]\nenabled = true\nprovider = \"ollama\"\nendpoint = \"{mock_url}\"\nmodel = \"llama3.2\"\napi_key_env = \"THURM_TEST_AI_KEY\"\n"
        ),
    )
    .unwrap();
    let _d = env.spawn(
        {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_thurmd"));
            cmd.env("THURM_TEST_AI_KEY", "e2e-bearer-secret-xyz");
            cmd
        },
        &[],
    );
    let (c, _rx) = env.connect();
    let pane = create(&c, &env.dir);

    c.request(Request::Input {
        pane,
        data: br"printf '\033]133;A\007$ \033]133;B\007echo fail sk-proj-e2e-secret-999999999 e2e-bearer-secret-xyz\r\n\033]133;A\007$ \033]133;B\007'"
            .iter()
            .copied()
            .chain(*b"\r")
            .collect(),
    })
    .unwrap();
    wait_match(&c, pane, r"sk-proj-e2e-secret-999999999");
    std::thread::sleep(Duration::from_millis(300));

    match c.request(Request::Explain { pane }).unwrap() {
        Response::Text(t) => assert_eq!(t, "Ollama explained the failure."),
        other => panic!("{other:?}"),
    }

    // Reload config to switch provider to `mlx` -> `/v1/chat/completions`.
    std::fs::write(
        env.dir.join("config/config.toml"),
        format!(
            "[terminal]\nshell = [\"/bin/sh\"]\n[ai]\nenabled = true\nprovider = \"mlx\"\nendpoint = \"{mock_url}/v1\"\nmodel = \"mlx-qwen\"\napi_key_env = \"THURM_TEST_AI_KEY\"\n"
        ),
    )
    .unwrap();
    c.request(Request::ReloadConfig).unwrap();
    match c.request(Request::Explain { pane }).unwrap() {
        Response::Text(t) => assert_eq!(t, "OpenAI explained the failure."),
        other => panic!("{other:?}"),
    }
    assert!(!leak_flag.load(Ordering::SeqCst), "raw secret leaked to AI server");
    let _ = stop_tx.send(());
}

#[test]
fn http_timeout_and_redirect_do_not_hang_daemon_or_latch_unavailable() {
    // Redirect listener (302) -> rejected without following.
    let redir_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let redir_addr = redir_listener.local_addr().unwrap();
    let redir_thread = std::thread::spawn(move || {
        if let Ok((mut s, _)) = redir_listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let _ = s.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: https://evil.example/leak\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });

    // Stalled listener -> times out after `timeout_secs = 2` without hanging Ping/ReloadConfig.
    let stall_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stall_addr = stall_listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    let stall_thread = std::thread::spawn(move || {
        if let Ok((s, _)) = stall_listener.accept() {
            let _ = accepted_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
            drop(s);
        }
    });

    let env = Env::new("ai-timeout-redir");
    std::fs::write(
        env.dir.join("config/config.toml"),
        format!(
            "[terminal]\nshell = [\"/bin/sh\"]\n[ai]\nenabled = true\nprovider = \"openai_compatible\"\nendpoint = \"http://{redir_addr}\"\nmodel = \"gpt\"\ntimeout_secs = 2\n"
        ),
    )
    .unwrap();
    let _d = env.start();
    let (c, _rx) = env.connect();
    let pane = create(&c, &env.dir);
    c.request(Request::Input {
        pane,
        data: br"printf '\033]133;A\007$ \033]133;B\007echo hi\r\n\033]133;A\007$ \033]133;B\007'"
            .iter()
            .copied()
            .chain(*b"\r")
            .collect(),
    })
    .unwrap();
    wait_match(&c, pane, r"hi");
    std::thread::sleep(Duration::from_millis(300));

    let err = c.request(Request::Explain { pane }).unwrap_err();
    assert!(err.to_string().contains("redirect"), "{err}");
    let _ = redir_thread.join();

    // Switch to stalled endpoint and verify concurrent Ping & ReloadConfig remain responsive.
    std::fs::write(
        env.dir.join("config/config.toml"),
        format!(
            "[terminal]\nshell = [\"/bin/sh\"]\n[ai]\nenabled = true\nprovider = \"ollama\"\nendpoint = \"http://{stall_addr}\"\nmodel = \"llama3\"\ntimeout_secs = 2\n"
        ),
    )
    .unwrap();
    c.request(Request::ReloadConfig).unwrap();

    let c2 = Arc::clone(&c);
    let explain_handle = std::thread::spawn(move || c2.request(Request::Explain { pane }));
    accepted_rx.recv_timeout(Duration::from_secs(3)).unwrap();

    let t0 = Instant::now();
    c.request(Request::Ping).unwrap();
    assert!(t0.elapsed() < Duration::from_millis(500), "Ping blocked during AI HTTP stall");

    // Reconfigure to working mock server while stalled request is still active, then verify
    // Explain recovers immediately (no 300s unavailable latch!).
    let (mock_url, _, stop_tx) = spawn_mock_ai_server(None);
    std::fs::write(
        env.dir.join("config/config.toml"),
        format!(
            "[terminal]\nshell = [\"/bin/sh\"]\n[ai]\nenabled = true\nprovider = \"ollama\"\nendpoint = \"{mock_url}\"\nmodel = \"llama3\"\ntimeout_secs = 5\n"
        ),
    )
    .unwrap();
    let t1 = Instant::now();
    c.request(Request::ReloadConfig).unwrap();
    assert!(t1.elapsed() < Duration::from_millis(500), "ReloadConfig blocked during AI HTTP stall");

    match c.request(Request::Explain { pane }).unwrap() {
        Response::Text(t) => assert_eq!(t, "Ollama explained the failure."),
        other => panic!("{other:?}"),
    }

    let stalled_res = explain_handle.join().unwrap();
    assert!(stalled_res.is_err());
    let _ = release_tx.send(());
    let _ = stall_thread.join();
    let _ = stop_tx.send(());
}

#[test]
fn export_replay_e2e_records_resizes_masks_sgr8_password_and_split_secrets() {
    let env = Env::new("replay-e2e");
    let _d = env.start();
    let (c, _rx) = env.connect();
    let caps = match c.hello.lock().clone() {
        Some(Response::Hello { capabilities, .. }) => capabilities,
        other => panic!("{other:?}"),
    };
    assert!(caps.iter().any(|cap| cap == CAP_REPLAY));

    let pane = create(&c, &env.dir);
    wait_match(&c, pane, r"\$");

    c.request(Request::Resize {
        pane,
        size: PaneSize {
            cols: 112,
            rows: 34,
            ..Default::default()
        },
    })
    .unwrap();

    // Emit visible output, SGR 8 concealed text, and a secret split across sleeps via scripts
    // so the typed shell command echo itself does not echo the literal payloads.
    let sgr8_script = env.dir.join("sgr8.sh");
    std::fs::write(
        &sgr8_script,
        "printf 'HELLO_REPLAY \\033[8mCONCEALED_XYZ\\033[28m AFTER\\n'\n",
    )
    .unwrap();
    let sgr8_cmd = format!("sh {}\r", sgr8_script.display());
    c.request(Request::Input {
        pane,
        data: sgr8_cmd.into_bytes(),
    })
    .unwrap();
    wait_match(&c, pane, "HELLO_REPLAY");

    let split_script = env.dir.join("split.sh");
    std::fs::write(
        &split_script,
        "printf 'ACCESS_TOKEN=sk-proj-split'\nsleep 0.12\nprintf '1234567890abcdef\\nSPLIT_DONE\\n'\n",
    )
    .unwrap();
    let split_cmd = format!("sh {}\r", split_script.display());
    c.request(Request::Input {
        pane,
        data: split_cmd.into_bytes(),
    })
    .unwrap();
    wait_match(&c, pane, "(?m)^SPLIT_DONE$");

    // Password-mode suppression (echo off via stty -echo) suppresses output during password mode.
    c.request(Request::Input {
        pane,
        data: b"stty -echo; printf 'Password:'; sleep 0.1; printf '%s%s' MY_E2E_ PASSWORD_SECRET; stty echo; printf '\\nPW_DONE\\n'\r"
            .to_vec(),
    })
    .unwrap();
    wait_match(&c, pane, "(?m)^PW_DONE$");

    let Response::ReplayCast(rc) = c.request(Request::ExportReplay { pane }).unwrap() else {
        panic!("expected Response::ReplayCast");
    };
    assert_eq!(rc.pane, pane);
    assert!(!rc.cast.contains("CONCEALED_XYZ"), "{}", rc.cast);
    assert!(!rc.cast.contains("1234567890abcdef"), "{}", rc.cast);
    assert!(!rc.cast.contains("MY_E2E_PASSWORD_SECRET"), "{}", rc.cast);
    assert!(rc.cast.contains("HELLO_REPLAY"), "{}", rc.cast);
    assert!(rc.cast.contains("ACCESS_TOKEN=[REDACTED]"), "{}", rc.cast);
    assert!(rc.cast.contains("[REDACTED: password input]"), "{}", rc.cast);

    let lines: Vec<&str> = rc.cast.lines().collect();
    assert!(lines.len() >= 3);
    let header: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(header["version"], 2);
    let mut prev_dt = 0.0_f64;
    let mut saw_resize = false;
    for line in &lines[1..] {
        let arr: Vec<serde_json::Value> = serde_json::from_str(line).unwrap();
        let dt = arr[0].as_f64().unwrap();
        assert!(dt >= prev_dt);
        prev_dt = dt;
        if arr[1] == "r" && arr[2] == "112x34" {
            saw_resize = true;
        }
    }
    assert!(saw_resize, "missing resize event in:\n{}", rc.cast);
}
