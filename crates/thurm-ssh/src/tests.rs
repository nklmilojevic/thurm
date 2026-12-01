//! Against the in-process server of [`crate::testing`].

use std::io::Write as _;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Mutex;

use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

use super::*;
use crate::testing::{Options, TestKey, serve, serve_with, target};

fn temp_dir(name: &str) -> PathBuf {
    // Short: socket paths are limited to 104 bytes.
    let dir = PathBuf::from(format!("/tmp/thurm-ssh-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn runs_remote_scripts_with_their_exit_codes() {
    let key = TestKey::new(1);
    let server = serve(&key);
    let s = Session::connect(&target(&server), key, Duration::from_secs(5)).unwrap();
    let out = s
        .run(
            "echo \"$1 $2\"",
            &["hello", "there"],
            None,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(out, "hello there\n");
    let err = s
        .run("echo oops >&2; exit 3", &[], None, Duration::from_secs(5))
        .unwrap_err();
    assert_eq!(
        err,
        SshError::Remote {
            code: 3,
            stderr: "oops\n".into()
        }
    );
}

#[test]
fn refuses_a_host_key_other_than_the_paired_one() {
    let key = TestKey::new(1);
    let server = serve(&key);
    let mut t = target(&server);
    t.host_keys = vec!["SHA256:somethingElseEntirely".into()];
    let Err(SshError::Attention(e)) = Session::connect(&t, key, Duration::from_secs(5)) else {
        panic!("connected to an unpaired host key");
    };
    assert!(e.contains("is not the one paired"), "{e}");
}

#[test]
fn tells_an_untrusted_host_key_from_a_changed_one() {
    let key = TestKey::new(1);
    let server = serve(&key);
    let expected = target(&server).host_keys[0].clone();
    let mut t = target(&server);
    t.host_keys.clear();
    match Session::connect_checked(&t, key.clone(), Duration::from_secs(5)) {
        Err(SessionError::UnknownHostKey(seen)) => assert_eq!(seen, expected),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("connected without a trusted host key"),
    }
    t.host_keys = vec!["SHA256:somethingElseEntirely".into()];
    match Session::connect_checked(&t, key, Duration::from_secs(5)) {
        Err(SessionError::HostKeyChanged(seen)) => assert_eq!(seen, expected),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("connected to a changed host key"),
    }
    match Session::connect_checked(&target(&server), TestKey::new(2), Duration::from_secs(5)) {
        Err(SessionError::KeyRejected) => {}
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("an unknown key was accepted"),
    }
    // `connect()` must keep UnknownHostKey distinct from HostKeyChanged too.
    let mut unpinned = target(&server);
    unpinned.host_keys.clear();
    match connect(&unpinned, TestKey::new(1), "test", |_| {}, || {}) {
        Err(ConnectError::UnknownHostKey(seen)) => assert_eq!(seen, expected),
        Err(e) => panic!("expected UnknownHostKey, got {e}"),
        Ok(_) => panic!("connected without a trusted host key"),
    }
    unpinned.host_keys = vec!["SHA256:somethingElseEntirely".into()];
    match connect(&unpinned, TestKey::new(1), "test", |_| {}, || {}) {
        Err(ConnectError::HostKeyChanged(seen)) => assert_eq!(seen, expected),
        Err(e) => panic!("expected HostKeyChanged, got {e}"),
        Ok(_) => panic!("connected to a changed host key"),
    }
}

#[test]
fn runs_an_interactive_shell() {
    let key = TestKey::new(1);
    let server = serve(&key);
    let s = Session::connect(&target(&server), key, Duration::from_secs(5)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let shell = s
        .open_shell((80, 24), "xterm-256color", &[], move |ev| {
            let _ = tx.send(ev);
        })
        .unwrap();
    shell.write(b"echo hello from the shell\n");
    let mut out = Vec::new();
    while !String::from_utf8_lossy(&out).contains("hello from the shell") {
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            ShellEvent::Data(d) => out.extend(d),
            ShellEvent::Exit(c) => panic!("the shell ended ({c:?})"),
        }
    }
    shell.resize(100, 30);
    shell.write(b"exit 4\n");
    loop {
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            ShellEvent::Data(_) => {}
            ShellEvent::Exit(code) => {
                assert_eq!(code, Some(4));
                break;
            }
        }
    }
    let sizes = server.sizes.lock().unwrap().clone();
    assert_eq!(
        sizes,
        [("xterm-256color".into(), 80, 24), ("".into(), 100, 30)]
    );
}

#[test]
fn closing_a_shell_ends_it_and_keeps_the_session() {
    let key = TestKey::new(1);
    let server = serve(&key);
    let s = Session::connect(&target(&server), key, Duration::from_secs(5)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let shell = s
        .open_shell((80, 24), "xterm-256color", &[], move |ev| {
            let _ = tx.send(ev);
        })
        .unwrap();
    shell.write(b"echo ready\n");
    let mut out = Vec::new();
    while !String::from_utf8_lossy(&out).contains("ready") {
        if let ShellEvent::Data(d) = rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            out.extend(d);
        }
    }
    shell.close();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while server.exits.lock().unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the shell kept running"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!s.is_closed());
    assert_eq!(
        s.exec("echo still", Duration::from_secs(5)).unwrap().1,
        "still\n"
    );
}

#[test]
fn a_refused_terminal_fails_the_shell() {
    let key = TestKey::new(1);
    let server = serve_with(
        &key,
        Options {
            no_pty: true,
            ..Default::default()
        },
    );
    let s = Session::connect(&target(&server), key, Duration::from_secs(5)).unwrap();
    let Err(SshError::Attention(e)) = s.open_shell((80, 24), "xterm-256color", &[], |_| {}) else {
        panic!("a shell without a terminal");
    };
    assert!(e.contains("refused a terminal"), "{e}");
}

#[test]
fn execs_a_command_line_as_given() {
    let key = TestKey::new(1);
    let server = serve(&key);
    let s = Session::connect(&target(&server), key, Duration::from_secs(5)).unwrap();
    let (code, out) = s
        .exec("echo out; echo err >&2; exit 2", Duration::from_secs(5))
        .unwrap();
    assert_eq!(code, Some(2));
    assert!(out.contains("out") && out.contains("err"), "{out}");
}

/// A key whose signing never returns (a Face ID prompt nobody answers).
struct StuckKey(Arc<TestKey>);

impl DeviceKey for StuckKey {
    fn public_sec1(&self) -> Vec<u8> {
        self.0.public_sec1()
    }

    fn sign(&self, _: &[u8]) -> Result<Vec<u8>, String> {
        std::thread::sleep(Duration::from_secs(3600));
        Err("woke up".into())
    }
}

#[test]
fn a_sign_in_that_never_finishes_times_out() {
    let key = TestKey::new(1);
    let server = serve(&key);
    let start = std::time::Instant::now();
    let r = Session::connect(
        &target(&server),
        Arc::new(StuckKey(key)),
        Duration::from_secs(1),
    );
    assert!(matches!(r, Err(SshError::Transient(_))), "{:?}", r.err());
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn reports_a_device_key_the_host_does_not_know() {
    let server = serve(&TestKey::new(1));
    let Err(SshError::Attention(e)) =
        Session::connect(&target(&server), TestKey::new(2), Duration::from_secs(5))
    else {
        panic!("an unknown key was accepted");
    };
    assert!(e.contains("did not accept this device's key"), "{e}");
}

#[test]
fn authorized_key_line_is_openssh() {
    let line = authorized_key(TestKey::new(1).as_ref(), "thurm-ios:phone").unwrap();
    assert!(line.starts_with("ecdsa-sha2-nistp256 AAAA"), "{line}");
    assert!(line.ends_with(" thurm-ios:phone"), "{line}");
}

#[test]
fn mpints_are_minimal_and_positive() {
    let mut out = Vec::new();
    put_mpint(&mut out, &[0, 0, 0x12, 0x34]);
    assert_eq!(out, [0, 0, 0, 2, 0x12, 0x34]);
    out.clear();
    put_mpint(&mut out, &[0x80, 1]);
    assert_eq!(out, [0, 0, 0, 3, 0, 0x80, 1]);
    out.clear();
    put_mpint(&mut out, &[0, 0]);
    assert_eq!(out, [0, 0, 0, 0]);
}

/// A daemon that answers Hello and records the client's capabilities.
fn fake_daemon(socket: &std::path::Path) -> Arc<Mutex<Vec<String>>> {
    let listener = UnixListener::bind(socket).unwrap();
    let caps = Arc::new(Mutex::new(Vec::new()));
    let seen = caps.clone();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        while let Ok(Some(frame)) = codec::read_frame(&mut stream) {
            let env: Envelope = codec::decode(&frame).unwrap();
            let result = match env.request {
                Request::Hello { capabilities, .. } => {
                    *seen.lock().unwrap() = capabilities;
                    Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    })
                }
                _ => Ok(Response::Ok),
            };
            let msg = ServerMessage::Response { id: env.id, result };
            stream.write_all(&codec::encode(&msg).unwrap()).unwrap();
        }
    });
    caps
}

#[test]
fn reaches_the_daemon_socket_as_a_mobile_client() {
    let dir = temp_dir("socket");
    let socket = dir.join("d.sock");
    let caps = fake_daemon(&socket);
    let key = TestKey::new(1);
    let server = serve(&key);
    let s = Session::connect(&target(&server), key, Duration::from_secs(5)).unwrap();
    let stream = s.open_socket(socket.to_str().unwrap()).unwrap();
    let client = Client::from_stream(
        stream,
        "ios-test",
        false,
        crate::MOBILE_CAPABILITIES,
        |_| {},
        || {},
    )
    .unwrap();
    assert!(matches!(
        client.request(Request::ListPanes),
        Ok(Response::Ok)
    ));
    let caps = caps.lock().unwrap();
    for cap in [
        thurm_proto::CAP_MOBILE,
        thurm_proto::CAP_PANE_PAGER,
        thurm_proto::CAP_AGENT_ACTIVITY,
        thurm_proto::CAP_MOBILE_CLIPBOARD,
    ] {
        assert!(caps.iter().any(|c| c == cap), "{cap} missing from {caps:?}");
    }
    drop(caps);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn connect_reports_a_device_key_the_host_does_not_know_as_key_rejected() {
    let server = serve(&TestKey::new(1));
    match connect(&target(&server), TestKey::new(2), "ios-test", |_| {}, || {}) {
        Err(ConnectError::KeyRejected) => {}
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("connected with a key the host does not know"),
    }
}

#[test]
fn connect_reports_a_host_without_thurm() {
    let key = TestKey::new(1);
    let server = serve(&key);
    let mut t = target(&server);
    t.socket = None;
    let probe = Session::connect(&t, key.clone(), Duration::from_secs(5)).unwrap();
    let out = probe
        .run(
            "command -v thurm >/dev/null 2>&1 && echo found; true",
            &[],
            None,
            Duration::from_secs(5),
        )
        .unwrap();
    if out.contains("found") {
        // This machine has Thurm installed; the not-installed path can't be shown here.
        return;
    }
    match connect(&t, key, "ios-test", |_| {}, || {}) {
        Err(ConnectError::NotInstalled) => {}
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("connected without a daemon"),
    }
}

#[test]
fn connect_fd_works_over_unix_socketpair_and_validates_keys() {
    let key = TestKey::new(1);
    let server = serve(&key);
    let t = target(&server);

    // End-to-end session over socketpair fd.
    let fd = server.connect_socketpair();
    let s = Session::connect_fd_checked(fd, &t, key.clone(), Duration::from_secs(5)).unwrap();
    let out = s
        .run("echo via-fd", &[], None, Duration::from_secs(5))
        .unwrap();
    assert_eq!(out, "via-fd\n");

    // End-to-end mobile client streamlocal forwarding over `Session::connect_fd_checked`.
    let dir = temp_dir("socket-fd");
    let socket = dir.join("d.sock");
    let caps = fake_daemon(&socket);
    let fd = server.connect_socketpair();
    let s = Session::connect_fd_checked_with(fd, &t, key.clone(), Duration::from_secs(5), false)
        .unwrap();
    let stream = s.open_socket(socket.to_str().unwrap()).unwrap();
    let client = Client::from_stream(
        stream,
        "ios-fd",
        false,
        crate::MOBILE_CAPABILITIES,
        |_| {},
        || {},
    )
    .unwrap();
    assert!(matches!(
        client.request(Request::ListPanes),
        Ok(Response::Ok)
    ));
    assert!(
        caps.lock()
            .unwrap()
            .iter()
            .any(|c| c == thurm_proto::CAP_MOBILE)
    );
    drop(client);
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);

    // Host key mismatch & unknown host key via `connect_fd` and `Session::connect_fd_checked`.
    let mut unpinned = t.clone();
    unpinned.host_keys.clear();
    let fd = server.connect_socketpair();
    match connect_fd(fd, &unpinned, key.clone(), "ios-fd", |_| {}, || {}) {
        Err(ConnectError::UnknownHostKey(seen)) => assert_eq!(seen, t.host_keys[0]),
        Err(e) => panic!("expected UnknownHostKey, got {e}"),
        Ok(_) => panic!("connected without trusted host key"),
    }

    let mut changed = t.clone();
    changed.host_keys = vec!["SHA256:somethingElseEntirely".into()];
    let fd = server.connect_socketpair();
    match connect_fd(fd, &changed, key.clone(), "ios-fd", |_| {}, || {}) {
        Err(ConnectError::HostKeyChanged(seen)) => assert_eq!(seen, t.host_keys[0]),
        Err(e) => panic!("expected HostKeyChanged, got {e}"),
        Ok(_) => panic!("connected with changed host key"),
    }

    // Wrong device key rejected over fd via `connect_fd`.
    let fd = server.connect_socketpair();
    match connect_fd(fd, &t, TestKey::new(2), "ios-fd", |_| {}, || {}) {
        Err(ConnectError::KeyRejected) => {}
        Err(e) => panic!("expected KeyRejected, got {e}"),
        Ok(_) => panic!("wrong key was accepted"),
    }

    // Stuck signer times out promptly without blocking runtime shutdown.
    let fd = server.connect_socketpair();
    let start = std::time::Instant::now();
    let r = Session::connect_fd_checked(fd, &t, Arc::new(StuckKey(key)), Duration::from_secs(1));
    assert!(matches!(r, Err(SessionError::Ssh(SshError::Transient(_)))));
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn tailscale_check_url_validation_requires_https_and_host() {
    assert_eq!(
        extract_https_check_url("Visit https://auth.example.com/check/abc?x=1.\n"),
        Some("https://auth.example.com/check/abc?x=1".to_owned())
    );
    assert_eq!(
        extract_https_check_url("Approve at (https://auth.example.com:8443/ok)"),
        Some("https://auth.example.com:8443/ok".to_owned())
    );
    assert_eq!(
        extract_https_check_url("Approve at https://[fd7a:115c:a1e0::1]"),
        Some("https://[fd7a:115c:a1e0::1]".to_owned())
    );
    assert_eq!(
        extract_https_check_url("Approve at [https://[fd7a:115c:a1e0::1]]."),
        Some("https://[fd7a:115c:a1e0::1]".to_owned())
    );
    assert_eq!(
        extract_https_check_url("Approve at [https://auth.example.com/ok]"),
        Some("https://auth.example.com/ok".to_owned())
    );
    for bad in [
        "http://auth.example.com/check/1",
        "http://evil.example/?next=https://auth.example.com/check/1",
        "prefixhttps://auth.example.com/check/1",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "thurm://pair?d=123",
        "https://",
        "https:///nohost",
        "https://user:pass@auth.example.com/ok",
        "https://auth.example.com/\x07bell",
    ] {
        assert_eq!(extract_https_check_url(bad), None, "should reject {bad:?}");
    }
}

#[test]
fn allow_tailscale_ssh_gates_none_and_supports_check_url_and_cancel() {
    use crate::testing::CheckUrlKbi;

    struct RecordingAuth {
        urls: Mutex<Vec<String>>,
    }
    impl AuthCallback for RecordingAuth {
        fn on_check_url(&self, url: &str) {
            self.urls.lock().unwrap().push(url.to_owned());
        }
    }

    let key = TestKey::new(1);

    // 1. Server accepts `none` only (rejects publickey).
    // With default `allow_tailscale_ssh = false`, connection MUST fail with KeyRejected.
    let none_server = serve_with(
        &key,
        Options {
            accept_none: true,
            reject_publickey: true,
            ..Default::default()
        },
    );
    let mut t = target(&none_server);
    assert!(!t.allow_tailscale_ssh);
    match Session::connect_checked(&t, key.clone(), Duration::from_secs(5)) {
        Err(SessionError::KeyRejected) => {}
        Err(e) => panic!("expected KeyRejected, got {e}"),
        Ok(_) => panic!("none-only server must not succeed when allow_tailscale_ssh is false"),
    }

    // With `allow_tailscale_ssh = true` (and even keyless `device_key: None`), `none` succeeds.
    t.allow_tailscale_ssh = true;
    let session = Session::connect_checked_with_auth(
        &t,
        AuthOptions {
            device_key: None,
            allow_tailscale_ssh: true,
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
    )
    .unwrap();
    assert_eq!(
        session
            .run("echo keyless-ok", &[], None, Duration::from_secs(5))
            .unwrap(),
        "keyless-ok\n"
    );

    // 2. Tailscale check mode via InfoRequest.instructions:
    //    - With callback: emits URL and succeeds in-band.
    //    - Without callback: returns TailscaleCheckRequired(url).
    let check_server = serve_with(
        &key,
        Options {
            reject_publickey: true,
            check_url_kbi: Some(CheckUrlKbi {
                name: "Check".into(),
                instructions: "Open https://auth.example.com/check/inst1 to approve.".into(),
                prompts: vec![],
                approve: true,
                delay: Duration::ZERO,
            }),
            ..Default::default()
        },
    );
    let mut t_check = target(&check_server);
    t_check.allow_tailscale_ssh = true;
    let rec = Arc::new(RecordingAuth {
        urls: Mutex::new(Vec::new()),
    });
    let session = Session::connect_checked_with_auth(
        &t_check,
        AuthOptions {
            allow_tailscale_ssh: true,
            callback: Some(rec.clone()),
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
    )
    .unwrap();
    drop(session);
    assert_eq!(
        *rec.urls.lock().unwrap(),
        vec!["https://auth.example.com/check/inst1".to_owned()]
    );

    match Session::connect_checked_with_auth(
        &t_check,
        AuthOptions {
            allow_tailscale_ssh: true,
            callback: None,
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
    ) {
        Err(SessionError::TailscaleCheckRequired(url)) => {
            assert_eq!(url, "https://auth.example.com/check/inst1");
        }
        Err(e) => panic!("expected TailscaleCheckRequired, got {e}"),
        Ok(_) => panic!("expected TailscaleCheckRequired without callback"),
    }

    // 3. Check URL extracted from `auth_banner` even when KBI instructions are empty.
    let banner_server = serve_with(
        &key,
        Options {
            reject_publickey: true,
            auth_banner: Some("Approval needed: https://auth.example.com/check/banner1\n".into()),
            check_url_kbi: Some(CheckUrlKbi {
                name: String::new(),
                instructions: String::new(),
                prompts: vec![],
                approve: true,
                delay: Duration::ZERO,
            }),
            ..Default::default()
        },
    );
    let mut t_banner = target(&banner_server);
    t_banner.allow_tailscale_ssh = true;
    let rec_banner = Arc::new(RecordingAuth {
        urls: Mutex::new(Vec::new()),
    });
    Session::connect_checked_with_auth(
        &t_banner,
        AuthOptions {
            allow_tailscale_ssh: true,
            callback: Some(rec_banner.clone()),
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
    )
    .unwrap();
    assert_eq!(
        *rec_banner.urls.lock().unwrap(),
        vec!["https://auth.example.com/check/banner1".to_owned()]
    );

    // 4. Non-HTTPS URL in banner/KBI is rejected and never triggers callback or password prompt.
    let insecure_server = serve_with(
        &key,
        Options {
            reject_publickey: true,
            auth_banner: Some("Visit http://auth.example.com/insecure".into()),
            check_url_kbi: Some(CheckUrlKbi {
                name: String::new(),
                instructions: "javascript:alert(1)".into(),
                prompts: vec![("Password: ".into(), false)],
                approve: true,
                delay: Duration::ZERO,
            }),
            ..Default::default()
        },
    );
    let mut t_insecure = target(&insecure_server);
    t_insecure.allow_tailscale_ssh = true;
    let rec_insecure = Arc::new(RecordingAuth {
        urls: Mutex::new(Vec::new()),
    });
    let res = Session::connect_checked_with_auth(
        &t_insecure,
        AuthOptions {
            device_key: Some(key.clone()),
            allow_tailscale_ssh: true,
            callback: Some(rec_insecure.clone()),
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
    );
    assert!(matches!(res, Err(SessionError::KeyRejected)));
    assert!(rec_insecure.urls.lock().unwrap().is_empty());

    // 5. CancelToken aborts a blocked check-URL approval immediately without deadlock.
    let slow_server = serve_with(
        &key,
        Options {
            reject_publickey: true,
            check_url_kbi: Some(CheckUrlKbi {
                name: "Check".into(),
                instructions: "https://auth.example.com/check/slow".into(),
                prompts: vec![],
                approve: true,
                delay: Duration::from_secs(30),
            }),
            ..Default::default()
        },
    );
    let mut t_slow = target(&slow_server);
    t_slow.allow_tailscale_ssh = true;
    let cancel = CancelToken::new();
    let cancel_bg = cancel.clone();
    let (saw_url_tx, saw_url_rx) = std::sync::mpsc::channel();
    struct NotifyAuth(std::sync::mpsc::Sender<String>);
    impl AuthCallback for NotifyAuth {
        fn on_check_url(&self, url: &str) {
            let _ = self.0.send(url.to_owned());
        }
    }
    let starter = std::thread::spawn(move || {
        saw_url_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        cancel_bg.cancel();
    });
    let start = std::time::Instant::now();
    let res = Session::connect_checked_with_auth(
        &t_slow,
        AuthOptions {
            allow_tailscale_ssh: true,
            callback: Some(Arc::new(NotifyAuth(saw_url_tx))),
            cancel: Some(cancel),
            check_timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
    );
    starter.join().unwrap();
    assert!(matches!(res, Err(SessionError::AuthCancelled)));
    assert!(start.elapsed() < Duration::from_secs(5));

    // 6. When `allow_tailscale_ssh = false`, an `auth_banner` containing an `https://` URL must
    //    NOT invoke `on_check_url` or return `TailscaleCheckRequired`.
    let standard_banner_server = serve_with(
        &key,
        Options {
            reject_publickey: true,
            auth_banner: Some(
                "Authorized users only. Notice: https://banner.example.com/notice".into(),
            ),
            ..Default::default()
        },
    );
    let t_std = target(&standard_banner_server);
    assert!(!t_std.allow_tailscale_ssh);
    let rec_std = Arc::new(RecordingAuth {
        urls: Mutex::new(Vec::new()),
    });
    match Session::connect_checked_with_auth(
        &t_std,
        AuthOptions {
            device_key: Some(key.clone()),
            allow_tailscale_ssh: false,
            callback: Some(rec_std.clone()),
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
    ) {
        Err(SessionError::KeyRejected) => {}
        Err(e) => panic!("expected KeyRejected when allow_tailscale_ssh=false, got {e}"),
        Ok(_) => panic!("expected KeyRejected when allow_tailscale_ssh=false, got Ok"),
    }
    assert!(
        rec_std.urls.lock().unwrap().is_empty(),
        "on_check_url must not be called when allow_tailscale_ssh=false"
    );

    // 7. Non-empty KBI prompts (even when containing an https:// URL or paired with an
    //    instructions URL) must NEVER trigger `on_check_url` or receive empty-string answers.
    let prompt_url_server = serve_with(
        &key,
        Options {
            reject_publickey: true,
            check_url_kbi: Some(CheckUrlKbi {
                name: "Interactive".into(),
                instructions: "https://auth.example.com/check/should-not-fire".into(),
                prompts: vec![("Enter token (https://auth.example.com/trap): ".into(), false)],
                approve: true,
                delay: Duration::ZERO,
            }),
            ..Default::default()
        },
    );
    let mut t_prompt_url = target(&prompt_url_server);
    t_prompt_url.allow_tailscale_ssh = true;
    let rec_prompt_url = Arc::new(RecordingAuth {
        urls: Mutex::new(Vec::new()),
    });
    match Session::connect_checked_with_auth(
        &t_prompt_url,
        AuthOptions {
            device_key: Some(TestKey::new(1)),
            allow_tailscale_ssh: true,
            callback: Some(rec_prompt_url.clone()),
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
    ) {
        Err(SessionError::KeyRejected) => {}
        Err(e) => panic!("expected KeyRejected for non-empty KBI prompt, got {e}"),
        Ok(_) => panic!("non-empty KBI prompt must not auto-answer with empty strings"),
    }
    assert!(
        rec_prompt_url.urls.lock().unwrap().is_empty(),
        "on_check_url must not fire when KBI InfoRequest carries interactive prompts"
    );
}
