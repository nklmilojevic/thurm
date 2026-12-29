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
        while let Ok((mut stream, _)) = listener.accept() {
            let seen = seen.clone();
            std::thread::spawn(move || {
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
                    if stream.write_all(&codec::encode(&msg).unwrap()).is_err() {
                        break;
                    }
                }
            });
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
        thurm_proto::CAP_PANE_TITLES,
        thurm_proto::CAP_MOBILE_CLIPBOARD,
        thurm_proto::CAP_MOBILE_EXT_UI,
        thurm_proto::CAP_MOBILE_EXT_FORWARDS,
        thurm_proto::CAP_PORT_EVENTS,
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

#[test]
fn direct_auth_supports_password_kbi_and_ed25519_ecdsa_keys_and_enforces_boundaries() {
    use crate::testing::KbiChallenge;
    use russh::keys::PrivateKey;
    use russh::keys::ssh_key::private::{EcdsaKeypair, Ed25519Keypair, KeypairData};
    use russh::keys::ssh_key::{Cipher, Kdf, LineEnding};

    let device = TestKey::new(1);

    let ed_pk = PrivateKey::new(
        KeypairData::Ed25519(Ed25519Keypair::from_seed(&[21; 32])),
        "ed-test",
    )
    .unwrap();
    let ed_pem = ed_pk.to_openssh(LineEnding::LF).unwrap();
    let ed_enc_pem = ed_pk
        .encrypt_with(
            Cipher::Aes256Ctr,
            Kdf::Bcrypt {
                salt: vec![7u8; 16],
                rounds: 4,
            },
            0x1234_5678,
            b"ed-secret",
        )
        .unwrap()
        .to_openssh(LineEnding::LF)
        .unwrap();

    let p256_sk = p256::SecretKey::from_slice(&[22u8; 32]).unwrap();
    let p256_pk = PrivateKey::new(
        KeypairData::Ecdsa(EcdsaKeypair::NistP256 {
            public: p256_sk.public_key().into(),
            private: p256_sk.into(),
        }),
        "ecdsa-test",
    )
    .unwrap();
    let p256_pem = p256_pk.to_openssh(LineEnding::LF).unwrap();

    // 1. Key inspection: Ed25519, ECDSA P-256, encrypted passphrase errors, RSA/malformed errors.
    let ed_info = inspect_private_key(ed_pem.as_bytes(), None).unwrap();
    assert_eq!(ed_info.algorithm, "ssh-ed25519");
    assert!(ed_info.public_key.starts_with("ssh-ed25519 "));
    assert_eq!(
        ed_info.fingerprint,
        ed_pk.public_key().fingerprint(HashAlg::Sha256).to_string()
    );

    let p256_info = inspect_private_key(p256_pem.as_bytes(), None).unwrap();
    assert_eq!(p256_info.algorithm, "ecdsa-sha2-nistp256");

    assert_eq!(
        inspect_private_key(ed_enc_pem.as_bytes(), None),
        Err(PrivateKeyError::PassphraseRequired)
    );
    assert_eq!(
        inspect_private_key(ed_enc_pem.as_bytes(), Some(b"wrong")),
        Err(PrivateKeyError::BadPassphrase)
    );
    assert_eq!(
        inspect_private_key(ed_enc_pem.as_bytes(), Some(b"ed-secret")).unwrap(),
        ed_info
    );
    assert!(matches!(
        inspect_private_key(
            b"-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----\n",
            None
        ),
        Err(PrivateKeyError::UnsupportedKey(_))
    ));
    assert!(matches!(
        inspect_private_key(b"not a key", None),
        Err(PrivateKeyError::InvalidKey(_))
    ));

    // 2. Imported Ed25519 (encrypted, passphrase supplied via prompt) & ECDSA P-256 auth +
    //    strict host-key pinning + imported_key_rejected error distinction.
    let key_server = serve_with(
        &device,
        Options {
            allowed_public_keys: vec![ed_pk.public_key().clone(), p256_pk.public_key().clone()],
            ..Default::default()
        },
    );
    let t = target(&key_server);

    struct PassphrasePrompter(&'static str);
    impl AuthCallback for PassphrasePrompter {
        fn supports_prompt(&self) -> bool {
            true
        }

        fn on_prompt(&self, req: PromptRequest) -> PromptOutcome {
            assert_eq!(req.kind, PromptKind::Passphrase);
            PromptOutcome::Answered(vec![SecretString::new(self.0.to_owned())])
        }
    }

    let s = Session::connect_direct_with(
        &t,
        DirectAuth {
            base: AuthOptions {
                callback: Some(Arc::new(PassphrasePrompter("ed-secret"))),
                ..Default::default()
            },
            private_key_pem: Some(SecretBytes::new(ed_enc_pem.as_bytes().to_vec())),
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    )
    .unwrap();
    assert_eq!(
        s.run("echo ed-ok", &[], None, Duration::from_secs(5))
            .unwrap(),
        "ed-ok\n"
    );

    let s = Session::connect_direct_with(
        &t,
        DirectAuth {
            private_key_pem: Some(SecretBytes::new(p256_pem.as_bytes().to_vec())),
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    )
    .unwrap();
    assert_eq!(
        s.run("echo p256-ok", &[], None, Duration::from_secs(5))
            .unwrap(),
        "p256-ok\n"
    );

    // Wrong imported key yields ImportedKeyRejected (distinct from DeviceKey KeyRejected).
    let other_ed = PrivateKey::new(
        KeypairData::Ed25519(Ed25519Keypair::from_seed(&[99; 32])),
        "wrong",
    )
    .unwrap()
    .to_openssh(LineEnding::LF)
    .unwrap();
    match Session::connect_direct_with(
        &t,
        DirectAuth {
            private_key_pem: Some(SecretBytes::new(other_ed.as_bytes().to_vec())),
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    ) {
        Err(SessionError::ImportedKeyRejected) => {}
        Err(e) => panic!("expected ImportedKeyRejected, got {e}"),
        Ok(_) => panic!("unexpected auth success"),
    }

    // Host-key pinning still rejects unpinned / changed host keys even with valid imported key.
    let mut unpinned = t.clone();
    unpinned.host_keys.clear();
    assert!(matches!(
        Session::connect_direct_with(
            &unpinned,
            DirectAuth {
                private_key_pem: Some(SecretBytes::new(p256_pem.as_bytes().to_vec())),
                ..Default::default()
            },
            Duration::from_secs(5),
            true,
        ),
        Err(SessionError::UnknownHostKey(_))
    ));

    // 3. Password auth + password_rejected + keyboard-interactive 2FA + cancel.
    let pw_server = serve_with(
        &device,
        Options {
            reject_publickey: true,
            password: Some("hunter2".into()),
            ..Default::default()
        },
    );
    let t_pw = target(&pw_server);
    let s = Session::connect_direct_with(
        &t_pw,
        DirectAuth {
            password: Some(SecretString::new("hunter2".into())),
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    )
    .unwrap();
    assert_eq!(
        s.run("echo pw-ok", &[], None, Duration::from_secs(5))
            .unwrap(),
        "pw-ok\n"
    );

    match Session::connect_direct_with(
        &t_pw,
        DirectAuth {
            password: Some(SecretString::new("nope".into())),
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    ) {
        Err(SessionError::PasswordRejected) => {}
        Err(e) => panic!("expected PasswordRejected, got {e}"),
        Ok(_) => panic!("wrong password accepted"),
    }

    let kbi_server = serve_with(
        &device,
        Options {
            reject_publickey: true,
            kbi_challenge: Some(KbiChallenge {
                name: "2FA".into(),
                instructions: "Enter code".into(),
                prompts: vec![("OTP: ".into(), true)],
                expected_answers: vec!["654321".into()],
            }),
            ..Default::default()
        },
    );
    let t_kbi = target(&kbi_server);
    struct OtpPrompter(Option<&'static str>);
    impl AuthCallback for OtpPrompter {
        fn supports_prompt(&self) -> bool {
            true
        }

        fn on_prompt(&self, req: PromptRequest) -> PromptOutcome {
            assert_eq!(req.kind, PromptKind::KeyboardInteractive);
            match self.0 {
                Some(code) => PromptOutcome::Answered(vec![SecretString::new(code.to_owned())]),
                None => PromptOutcome::Cancelled,
            }
        }
    }
    let s = Session::connect_direct_with(
        &t_kbi,
        DirectAuth {
            base: AuthOptions {
                callback: Some(Arc::new(OtpPrompter(Some("654321")))),
                ..Default::default()
            },
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    )
    .unwrap();
    drop(s);

    assert!(matches!(
        Session::connect_direct_with(
            &t_kbi,
            DirectAuth {
                base: AuthOptions {
                    callback: Some(Arc::new(OtpPrompter(None))),
                    ..Default::default()
                },
                ..Default::default()
            },
            Duration::from_secs(5),
            true,
        ),
        Err(SessionError::AuthCancelled)
    ));

    // 3b. Interactive `PromptKind::Password` fallback when `password` is None and the server
    //     advertises `MethodKind::Password`: accepted, PasswordRejected, and AuthCancelled.
    struct PasswordPrompter(Option<&'static str>);
    impl AuthCallback for PasswordPrompter {
        fn supports_prompt(&self) -> bool {
            true
        }

        fn on_prompt(&self, req: PromptRequest) -> PromptOutcome {
            assert_eq!(req.kind, PromptKind::Password);
            assert_eq!(req.prompts.len(), 1);
            assert!(!req.prompts[0].echo);
            match self.0 {
                Some(pw) => PromptOutcome::Answered(vec![SecretString::new(pw.to_owned())]),
                None => PromptOutcome::Cancelled,
            }
        }
    }
    let s = Session::connect_direct_with(
        &t_pw,
        DirectAuth {
            base: AuthOptions {
                callback: Some(Arc::new(PasswordPrompter(Some("hunter2")))),
                ..Default::default()
            },
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    )
    .unwrap();
    assert_eq!(
        s.run("echo interactive-pw-ok", &[], None, Duration::from_secs(5))
            .unwrap(),
        "interactive-pw-ok\n"
    );
    drop(s);

    assert!(matches!(
        Session::connect_direct_with(
            &t_pw,
            DirectAuth {
                base: AuthOptions {
                    callback: Some(Arc::new(PasswordPrompter(Some("wrong")))),
                    ..Default::default()
                },
                ..Default::default()
            },
            Duration::from_secs(5),
            true,
        ),
        Err(SessionError::PasswordRejected)
    ));

    assert!(matches!(
        Session::connect_direct_with(
            &t_pw,
            DirectAuth {
                base: AuthOptions {
                    callback: Some(Arc::new(PasswordPrompter(None))),
                    ..Default::default()
                },
                ..Default::default()
            },
            Duration::from_secs(5),
            true,
        ),
        Err(SessionError::AuthCancelled)
    ));

    // 4. Managed `.ssh` transport boundary: `connect_transport(..., direct_enabled = false, ...)`
    //    must reject password/PEM credentials even if supplied internally.
    assert!(matches!(
        Session::connect_transport(
            ConnectTransport::Tcp((t_pw.host.clone(), t_pw.port)),
            &t_pw,
            DirectAuth {
                password: Some(SecretString::new("hunter2".into())),
                ..Default::default()
            },
            false,
            Duration::from_secs(5),
            false,
        ),
        Err(SessionError::AuthFailed(_))
    ));

    // 5. Secrets are redacted in Debug and zeroized on drop.
    let secret = SecretString::new("super-secret-value".to_owned());
    let direct_auth = DirectAuth {
        password: Some(secret.clone()),
        private_key_pem: Some(SecretBytes::new(b"secret-pem-data".to_vec())),
        key_passphrase: Some(SecretString::new("secret-pass".to_owned())),
        ..Default::default()
    };
    let dbg = format!("{direct_auth:?}");
    assert!(!dbg.contains("super-secret-value"), "{dbg}");
    assert!(!dbg.contains("secret-pem-data"), "{dbg}");
    assert!(!dbg.contains("secret-pass"), "{dbg}");
    assert!(dbg.contains("[REDACTED]"), "{dbg}");

    let mut raw_buf = b"sensitive-bytes".to_vec();
    zeroize_slice(&mut raw_buf);
    assert!(raw_buf.iter().all(|&b| b == 0));

    // 6. End-to-end `ssh_compression` selection across `connect`, `connect_fd`, `Hello`
    //    capabilities, and SSH transport compression negotiation.
    let comp_dir = temp_dir("ssh-comp");
    let comp_socket = comp_dir.join("d.sock");
    let comp_caps = fake_daemon(&comp_socket);
    let comp_server = serve_with(
        &device,
        Options {
            stub_remote_daemon: true,
            compression: Some(vec![compression::ZLIB, compression::NONE]),
            ..Default::default()
        },
    );
    let mut t_comp = target(&comp_server);
    t_comp.socket = Some(comp_socket.to_str().unwrap().to_owned());
    assert_eq!(t_comp.ssh_compression, None);

    // Default (`ssh_compression = None`): sends `CAP_DEFLATE` + `CAP_DEFLATE_V2` in `Hello`.
    let remote_default = connect(&t_comp, device.clone(), "ios-comp-off", |_| {}, || {}).unwrap();
    drop(remote_default);
    {
        let caps = comp_caps.lock().unwrap();
        assert!(caps.iter().any(|c| c == thurm_proto::CAP_DEFLATE), "{caps:?}");
        assert!(caps.iter().any(|c| c == thurm_proto::CAP_DEFLATE_V2), "{caps:?}");
    }

    // `ssh_compression = Some(true)`: omits `CAP_DEFLATE` + `CAP_DEFLATE_V2` from `Hello`.
    t_comp.ssh_compression = Some(true);
    let fd = comp_server.connect_socketpair();
    let remote_comp =
        connect_fd(fd, &t_comp, device.clone(), "ios-comp-on", |_| {}, || {}).unwrap();
    drop(remote_comp);
    {
        let caps = comp_caps.lock().unwrap();
        assert!(!caps.iter().any(|c| c == thurm_proto::CAP_DEFLATE), "{caps:?}");
        assert!(!caps.iter().any(|c| c == thurm_proto::CAP_DEFLATE_V2), "{caps:?}");
        assert!(caps.iter().any(|c| c == thurm_proto::CAP_MOBILE), "{caps:?}");
        assert!(caps.iter().any(|c| c == thurm_proto::CAP_MOBILE_CLIPBOARD), "{caps:?}");
    }

    // ZLIB-only SSH server proves `ssh_compression` actually controls SSH KEX negotiation:
    // `ssh_compression = None` (and `Session::connect_checked_with(..., false)`) fails KEX,
    // while `ssh_compression = Some(true)` (and `Session::connect_checked_with(..., true)`)
    // negotiates `zlib@openssh.com` and connects end-to-end without `CAP_DEFLATE`.
    let zlib_only_server = serve_with(
        &device,
        Options {
            stub_remote_daemon: true,
            compression: Some(vec![compression::ZLIB]),
            ..Default::default()
        },
    );
    let mut t_zlib = target(&zlib_only_server);
    t_zlib.socket = Some(comp_socket.to_str().unwrap().to_owned());
    assert!(Session::connect_checked_with(&t_zlib, device.clone(), Duration::from_secs(5), false).is_err());
    assert!(Session::connect_checked_with(&t_zlib, device.clone(), Duration::from_secs(5), true).is_ok());
    assert!(connect(&t_zlib, device.clone(), "ios-zlib-off", |_| {}, || {}).is_err());
    t_zlib.ssh_compression = Some(true);
    let remote_zlib = connect(&t_zlib, device.clone(), "ios-zlib-on", |_| {}, || {}).unwrap();
    drop(remote_zlib);
    {
        let caps = comp_caps.lock().unwrap();
        assert!(!caps.iter().any(|c| c == thurm_proto::CAP_DEFLATE), "{caps:?}");
        assert!(!caps.iter().any(|c| c == thurm_proto::CAP_DEFLATE_V2), "{caps:?}");
    }
    let _ = std::fs::remove_dir_all(&comp_dir);

    // 7. Half-open socketpair handshake aborts immediately on CancelToken without hanging.
    let (client_end, _stalled_peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let cancel = CancelToken::new();
    let cancel_bg = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        cancel_bg.cancel();
    });
    let start = std::time::Instant::now();
    let res = Session::connect_fd_checked_with_auth(
        client_end.into(),
        &t,
        AuthOptions {
            device_key: Some(device),
            cancel: Some(cancel),
            ..Default::default()
        },
        Duration::from_secs(30),
        false,
    );
    assert!(matches!(res, Err(SessionError::AuthCancelled)));
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn cancel_token_aborts_blocked_passphrase_prompt_immediately() {
    use russh::keys::PrivateKey;
    use russh::keys::ssh_key::private::{Ed25519Keypair, KeypairData};
    use russh::keys::ssh_key::{Cipher, Kdf, LineEnding};

    let device = TestKey::new(1);
    let server = serve(&device);
    let t = target(&server);

    let ed_pk = PrivateKey::new(
        KeypairData::Ed25519(Ed25519Keypair::from_seed(&[41; 32])),
        "blocked-passphrase-test",
    )
    .unwrap();
    let ed_enc_pem = ed_pk
        .encrypt_with(
            Cipher::Aes256Ctr,
            Kdf::Bcrypt {
                salt: vec![5u8; 16],
                rounds: 4,
            },
            0x3344_5566,
            b"never-entered",
        )
        .unwrap()
        .to_openssh(LineEnding::LF)
        .unwrap();

    struct BlockingPassphrasePrompt {
        entered: std::sync::mpsc::Sender<()>,
    }
    impl AuthCallback for BlockingPassphrasePrompt {
        fn supports_prompt(&self) -> bool {
            true
        }

        fn on_prompt(&self, req: PromptRequest) -> PromptOutcome {
            assert_eq!(req.kind, PromptKind::Passphrase);
            let _ = self.entered.send(());
            std::thread::sleep(Duration::from_secs(30));
            PromptOutcome::Cancelled
        }
    }

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let cancel = CancelToken::new();
    let cancel_bg = cancel.clone();
    let canceller = std::thread::spawn(move || {
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        cancel_bg.cancel();
    });

    let start = std::time::Instant::now();
    let res = Session::connect_direct_with(
        &t,
        DirectAuth {
            base: AuthOptions {
                callback: Some(Arc::new(BlockingPassphrasePrompt { entered: entered_tx })),
                cancel: Some(cancel),
                ..Default::default()
            },
            private_key_pem: Some(SecretBytes::new(ed_enc_pem.as_bytes().to_vec())),
            ..Default::default()
        },
        Duration::from_secs(30),
        true,
    );
    canceller.join().unwrap();
    assert!(matches!(res, Err(SessionError::AuthCancelled)));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "blocked passphrase prompt must abort promptly on CancelToken (elapsed {:?})",
        start.elapsed()
    );
}

#[test]
fn url_only_callback_preserves_static_kbi_passphrase_required_and_key_rejected() {
    use crate::testing::{CheckUrlKbi, KbiChallenge};
    use russh::keys::PrivateKey;
    use russh::keys::ssh_key::private::{Ed25519Keypair, KeypairData};
    use russh::keys::ssh_key::{Cipher, Kdf, LineEnding};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct UrlOnlyCallback(AtomicUsize);
    impl AuthCallback for UrlOnlyCallback {
        fn on_check_url(&self, _url: &str) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct PromptUnsupportedLieCallback;
    impl AuthCallback for PromptUnsupportedLieCallback {
        fn supports_prompt(&self) -> bool {
            true
        }

        fn on_prompt(&self, _req: PromptRequest) -> PromptOutcome {
            PromptOutcome::Unsupported
        }
    }

    let device = TestKey::new(1);

    // Scenario A: Static password succeeds against a single-prompt hidden KBI server (PAM)
    // even when a URL-only callback (supports_prompt == false or PromptOutcome::Unsupported) is set.
    let pam_server = serve_with(
        &device,
        Options {
            reject_publickey: true,
            kbi_challenge: Some(KbiChallenge {
                name: String::new(),
                instructions: String::new(),
                prompts: vec![("Password: ".into(), false)],
                expected_answers: vec!["pam-secret".into()],
            }),
            ..Default::default()
        },
    );
    let t_pam = target(&pam_server);
    for cb in [
        Arc::new(UrlOnlyCallback(AtomicUsize::new(0))) as Arc<dyn AuthCallback>,
        Arc::new(PromptUnsupportedLieCallback) as Arc<dyn AuthCallback>,
    ] {
        let s = Session::connect_direct_with(
            &t_pam,
            DirectAuth {
                base: AuthOptions {
                    callback: Some(cb),
                    ..Default::default()
                },
                password: Some(SecretString::new("pam-secret".into())),
                ..Default::default()
            },
            Duration::from_secs(5),
            true,
        )
        .unwrap();
        assert_eq!(
            s.run("echo pam-ok", &[], None, Duration::from_secs(5))
                .unwrap(),
            "pam-ok\n"
        );
    }

    // Scenario B: Encrypted PEM with key_passphrase = None returns PassphraseRequired, not AuthCancelled.
    let ed_pk = PrivateKey::new(
        KeypairData::Ed25519(Ed25519Keypair::from_seed(&[33; 32])),
        "enc-test",
    )
    .unwrap();
    let ed_enc_pem = ed_pk
        .encrypt_with(
            Cipher::Aes256Ctr,
            Kdf::Bcrypt {
                salt: vec![9u8; 16],
                rounds: 4,
            },
            0x2233_4455,
            b"pem-secret",
        )
        .unwrap()
        .to_openssh(LineEnding::LF)
        .unwrap();
    let url_cb = Arc::new(UrlOnlyCallback(AtomicUsize::new(0)));
    assert!(matches!(
        Session::connect_direct_with(
            &t_pam,
            DirectAuth {
                base: AuthOptions {
                    callback: Some(url_cb.clone()),
                    ..Default::default()
                },
                private_key_pem: Some(SecretBytes::new(ed_enc_pem.as_bytes().to_vec())),
                ..Default::default()
            },
            Duration::from_secs(5),
            true,
        ),
        Err(SessionError::PassphraseRequired)
    ));
    assert!(matches!(
        resolve_direct_private_key(ed_enc_pem.as_bytes(), None, Some(&PromptUnsupportedLieCallback)),
        Err(SessionError::PassphraseRequired)
    ));

    // Scenario C: Rejected DeviceKey on a server advertising password + keyboard-interactive
    // returns KeyRejected, not AuthCancelled.
    let multi_auth_server = serve_with(
        &device,
        Options {
            reject_publickey: true,
            password: Some("server-pw".into()),
            kbi_challenge: Some(KbiChallenge {
                name: "PAM".into(),
                instructions: String::new(),
                prompts: vec![("Password: ".into(), false)],
                expected_answers: vec!["server-pw".into()],
            }),
            ..Default::default()
        },
    );
    let t_multi = target(&multi_auth_server);
    assert!(matches!(
        Session::connect_direct_with(
            &t_multi,
            DirectAuth {
                base: AuthOptions {
                    device_key: Some(device.clone()),
                    callback: Some(url_cb.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
            Duration::from_secs(5),
            true,
        ),
        Err(SessionError::KeyRejected)
    ));
    assert_eq!(url_cb.0.load(Ordering::SeqCst), 0);

    // Bonus: Prompt-only callback (supports_check_url == false) returns TailscaleCheckRequired
    // immediately instead of dropping the URL and timing out.
    struct PromptOnlyCallback;
    impl AuthCallback for PromptOnlyCallback {
        fn supports_check_url(&self) -> bool {
            false
        }

        fn supports_prompt(&self) -> bool {
            true
        }

        fn on_prompt(&self, _req: PromptRequest) -> PromptOutcome {
            PromptOutcome::Cancelled
        }
    }
    let check_server = serve_with(
        &device,
        Options {
            reject_publickey: true,
            check_url_kbi: Some(CheckUrlKbi {
                name: "Tailscale SSH".into(),
                instructions: "https://auth.example.com/check/no-url-handler".into(),
                prompts: vec![],
                approve: true,
                delay: Duration::from_secs(30),
            }),
            ..Default::default()
        },
    );
    let mut t_check = target(&check_server);
    t_check.allow_tailscale_ssh = true;
    let started = std::time::Instant::now();
    match Session::connect_direct_with(
        &t_check,
        DirectAuth {
            base: AuthOptions {
                allow_tailscale_ssh: true,
                callback: Some(Arc::new(PromptOnlyCallback)),
                check_timeout: Some(Duration::from_secs(30)),
                ..Default::default()
            },
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    ) {
        Err(SessionError::TailscaleCheckRequired(url)) => {
            assert_eq!(url, "https://auth.example.com/check/no-url-handler");
        }
        Err(e) => panic!("expected TailscaleCheckRequired, got {e}"),
        Ok(_) => panic!("expected TailscaleCheckRequired"),
    }
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn resolve_socket_uses_target_socket_or_probed_daemon_socket() {
    let mut probed = thurm_remote::ThurmInfo::current();
    probed.socket = "/tmp/probed-thurmd.sock".into();
    let info = HostInfo {
        os: "darwin".into(),
        arch: "arm64".into(),
        info: Some(probed),
        ..Default::default()
    };
    assert_eq!(
        resolve_socket(Some("/tmp/explicit.sock"), &info).unwrap(),
        "/tmp/explicit.sock"
    );
    assert_eq!(
        resolve_socket(None, &info).unwrap(),
        "/tmp/probed-thurmd.sock"
    );
    let missing = HostInfo { info: None, ..info };
    assert!(matches!(
        resolve_socket(None, &missing),
        Err(ConnectError::NotInstalled)
    ));
}

#[test]
fn open_socket_timeout_bounds_stalled_streamlocal_channels() {
    use russh::keys::{HashAlg, PublicKey};
    use russh::server::{self, Auth, Msg, Session as ServerSession};
    use russh::{Channel, ChannelId};

    #[derive(Clone)]
    struct StalledStreamLocal {
        allowed: PublicKey,
    }

    impl server::Handler for StalledStreamLocal {
        type Error = russh::Error;

        async fn auth_publickey(
            &mut self,
            _: &str,
            key: server::VerifiedPublicKey<'_>,
        ) -> Result<Auth, Self::Error> {
            Ok(if key.public_key.key_data() == self.allowed.key_data() {
                Auth::Accept
            } else {
                Auth::reject()
            })
        }

        async fn channel_open_direct_streamlocal(
            &mut self,
            _: Channel<Msg>,
            _: &str,
            reply: server::ChannelOpenHandle,
            _: &mut ServerSession,
        ) -> Result<(), Self::Error> {
            // Never accept or reject until dropped, simulating a stalled SSH channel open.
            std::mem::forget(reply);
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            _: ChannelId,
            _: &[u8],
            _: &mut ServerSession,
        ) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    let key = TestKey::new(3);
    let allowed = public_key(key.as_ref()).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut config = server::Config::default();
    config.keys = vec![crate::testing::host_key()];
    config.auth_rejection_time = Duration::from_millis(10);
    config.nodelay = true;
    let config = Arc::new(config);
    rt.spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let handler = StalledStreamLocal {
                allowed: allowed.clone(),
            };
            let config = config.clone();
            tokio::spawn(async move {
                if let Ok(running) = server::run_stream(config, tcp, handler).await {
                    let _ = running.await;
                }
            });
        }
    });

    let target = Target {
        host: "127.0.0.1".into(),
        port,
        user: "me".into(),
        host_keys: vec![
            crate::testing::host_key()
                .public_key()
                .fingerprint(HashAlg::Sha256)
                .to_string(),
        ],
        socket: Some("/tmp/stalled.sock".into()),
        allow_tailscale_ssh: false,
        ssh_compression: None,
        wireguard: None,
    };
    let session = Session::connect(&target, key, Duration::from_secs(5)).unwrap();
    let started = std::time::Instant::now();
    let err = session
        .open_socket_timeout("/tmp/stalled.sock", Duration::from_millis(150))
        .unwrap_err();
    assert!(
        matches!(err, SshError::Transient(ref msg) if msg.contains("timed out")),
        "{err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "open_socket_timeout waited too long: {:?}",
        started.elapsed()
    );
}

#[test]
fn ssh_stream_opener_carries_upload_and_download_end_to_end() {
    use std::io::Read as _;
    use thurm_client::stream::StreamOpener as _;
    use thurm_proto::stream::{StreamClose, StreamFrame};
    use thurm_remote::transfer::{self, Cancel, Downloaded, Upload};

    let dir = temp_dir("transfer");
    let socket = dir.join("d.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let uploaded = Arc::new(Mutex::new(Vec::<u8>::new()));
    let uploaded_s = uploaded.clone();
    let download_payload = b"downloaded-over-ssh".to_vec();
    let download_s = download_payload.clone();

    let server_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_s = server_stop.clone();
    listener.set_nonblocking(true).unwrap();
    let daemon_thread = std::thread::spawn(move || {
        let mut conns = Vec::new();
        while !stop_s.load(std::sync::atomic::Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let uploaded_s = uploaded_s.clone();
                    let download_s = download_s.clone();
                    conns.push(std::thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let mut r = std::io::BufReader::new(stream.try_clone().unwrap());
                        let mut w = stream;
                        while let Ok(Some(frame)) = codec::read_frame(&mut r) {
                            let env: Envelope = codec::decode(&frame).unwrap();
                            match env.request {
                                Request::Hello { .. } => {
                                    let msg = ServerMessage::Response {
                                        id: env.id,
                                        result: Ok(Response::Hello {
                                            version: thurm_proto::PROTOCOL_VERSION,
                                            daemon_pid: 1,
                                            restored: false,
                                            build: "test".into(),
                                            capabilities: thurm_proto::CAPABILITIES
                                                .iter()
                                                .map(|c| (*c).to_owned())
                                                .collect(),
                                        }),
                                    };
                                    w.write_all(&codec::encode(&msg).unwrap()).unwrap();
                                }
                                Request::UploadBegin { .. } => {
                                    let msg = ServerMessage::Response {
                                        id: env.id,
                                        result: Ok(Response::Ticket {
                                            ticket: "up-1".into(),
                                            expires_ms: 10_000,
                                        }),
                                    };
                                    w.write_all(&codec::encode(&msg).unwrap()).unwrap();
                                }
                                Request::DownloadBegin { path, .. } => {
                                    let msg = ServerMessage::Response {
                                        id: env.id,
                                        result: Ok(Response::Download(thurm_proto::DownloadInfo {
                                            ticket: Some("down-1".into()),
                                            expires_ms: 10_000,
                                            name: "note.txt".into(),
                                            path,
                                            size: download_s.len() as u64,
                                            modified: 0,
                                            version: None,
                                            not_modified: false,
                                        })),
                                    };
                                    w.write_all(&codec::encode(&msg).unwrap()).unwrap();
                                }
                                Request::StreamOpen { ticket } => {
                                    let msg = ServerMessage::Response {
                                        id: env.id,
                                        result: Ok(Response::Ok),
                                    };
                                    w.write_all(&codec::encode(&msg).unwrap()).unwrap();
                                    if ticket == "up-1" {
                                        while let Ok(Some(sf)) =
                                            thurm_proto::stream::read_frame(&mut r)
                                        {
                                            match sf {
                                                StreamFrame::Data(d) => {
                                                    uploaded_s.lock().unwrap().extend_from_slice(&d)
                                                }
                                                StreamFrame::End => {
                                                    let _ = thurm_proto::stream::write_frame(
                                                        &mut w,
                                                        &StreamFrame::Close(StreamClose::Ok),
                                                    );
                                                    break;
                                                }
                                                StreamFrame::Close(_) => break,
                                            }
                                        }
                                    } else if ticket == "down-1" {
                                        thurm_proto::stream::write_frame(
                                            &mut w,
                                            &StreamFrame::Data(download_s.clone()),
                                        )
                                        .unwrap();
                                        thurm_proto::stream::write_frame(&mut w, &StreamFrame::End)
                                            .unwrap();
                                        let _ = thurm_proto::stream::read_frame(&mut r);
                                        let _ = thurm_proto::stream::write_frame(
                                            &mut w,
                                            &StreamFrame::Close(StreamClose::Ok),
                                        );
                                    }
                                    break;
                                }
                                _ => {
                                    let msg = ServerMessage::Response {
                                        id: env.id,
                                        result: Ok(Response::Ok),
                                    };
                                    w.write_all(&codec::encode(&msg).unwrap()).unwrap();
                                }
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

    let key = TestKey::new(4);
    let server = serve(&key);
    let mut t = target(&server);
    t.socket = Some(socket.to_str().unwrap().to_owned());
    let session = Arc::new(Session::connect(&t, key, Duration::from_secs(5)).unwrap());
    let primary = session.open_socket(t.socket.as_deref().unwrap()).unwrap();
    let client = Client::from_stream(
        primary,
        "ios-test",
        false,
        crate::MOBILE_CAPABILITIES,
        |_| {},
        || {},
    )
    .unwrap();
    let opener = SshStreamOpener {
        session: session.clone(),
        socket: t.socket.clone().unwrap(),
    };

    // Sanity check direct open_raw + transfer::upload_on & download_on.
    let raw = opener.open_raw(Duration::from_secs(2)).unwrap();
    drop(raw);

    let files = [Upload::Data {
        name: "hello.txt".into(),
        data: b"uploaded-over-ssh".to_vec(),
    }];
    transfer::upload_on(
        client.as_ref(),
        &opener,
        1,
        &files,
        &Cancel::default(),
        |_| {},
    )
    .unwrap();
    assert_eq!(*uploaded.lock().unwrap(), b"uploaded-over-ssh");

    let dest = dir.join("downloaded.txt");
    let got = transfer::download_on(
        client.as_ref(),
        &opener,
        1,
        "note.txt",
        &dest,
        None,
        None,
        &Cancel::default(),
        |_| {},
    )
    .unwrap();
    assert!(matches!(got, Downloaded::Saved(_)));
    let mut read_back = Vec::new();
    std::fs::File::open(&dest)
        .unwrap()
        .read_to_end(&mut read_back)
        .unwrap();
    assert_eq!(read_back, download_payload);

    drop(client);
    drop(opener);
    drop(session);
    server_stop.store(true, std::sync::atomic::Ordering::Release);
    daemon_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn forwards_carry_traffic_end_to_end_over_ssh_stream_opener() {
    use std::io::Read as _;
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use thurm_proto::stream::{StreamClose, StreamFrame};
    use thurm_remote::forward::{ClientRegistryProvider, Endpoint, Forwards};

    let dir = temp_dir("ssh-fwd");
    let socket = dir.join("d.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();

    let server_stop = Arc::new(AtomicBool::new(false));
    let stop_flag = server_stop.clone();
    let daemon_thread = std::thread::spawn(move || {
        let mut conns = Vec::new();
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    conns.push(std::thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let mut r = stream.try_clone().unwrap();
                        let mut w = stream;
                        while let Ok(Some(frame)) = codec::read_frame(&mut r) {
                            let env: Envelope = codec::decode(&frame).unwrap();
                            match env.request {
                                Request::Hello { .. } => {
                                    let msg = ServerMessage::Response {
                                        id: env.id,
                                        result: Ok(Response::Hello {
                                            version: thurm_proto::PROTOCOL_VERSION,
                                            daemon_pid: 1,
                                            restored: false,
                                            build: "test".into(),
                                            capabilities: thurm_proto::CAPABILITIES
                                                .iter()
                                                .map(|c| (*c).to_owned())
                                                .collect(),
                                        }),
                                    };
                                    w.write_all(&codec::encode(&msg).unwrap()).unwrap();
                                }
                                Request::DialBegin { port } | Request::DialAt { port, .. } => {
                                    let msg = ServerMessage::Response {
                                        id: env.id,
                                        result: Ok(Response::Ticket {
                                            ticket: format!("fwd-{port}"),
                                            expires_ms: 10_000,
                                        }),
                                    };
                                    w.write_all(&codec::encode(&msg).unwrap()).unwrap();
                                }
                                Request::StreamOpen { ticket } => {
                                    let msg = ServerMessage::Response {
                                        id: env.id,
                                        result: Ok(Response::Ok),
                                    };
                                    w.write_all(&codec::encode(&msg).unwrap()).unwrap();
                                    let prefix = format!("{ticket}:");
                                    while let Ok(Some(sf)) = thurm_proto::stream::read_frame(&mut r)
                                    {
                                        match sf {
                                            StreamFrame::Data(mut d) => {
                                                let mut reply = prefix.as_bytes().to_vec();
                                                reply.append(&mut d);
                                                let _ = thurm_proto::stream::write_frame(
                                                    &mut w,
                                                    &StreamFrame::Data(reply),
                                                );
                                            }
                                            StreamFrame::End => {
                                                let _ = thurm_proto::stream::write_frame(
                                                    &mut w,
                                                    &StreamFrame::End,
                                                );
                                                let _ = thurm_proto::stream::write_frame(
                                                    &mut w,
                                                    &StreamFrame::Close(StreamClose::Ok),
                                                );
                                                break;
                                            }
                                            StreamFrame::Close(_) => break,
                                        }
                                    }
                                    break;
                                }
                                _ => {
                                    let msg = ServerMessage::Response {
                                        id: env.id,
                                        result: Ok(Response::Ok),
                                    };
                                    w.write_all(&codec::encode(&msg).unwrap()).unwrap();
                                }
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

    let key = TestKey::new(5);
    let server = serve(&key);
    let mut t = target(&server);
    t.socket = Some(socket.to_str().unwrap().to_owned());
    let session = Arc::new(Session::connect(&t, key, Duration::from_secs(5)).unwrap());
    let primary = session.open_socket(t.socket.as_deref().unwrap()).unwrap();
    let client = Client::from_stream(
        primary,
        "ios-test",
        false,
        crate::MOBILE_CAPABILITIES,
        |_| {},
        || {},
    )
    .unwrap();
    let opener = Arc::new(SshStreamOpener {
        session: session.clone(),
        socket: t.socket.clone().unwrap(),
    });

    let registry = Arc::new(ClientRegistryProvider::new());
    let forwards = Forwards::with_provider(dir.join("forwards.json"), registry.clone());
    registry.attach(
        "ssh-host",
        Endpoint {
            client: client.clone(),
            opener,
            epoch: 1,
        },
    );
    forwards.check("ssh-host").unwrap();

    let (fw, new) = forwards.open("ssh-host", 5173, Some(0)).unwrap();
    assert!(new);

    let mut tcp = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    tcp.write_all(b"hello").unwrap();
    let mut buf = [0u8; 14];
    tcp.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"fwd-5173:hello");
    drop(tcp);

    forwards.close(fw.id).unwrap();
    drop(forwards);
    drop(registry);
    drop(client);
    drop(session);
    server_stop.store(true, Ordering::Release);
    daemon_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ssh_connects_over_real_wireguard_tunnel_and_enforces_host_keys_and_allowed_ips() {
    use std::sync::atomic::AtomicBool;
    use thurm_remote::wireguard::WireGuardSpec;

    let key = testing::TestKey::new(77);
    let server = testing::serve(&key);
    let server_port = server.port;

    let (peer_a, peer_b) = thurm_wg::testing::make_peer_pair(1280);
    let peer_a = Arc::new(peer_a);
    let peer_b = Arc::new(peer_b);

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let peer_b_srv = Arc::clone(&peer_b);
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let bridge_thread = std::thread::spawn(move || {
        let mut ready_tx = Some(ready_tx);
        let mut proxies = Vec::new();
        while !stop_srv.load(Ordering::Acquire) {
            let Ok(listener) = peer_b_srv.bind_listener(2222) else {
                break;
            };
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(());
            }
            let wg_stream = match listener.accept(Duration::from_secs(5)) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let tcp = std::net::TcpStream::connect(("127.0.0.1", server_port)).unwrap();
            proxies.push(std::thread::spawn(move || {
                let (mut wg_r, mut wg_w) = wg_stream.into_split();
                let mut tcp_r = tcp.try_clone().unwrap();
                let mut tcp_w = tcp;
                let up = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut wg_r, &mut tcp_w);
                    let _ = tcp_w.shutdown(std::net::Shutdown::Both);
                });
                let _ = std::io::copy(&mut tcp_r, &mut wg_w);
                let _ = wg_w.shutdown();
                let _ = up.join();
            }));
        }
        for p in proxies {
            let _ = p.join();
        }
    });
    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("bridge listener ready");

    let base_target = testing::target(&server);
    let wg_target = Target {
        host: "10.66.66.1".into(),
        port: 2222,
        user: base_target.user.clone(),
        host_keys: base_target.host_keys.clone(),
        socket: None,
        allow_tailscale_ssh: false,
        ssh_compression: Some(false),
        wireguard: Some(WireGuardSpec {
            profile: Some("test".into()),
            private_key: Some("AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=".into()),
            preshared_key: Some("AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=".into()),
            conf: Some("[Interface]\nPrivateKey = SUPER_SECRET\n".into()),
            ..Default::default()
        }),
    };
    let dbg = format!("{wg_target:?}");
    assert!(!dbg.contains("AQEBAQEBAQE"));
    assert!(!dbg.contains("AwMDAwMDAwM"));
    assert!(!dbg.contains("SUPER_SECRET"));
    assert!(dbg.contains("[REDACTED]"));

    // 1. Successful SSH handshake + device key auth + exec over WireGuard.
    let session = Session::connect_wg_checked_with_auth(
        Arc::clone(&peer_a),
        &wg_target,
        AuthOptions {
            device_key: Some(key.clone()),
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
    )
    .expect("SSH over WireGuard must succeed");
    let out = session
        .run("printf wg-ssh-ok", &[], None, Duration::from_secs(5))
        .unwrap();
    assert_eq!(out, "wg-ssh-ok");
    drop(session);

    // 2. Host-key mismatch / unknown host key fails closed over WireGuard too.
    let unpinned = Target {
        host_keys: Vec::new(),
        ..wg_target.clone()
    };
    let err = Session::connect_wg_checked_with_auth(
        Arc::clone(&peer_a),
        &unpinned,
        AuthOptions {
            device_key: Some(key.clone()),
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
    )
    .err()
    .expect("unpinned host key must fail");
    assert!(matches!(err, SessionError::UnknownHostKey(_)), "{err:?}");

    // 3. Disallowed IP fails closed without touching OS TCP.
    let disallowed = Target {
        host: "8.8.8.8".into(),
        ..wg_target
    };
    let err = Session::connect_wg_checked_with_auth(
        Arc::clone(&peer_a),
        &disallowed,
        AuthOptions {
            device_key: Some(key),
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
    )
    .err()
    .expect("disallowed IP must fail");
    assert!(
        matches!(err, SessionError::Ssh(SshError::Attention(ref m)) if m.contains("AllowedIPs")),
        "{err:?}"
    );

    stop.store(true, Ordering::Release);
    peer_b.shutdown();
    drop(peer_a);
    drop(peer_b);
    let _ = bridge_thread.join();
}

#[cfg(all(unix, not(target_os = "ios")))]
fn spawn_mock_agent(
    sock_path: &std::path::Path,
    blobs: Vec<(Vec<u8>, Option<p256::ecdsa::SigningKey>)>,
) -> Arc<AtomicBool> {
    use std::io::Read as _;
    use p256::ecdsa::signature::Signer as _;

    let stop = Arc::new(AtomicBool::new(false));
    let listener = UnixListener::bind(sock_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop_flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            let mut stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            loop {
                let mut len_buf = [0u8; 4];
                if stream.read_exact(&mut len_buf).is_err() {
                    break;
                }
                let len = u32::from_be_bytes(len_buf) as usize;
                let mut req = vec![0u8; len];
                if stream.read_exact(&mut req).is_err() || req.is_empty() {
                    break;
                }
                let mut reply = Vec::new();
                match req[0] {
                    11 => {
                        // SSH_AGENTC_REQUEST_IDENTITIES -> SSH_AGENT_IDENTITIES_ANSWER (12)
                        reply.push(12);
                        reply.extend_from_slice(&(blobs.len() as u32).to_be_bytes());
                        for (blob, _) in &blobs {
                            put_string(&mut reply, blob);
                            put_string(&mut reply, b"test-agent-key");
                        }
                    }
                    13 => {
                        // SSH_AGENTC_SIGN_REQUEST -> key_blob + data + flags
                        let mut pos = 1usize;
                        let read_bytes = |buf: &[u8], pos: &mut usize| -> Option<Vec<u8>> {
                            if *pos + 4 > buf.len() {
                                return None;
                            }
                            let n = u32::from_be_bytes(buf[*pos..*pos + 4].try_into().ok()?)
                                as usize;
                            *pos += 4;
                            if *pos + n > buf.len() {
                                return None;
                            }
                            let out = buf[*pos..*pos + n].to_vec();
                            *pos += n;
                            Some(out)
                        };
                        let key_blob = read_bytes(&req, &mut pos).unwrap();
                        let data = read_bytes(&req, &mut pos).unwrap();
                        if let Some((_, Some(sk))) = blobs.iter().find(|(b, _)| *b == key_blob) {
                            let sig: p256::ecdsa::Signature = sk.sign(&data);
                            reply.push(14); // SSH_AGENT_SIGN_RESPONSE
                            append_signature(&mut reply, &sig.to_bytes()).unwrap();
                        } else {
                            reply.push(5); // SSH_AGENT_FAILURE
                        }
                    }
                    _ => reply.push(5),
                }
                let mut frame = (reply.len() as u32).to_be_bytes().to_vec();
                frame.extend_from_slice(&reply);
                if stream.write_all(&frame).is_err() {
                    break;
                }
            }
        }
    });
    stop
}

#[cfg(all(unix, not(target_os = "ios")))]
#[test]
fn agent_auth_filters_rsa_validates_socket_permissions_and_supports_launchd_style() {
    use std::os::unix::fs::PermissionsExt as _;

    use russh::keys::ssh_key::private::{EcdsaKeypair, Ed25519Keypair, KeypairData};

    let dir = temp_dir("agent-auth");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Build RSA-2048 public blob (to verify RSA identities are skipped cleanly without signing),
    // an unaccepted Ed25519 identity, and an authorized ECDSA P-256 identity.
    let mut rsa_blob = Vec::new();
    put_string(&mut rsa_blob, b"ssh-rsa");
    put_mpint(&mut rsa_blob, &[0x01, 0x00, 0x01]);
    let mut rsa_mod = vec![0x81u8; 256];
    rsa_mod[255] = 0x01;
    put_mpint(&mut rsa_blob, &rsa_mod);

    let ed_pk = PrivateKey::new(
        KeypairData::Ed25519(Ed25519Keypair::from_seed(&[11u8; 32])),
        "ed25519",
    )
    .unwrap();
    let ed_blob = ed_pk.public_key().to_bytes().unwrap();

    let p256_sk = p256::SecretKey::from_slice(&[9u8; 32]).unwrap();
    let p256_signing = p256::ecdsa::SigningKey::from(p256_sk.clone());
    let p256_pk = PrivateKey::new(
        KeypairData::Ecdsa(EcdsaKeypair::NistP256 {
            public: p256_sk.public_key().into(),
            private: p256_sk.into(),
        }),
        "ecdsa",
    )
    .unwrap();
    let p256_blob = p256_pk.public_key().to_bytes().unwrap();

    let server = serve_with(
        &TestKey::new(99),
        Options {
            allowed_public_keys: vec![p256_pk.public_key().clone()],
            ..Default::default()
        },
    );
    let target = target(&server);

    // 1. Safe 0o600 socket works and skips RSA + unaccepted Ed25519 to authenticate with ECDSA.
    let sock_ok = dir.join("agent-ok.sock");
    let stop_ok = spawn_mock_agent(
        &sock_ok,
        vec![
            (rsa_blob, None),
            (ed_blob, None),
            (p256_blob, Some(p256_signing)),
        ],
    );
    std::fs::set_permissions(&sock_ok, std::fs::Permissions::from_mode(0o600)).unwrap();

    let session = Session::connect_direct_with(
        &target,
        DirectAuth {
            agent_socket: Some(sock_ok.clone()),
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    )
    .expect("ECDSA agent key should authenticate while skipping RSA");
    assert_eq!(
        session
            .run("printf agent-ok", &[], None, Duration::from_secs(5))
            .unwrap(),
        "agent-ok"
    );
    drop(session);

    // 2. launchd-style 0o666 socket inside private 0o700 user-owned directory succeeds.
    std::fs::set_permissions(&sock_ok, std::fs::Permissions::from_mode(0o666)).unwrap();
    let session = Session::connect_direct_with(
        &target,
        DirectAuth {
            agent_socket: Some(sock_ok.clone()),
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    )
    .expect("launchd 0o666 inside 0o700 dir should be permitted");
    drop(session);
    stop_ok.store(true, Ordering::Release);

    // 3. Managed `.ssh` transport boundary (`direct_enabled = false`) must reject agent_socket.
    assert!(matches!(
        Session::connect_transport(
            ConnectTransport::Tcp((target.host.clone(), target.port)),
            &target,
            DirectAuth {
                agent_socket: Some(sock_ok),
                ..Default::default()
            },
            false,
            Duration::from_secs(5),
            false,
        ),
        Err(SessionError::AuthFailed(_))
    ));

    // 4. Unsafe 0o666 socket inside 0o755 dir fails closed with UnsafeAgentSocket without connecting.
    let public_dir = dir.join("public");
    std::fs::create_dir_all(&public_dir).unwrap();
    std::fs::set_permissions(&public_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let bad_sock = public_dir.join("unsafe.sock");
    let _bad_listener = UnixListener::bind(&bad_sock).unwrap();
    std::fs::set_permissions(&bad_sock, std::fs::Permissions::from_mode(0o666)).unwrap();
    let err = Session::connect_direct_with(
        &target,
        DirectAuth {
            agent_socket: Some(bad_sock),
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    )
    .err()
    .expect("0o666 socket in 0o755 dir must fail closed");
    assert!(matches!(err, SessionError::UnsafeAgentSocket(_)), "{err:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(all(unix, not(target_os = "ios")))]
#[test]
fn agent_filters_rsa_ed25519_only_and_rejects_0o777_parent_dir() {
    use std::io::Read as _;
    use std::os::unix::fs::PermissionsExt as _;

    use russh::keys::ssh_key::private::{Ed25519Keypair, KeypairData};

    let dir = temp_dir("agent-rsa-ed");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut rsa_blob = Vec::new();
    put_string(&mut rsa_blob, b"ssh-rsa");
    put_mpint(&mut rsa_blob, &[0x01, 0x00, 0x01]);
    let mut rsa_mod = vec![0x81u8; 256];
    rsa_mod[255] = 0x01;
    put_mpint(&mut rsa_blob, &rsa_mod);

    let ed_pk = PrivateKey::new(
        KeypairData::Ed25519(Ed25519Keypair::from_seed(&[29u8; 32])),
        "ed25519-agent",
    )
    .unwrap();
    let ed_blob = ed_pk.public_key().to_bytes().unwrap();

    let server = serve_with(
        &TestKey::new(98),
        Options {
            allowed_public_keys: vec![ed_pk.public_key().clone()],
            ..Default::default()
        },
    );
    let target = target(&server);

    let priv_dir = dir.join("launchd_priv");
    std::fs::create_dir_all(&priv_dir).unwrap();
    std::fs::set_permissions(&priv_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launchd_sock = priv_dir.join("agent.sock");

    let sign_calls = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let sign_calls_srv = Arc::clone(&sign_calls);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let listener = UnixListener::bind(&launchd_sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::fs::set_permissions(&launchd_sock, std::fs::Permissions::from_mode(0o666)).unwrap();

    let rsa_blob_srv = rsa_blob.clone();
    let ed_blob_srv = ed_blob.clone();
    let ed_pk_srv = ed_pk.clone();
    let handle = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::Acquire) {
            let mut stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            loop {
                let mut len_buf = [0u8; 4];
                if stream.read_exact(&mut len_buf).is_err() {
                    break;
                }
                let len = u32::from_be_bytes(len_buf) as usize;
                let mut req = vec![0u8; len];
                if stream.read_exact(&mut req).is_err() || req.is_empty() {
                    break;
                }
                let mut reply = Vec::new();
                match req[0] {
                    11 => {
                        reply.push(12);
                        reply.extend_from_slice(&2u32.to_be_bytes());
                        put_string(&mut reply, &rsa_blob_srv);
                        put_string(&mut reply, b"rsa-ignored");
                        put_string(&mut reply, &ed_blob_srv);
                        put_string(&mut reply, b"ed-accepted");
                    }
                    13 => {
                        let mut pos = 1usize;
                        let n = u32::from_be_bytes(req[pos..pos + 4].try_into().unwrap()) as usize;
                        pos += 4;
                        let key_blob = req[pos..pos + n].to_vec();
                        pos += n;
                        let dn = u32::from_be_bytes(req[pos..pos + 4].try_into().unwrap()) as usize;
                        pos += 4;
                        let data = req[pos..pos + dn].to_vec();
                        sign_calls_srv.lock().unwrap().push(key_blob.clone());
                        if key_blob == ed_blob_srv {
                            let sig: russh::keys::ssh_key::Signature =
                                <_ as russh::keys::signature::Signer<_>>::sign(&ed_pk_srv, &data);
                            let mut sig_blob = Vec::new();
                            put_string(&mut sig_blob, b"ssh-ed25519");
                            put_string(&mut sig_blob, sig.as_bytes());
                            reply.push(14);
                            put_string(&mut reply, &sig_blob);
                        } else {
                            reply.push(5);
                        }
                    }
                    _ => reply.push(5),
                }
                let mut frame = (reply.len() as u32).to_be_bytes().to_vec();
                frame.extend_from_slice(&reply);
                if stream.write_all(&frame).is_err() {
                    break;
                }
            }
        }
    });

    // 1. launchd-style 0o666 inside 0o700 user-owned directory succeeds and sends ONLY Ed25519.
    let session = Session::connect_direct_with(
        &target,
        DirectAuth {
            agent_socket: Some(launchd_sock),
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    )
    .expect("Ed25519 agent identity inside 0o700 launchd dir must succeed");
    assert_eq!(
        session
            .run("printf ed-agent-ok", &[], None, Duration::from_secs(5))
            .unwrap(),
        "ed-agent-ok"
    );
    drop(session);

    let recorded = sign_calls.lock().unwrap().clone();
    assert_eq!(recorded, vec![ed_blob], "RSA identity must never be signed");

    // 2. 0o666 socket inside world-writable 0o777 directory fails closed with UnsafeAgentSocket.
    let world_dir = dir.join("world_open");
    std::fs::create_dir_all(&world_dir).unwrap();
    std::fs::set_permissions(&world_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let world_sock = world_dir.join("agent.sock");
    let _world_listener = UnixListener::bind(&world_sock).unwrap();
    std::fs::set_permissions(&world_sock, std::fs::Permissions::from_mode(0o666)).unwrap();
    let err = Session::connect_direct_with(
        &target,
        DirectAuth {
            agent_socket: Some(world_sock),
            ..Default::default()
        },
        Duration::from_secs(5),
        true,
    )
    .err()
    .expect("0o666 socket in 0o777 dir must fail closed");
    assert!(matches!(err, SessionError::UnsafeAgentSocket(_)), "{err:?}");

    stop.store(true, Ordering::Release);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn probe_host_key_captures_key_without_authenticating() {
    let key = TestKey::new(44);
    let server = serve(&key);
    let mut t = target(&server);
    let expected_fp = t.host_keys[0].clone();
    // Probe works even with no pinned host keys and no credentials/DeviceKey.
    t.host_keys.clear();
    let probe = Session::probe_host_key(&t, Duration::from_secs(5), None)
        .expect("host key probe must succeed without auth");
    assert_eq!(probe.algorithm, "ssh-ed25519");
    assert_eq!(probe.fingerprint, expected_fp);
}

#[test]
fn probe_host_key_over_pooled_wg_spec_leaves_pool_entry_intact() {
    use thurm_remote::wireguard::{WgPool, WireGuardSpec};
    use thurm_wg::{SecretKey, WgConfig, WgEndpoint, WgPeerConfig, WgTunnel};

    let key = testing::TestKey::new(78);
    let server = testing::serve(&key);
    let server_port = server.port;

    let key_a_b64 = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    let key_a = SecretKey::from_base64(key_a_b64).unwrap();
    let pub_a = key_a.public_key();
    let key_b = SecretKey::from_base64("AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=").unwrap();
    let pub_b = key_b.public_key();

    let cfg_b = WgConfig {
        private_key: key_b,
        addresses: vec!["10.66.66.1/24".parse().unwrap()],
        mtu: 1280,
        dns: vec![],
        peer: WgPeerConfig {
            public_key: pub_a,
            preshared_key: None,
            endpoint: WgEndpoint::Ip("127.0.0.1:1".parse().unwrap()),
            allowed_ips: vec!["10.66.66.2/32".parse().unwrap()],
            persistent_keepalive: None,
        },
    };
    let peer_b = Arc::new(WgTunnel::connect(cfg_b).unwrap());

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let peer_b_srv = Arc::clone(&peer_b);
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let bridge_thread = std::thread::spawn(move || {
        let mut ready_tx = Some(ready_tx);
        let mut proxies = Vec::new();
        while !stop_srv.load(Ordering::Acquire) {
            let Ok(listener) = peer_b_srv.bind_listener(2223) else {
                break;
            };
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(());
            }
            let wg_stream = match listener.accept(Duration::from_secs(5)) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let tcp = std::net::TcpStream::connect(("127.0.0.1", server_port)).unwrap();
            proxies.push(std::thread::spawn(move || {
                let (mut wg_r, mut wg_w) = wg_stream.into_split();
                let mut tcp_r = tcp.try_clone().unwrap();
                let mut tcp_w = tcp;
                let up = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut wg_r, &mut tcp_w);
                    let _ = tcp_w.shutdown(std::net::Shutdown::Both);
                });
                let _ = std::io::copy(&mut tcp_r, &mut wg_w);
                let _ = wg_w.shutdown();
                let _ = up.join();
            }));
        }
        for p in proxies {
            let _ = p.join();
        }
    });
    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("bridge listener ready");

    let spec = WireGuardSpec {
        profile: Some(format!("probe-wg-pool-test-{}", std::process::id())),
        endpoint: Some(peer_b.local_udp_addr().to_string()),
        server_public_key: Some(pub_b.to_base64()),
        private_key: Some(key_a_b64.into()),
        address: Some("10.66.66.2/24".into()),
        allowed_ips: Some(vec!["10.66.66.1/32".into()]),
        ..Default::default()
    };
    let cfg_a = spec.resolve().unwrap();
    let pool_key = spec.pool_key(&cfg_a);
    let pooled_before = WgPool::shared().get_or_connect(&pool_key, cfg_a.clone()).unwrap();

    let mut wg_target = testing::target(&server);
    let expected_fp = wg_target.host_keys[0].clone();
    wg_target.host = "10.66.66.1".into();
    wg_target.port = 2223;
    wg_target.host_keys.clear();
    wg_target.wireguard = Some(spec);

    let probe = Session::probe_host_key(&wg_target, Duration::from_secs(5), None)
        .expect("host-key probe over pooled WireGuard must succeed");
    assert_eq!(probe.algorithm, "ssh-ed25519");
    assert_eq!(probe.fingerprint, expected_fp);

    let pooled_after = WgPool::shared().get_or_connect(&pool_key, cfg_a).unwrap();
    assert!(
        Arc::ptr_eq(&pooled_before, &pooled_after),
        "ProbeHandler returning Ok(false) must not evict the pooled WireGuard tunnel"
    );

    drop(pooled_before);
    drop(pooled_after);
    WgPool::shared().invalidate(&pool_key);
    stop.store(true, Ordering::Release);
    peer_b.shutdown();
    drop(peer_b);
    let _ = bridge_thread.join();
}

#[cfg(target_vendor = "apple")]
#[test]
fn open_socket_sets_so_nosigpipe() {
    use std::ffi::{c_int, c_void};
    use std::os::fd::AsRawFd;

    const SOL_SOCKET: c_int = 0xffff;
    const SO_NOSIGPIPE: c_int = 0x1022;
    unsafe extern "C" {
        fn getsockopt(
            socket: c_int,
            level: c_int,
            option_name: c_int,
            option_value: *mut c_void,
            option_len: *mut u32,
        ) -> c_int;
    }

    let dir = temp_dir("nosigpipe");
    let socket = dir.join("d.sock");
    let _ln = UnixListener::bind(&socket).unwrap();
    let key = TestKey::new(1);
    let server = serve(&key);
    let s = Session::connect(&target(&server), key, Duration::from_secs(5)).unwrap();
    let stream = s.open_socket(socket.to_str().unwrap()).unwrap();

    let mut val: c_int = 0;
    let mut len = std::mem::size_of::<c_int>() as u32;
    let rc = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_NOSIGPIPE,
            (&mut val as *mut c_int).cast(),
            &mut len,
        )
    };
    assert_eq!(
        rc,
        0,
        "getsockopt(SO_NOSIGPIPE) failed: {}",
        std::io::Error::last_os_error()
    );
    assert_ne!(val, 0, "ssh forwarded socket must set SO_NOSIGPIPE");
    let _ = std::fs::remove_dir_all(&dir);
}
