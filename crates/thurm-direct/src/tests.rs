//! The server driven by the app's own client, against the in-process ssh server of
//! `thurm_ssh::testing` (shells are a local `sh`; mosh is the local `mosh-server`, when there).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use thurm_client::Client;
use thurm_proto::{CreatePane, Event, PaneSize, Request, Response};
use thurm_ssh::testing::{Options, TestKey, TestServer, serve as ssh_server, serve_with, target};

use super::*;

/// Held by the tests that widen `SSH_START_DELAY_MS`, which all servers here read.
static DELAY: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

fn direct_target(server: &TestServer, mode: Mode) -> DirectTarget {
    let t = target(server);
    DirectTarget {
        host: t.host,
        port: t.port,
        user: t.user,
        host_keys: t.host_keys,
        mode,
        mosh_server: None,
        mosh_ports: None,
        allow_tailscale_ssh: false,
        ssh_compression: None,
        wireguard: None,
    }
}

struct App {
    client: Arc<Client>,
    events: mpsc::Receiver<Event>,
    _direct: Direct,
}

fn open(server: &TestServer, key: Arc<TestKey>, mode: Mode) -> App {
    let (stream, direct) = super::serve(direct_target(server, mode), key).unwrap();
    let (tx, events) = mpsc::channel();
    let client = Client::from_stream(
        stream,
        "ios-test",
        false,
        &[thurm_proto::CAP_MOBILE],
        move |ev| {
            let _ = tx.send(ev);
        },
        || {},
    )
    .unwrap();
    App {
        client,
        events,
        _direct: direct,
    }
}

fn size(cols: u16, rows: u16) -> PaneSize {
    PaneSize {
        cols,
        rows,
        cell_width: 8,
        cell_height: 16,
    }
}

impl App {
    fn create(&self) -> PaneId {
        let req = CreatePane {
            command: None,
            cwd: None,
            env: vec![],
            size: size(80, 24),
            agent_preset: None,
            inherit_cwd_from: None,
            hold: false,
            fork_from: None,
        };
        match self.client.request(Request::CreatePane(req)) {
            Ok(Response::PaneCreated { pane }) => pane,
            other => panic!("{other:?}"),
        }
    }

    /// Waits for an event `pick` takes, skipping the others.
    fn wait<T>(&self, what: &str, mut pick: impl FnMut(Event) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let ev = self
                .events
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no {what}"));
            if let Some(t) = pick(ev) {
                return t;
            }
        }
    }

    /// Waits until `pane`'s output has shown `text`.
    fn wait_output(&self, pane: PaneId, text: &str) {
        let mut seen = Vec::new();
        self.wait(text, |ev| match ev {
            Event::Output { pane: p, data } if p == pane => {
                seen.extend(data);
                String::from_utf8_lossy(&seen).contains(text).then_some(())
            }
            Event::Attach { pane: p, state, .. } if p == pane => {
                seen.extend(state);
                String::from_utf8_lossy(&seen).contains(text).then_some(())
            }
            _ => None,
        });
    }

    fn panes(&self) -> Vec<PaneInfo> {
        match self.client.request(Request::ListPanes) {
            Ok(Response::Panes(p)) => p,
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn serves_ssh_shells_as_panes() {
    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let app = open(&server, key, Mode::Ssh);
    let one = app.create();
    let two = app.create();
    assert_ne!(one, two);
    let panes = app.panes();
    assert_eq!(panes.iter().map(|p| p.id).collect::<Vec<_>>(), [one, two]);
    assert!(
        panes
            .iter()
            .all(|p| p.alive && p.program.as_ref().unwrap().id == "ssh")
    );
    assert_eq!(panes[0].title, "me@127.0.0.1");

    app.client.send(Request::Subscribe { pane: one }).unwrap();
    app.wait("attach", |ev| {
        matches!(ev, Event::Attach { pane, .. } if pane == one).then_some(())
    });
    app.client
        .send(Request::Input {
            pane: one,
            data: b"echo from-one-$((40+2))\n".to_vec(),
        })
        .unwrap();
    app.wait_output(one, "from-one-42");

    app.client
        .send(Request::Resize {
            pane: one,
            size: size(100, 30),
        })
        .unwrap();
    let resized = app.wait("resized", |ev| match ev {
        Event::Resized { pane, size } if pane == one => Some(size),
        _ => None,
    });
    assert_eq!((resized.cols, resized.rows), (100, 30));

    // No window to place panes in: they stay loose.
    assert!(app.client.request(Request::CheckUi).is_err());
    assert!(matches!(
        app.client.request(Request::GetLayout),
        Ok(Response::Layout(None))
    ));

    // A shell that exits closes its pane.
    app.client
        .send(Request::Input {
            pane: two,
            data: b"exit 3\n".to_vec(),
        })
        .unwrap();
    let code = app.wait("exit", |ev| match ev {
        Event::PaneExited { pane, code } if pane == two => Some(code),
        _ => None,
    });
    assert_eq!(code, Some(3));
    app.wait("close", |ev| {
        matches!(ev, Event::PaneClosed { pane } if pane == two).then_some(())
    });

    assert!(matches!(
        app.client.request(Request::ClosePane { pane: one }),
        Ok(Response::Ok)
    ));
    app.wait("close", |ev| {
        matches!(ev, Event::PaneClosed { pane } if pane == one).then_some(())
    });
    assert!(app.panes().is_empty());
    let sizes = server.sizes.lock().unwrap().clone();
    assert!(sizes.contains(&("".into(), 100, 30)), "{sizes:?}");
}

#[test]
fn reports_host_keys_to_trust() {
    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let mut t = direct_target(&server, Mode::Ssh);
    let expected = t.host_keys[0].clone();
    t.host_keys.clear();
    match super::serve(t.clone(), key.clone()) {
        Err(DirectError::UnknownHostKey(k)) => assert_eq!(k, expected),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("served an untrusted host"),
    }
    t.host_keys = vec!["SHA256:other".into()];
    assert!(matches!(
        super::serve(t, key),
        Err(DirectError::HostKeyChanged(_))
    ));
    let t = direct_target(&server, Mode::Ssh);
    assert!(matches!(
        super::serve(t, TestKey::new(2)),
        Err(DirectError::KeyRejected)
    ));
}

/// With `mosh-server` on this machine, a mosh pane; without, the ssh fallback says why.
#[test]
fn serves_mosh_sessions_or_falls_back_to_ssh() {
    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let app = open(&server, key, Mode::Mosh);
    let pane = app.create();
    let info = app.panes().into_iter().find(|p| p.id == pane).unwrap();
    let transport = info.program.unwrap().id;
    app.client.send(Request::Subscribe { pane }).unwrap();
    app.wait("attach", |ev| {
        matches!(ev, Event::Attach { pane: p, .. } if p == pane).then_some(())
    });
    if transport == "ssh" {
        eprintln!("no mosh-server here: checked the fallback only");
        app.client
            .send(Request::Input {
                pane,
                data: b"echo fell-back\n".to_vec(),
            })
            .unwrap();
        app.wait_output(pane, "fell-back");
        return;
    }
    assert_eq!(transport, "mosh");
    app.client
        .send(Request::Input {
            pane,
            // Use `printf` rather than POSIX `$((...))` so `fish` and POSIX shells alike
            // evaluate `"over-mosh-42"` without echoing the target string in the typed input.
            data: b"printf 'over-mosh-%d\\n' 42\r".to_vec(),
        })
        .unwrap();
    app.wait_output(pane, "over-mosh-42");
    app._direct.wake();
    app.client
        .send(Request::Input {
            pane,
            data: b"echo after-wake\r".to_vec(),
        })
        .unwrap();
    app.wait_output(pane, "after-wake");
    // The shell exits: mosh says so, and the pane closes.
    app.client
        .send(Request::Input {
            pane,
            data: b"exit\r".to_vec(),
        })
        .unwrap();
    app.wait("close", |ev| {
        matches!(ev, Event::PaneClosed { pane: p } if p == pane).then_some(())
    });
}

/// A `mosh-server` that takes a second to start, so a close can come while it does; `None`
/// without mosh-server here.
fn slow_mosh_server(name: &str) -> Option<String> {
    let out = std::process::Command::new("sh")
        .args(["-c", "command -v mosh-server"])
        .output()
        .ok()?;
    let real = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if real.is_empty() {
        return None;
    }
    let path = format!("/tmp/thurm-direct-{name}-{}.sh", std::process::id());
    std::fs::write(&path, format!("#!/bin/sh\nsleep 1\nexec {real} \"$@\"\n")).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    Some(path)
}

/// Whether a mosh-server listening on `port` (as started here) runs.
fn mosh_server_on(port: &str) -> bool {
    std::process::Command::new("pgrep")
        .args(["-f", &format!("mosh-server new .*-p {port}")])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn wait_gone(port: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while mosh_server_on(port) {
        assert!(
            Instant::now() < deadline,
            "the mosh-server on {port} kept running"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Opens a mosh pane through the slow server on `port` in the background; returns the
/// request's outcome and the pane's id once it shows (still starting).
fn start_slowly(
    server: &TestServer,
    key: Arc<TestKey>,
    port: &str,
    slow: String,
) -> (
    App,
    std::thread::JoinHandle<Result<Response, String>>,
    PaneId,
) {
    let mut t = direct_target(server, Mode::MoshOnly);
    t.mosh_server = Some(slow);
    t.mosh_ports = Some(port.into());
    let (stream, direct) = super::serve(t, key).unwrap();
    let (tx, events) = mpsc::channel();
    let client = Client::from_stream(
        stream,
        "ios-test",
        false,
        &[thurm_proto::CAP_MOBILE],
        move |ev| {
            let _ = tx.send(ev);
        },
        || {},
    )
    .unwrap();
    let app = App {
        client,
        events,
        _direct: direct,
    };
    let c = app.client.clone();
    let creating = std::thread::spawn(move || {
        let req = CreatePane {
            command: None,
            cwd: None,
            env: vec![],
            size: size(80, 24),
            agent_preset: None,
            inherit_cwd_from: None,
            hold: false,
            fork_from: None,
        };
        c.request(Request::CreatePane(req))
            .map_err(|e| e.to_string())
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let pane = loop {
        if let Some(p) = app.panes().first() {
            break p.id;
        }
        assert!(Instant::now() < deadline, "the pane never showed");
        std::thread::sleep(Duration::from_millis(10));
    };
    (app, creating, pane)
}

#[test]
fn closing_a_pane_while_it_starts_ends_its_server() {
    let Some(slow) = slow_mosh_server("close") else {
        eprintln!("no mosh-server here; skipped");
        return;
    };
    let port = "60987";
    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let (app, creating, pane) = start_slowly(&server, key, port, slow.clone());
    assert!(matches!(
        app.client.request(Request::ClosePane { pane }),
        Ok(Response::Ok)
    ));
    let outcome = creating.join().unwrap();
    assert!(outcome.is_err(), "{outcome:?}");
    assert!(app.panes().is_empty());
    wait_gone(port);
    let _ = std::fs::remove_file(slow);
}

#[test]
fn disconnecting_while_a_pane_starts_ends_its_server() {
    let Some(slow) = slow_mosh_server("disconnect") else {
        eprintln!("no mosh-server here; skipped");
        return;
    };
    let port = "60988";
    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let (app, creating, _) = start_slowly(&server, key, port, slow.clone());
    // The app goes away while the server is still starting.
    drop(app);
    let _ = creating.join();
    // It starts after all, and is ended then.
    std::thread::sleep(Duration::from_millis(1500));
    wait_gone(port);
    let _ = std::fs::remove_file(slow);
}

/// A `mosh-server` that starts but whose UDP never answers (a firewall dropping it): a socket
/// that is bound and never read.
fn silent_mosh_server(name: &str) -> (String, std::net::UdpSocket) {
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    let path = format!("/tmp/thurm-direct-{name}-{}.sh", std::process::id());
    std::fs::write(
        &path,
        format!("#!/bin/sh\necho 'MOSH CONNECT {port} AAAAAAAAAAAAAAAAAAAAAA'\n"),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    (path, silent)
}

#[test]
fn mosh_without_udp_falls_back_to_ssh() {
    let (fake, _silent) = silent_mosh_server("silent-fallback");
    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let mut t = direct_target(&server, Mode::Mosh);
    t.mosh_server = Some(fake.clone());
    let (stream, direct) = super::serve(t, key).unwrap();
    let (tx, events) = mpsc::channel();
    let client = Client::from_stream(
        stream,
        "ios-test",
        false,
        &[thurm_proto::CAP_MOBILE],
        move |ev| {
            let _ = tx.send(ev);
        },
        || {},
    )
    .unwrap();
    let app = App {
        client,
        events,
        _direct: direct,
    };
    let pane = app.create();
    let info = app.panes().into_iter().find(|p| p.id == pane).unwrap();
    assert_eq!(info.program.unwrap().id, "ssh");
    app.client.send(Request::Subscribe { pane }).unwrap();
    app.wait_output(pane, "no answer from mosh-server over UDP");
    let _ = std::fs::remove_file(fake);
}

#[test]
fn mosh_and_ssh_both_failing_says_both() {
    let (fake, _silent) = silent_mosh_server("silent-both");
    let key = TestKey::new(1);
    let server = serve_with(
        &key,
        Options {
            no_pty: true,
            ..Default::default()
        },
    );
    let mut t = direct_target(&server, Mode::Mosh);
    t.mosh_server = Some(fake.clone());
    let (stream, _direct) = super::serve(t, key).unwrap();
    let client = Client::from_stream(
        stream,
        "ios-test",
        false,
        &[thurm_proto::CAP_MOBILE],
        |_| {},
        || {},
    )
    .unwrap();
    let req = CreatePane {
        command: None,
        cwd: None,
        env: vec![],
        size: size(80, 24),
        agent_preset: None,
        inherit_cwd_from: None,
        hold: false,
        fork_from: None,
    };
    match client.request(Request::CreatePane(req)) {
        Err(e) => {
            let e = e.to_string();
            assert!(e.starts_with("mosh: "), "{e}");
            assert!(e.contains("; then ssh: "), "{e}");
            assert!(e.contains("refused a terminal"), "{e}");
        }
        Ok(r) => panic!("{r:?}"),
    }
    let _ = std::fs::remove_file(fake);
}

#[test]
fn mosh_only_without_udp_fails_the_pane() {
    let (fake, _silent) = silent_mosh_server("silent-only");
    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let mut t = direct_target(&server, Mode::MoshOnly);
    t.mosh_server = Some(fake.clone());
    let (stream, _direct) = super::serve(t, key).unwrap();
    let client = Client::from_stream(
        stream,
        "ios-test",
        false,
        &[thurm_proto::CAP_MOBILE],
        |_| {},
        || {},
    )
    .unwrap();
    let req = CreatePane {
        command: None,
        cwd: None,
        env: vec![],
        size: size(80, 24),
        agent_preset: None,
        inherit_cwd_from: None,
        hold: false,
        fork_from: None,
    };
    match client.request(Request::CreatePane(req)) {
        Err(e) => assert!(e.to_string().contains("no answer from mosh-server"), "{e}"),
        Ok(r) => panic!("{r:?}"),
    }
    assert!(matches!(
        client.request(Request::ListPanes),
        Ok(Response::Panes(p)) if p.is_empty()
    ));
    let _ = std::fs::remove_file(fake);
}

/// A shell asking the terminal something as it starts (a prompt asking for the cursor, say)
/// gets its answer, even when it asks before the pane has the shell.
#[test]
fn a_shell_starting_with_a_terminal_query_gets_the_answer() {
    let key = TestKey::new(1);
    let server = serve_with(
        &key,
        Options {
            shell_init: Some(
                r#"printf '\033[c'; reply=$(dd bs=1 count=3 2>/dev/null); printf 'got:%s\n' "$reply" | cat -v"#
                    .into(),
            ),
            ..Default::default()
        },
    );
    let app = open(&server, key, Mode::Ssh);
    // The query comes before the pane has the shell.
    let _delay = DELAY.lock();
    super::SSH_START_DELAY_MS.store(500, Ordering::Relaxed);
    let pane = app.create();
    super::SSH_START_DELAY_MS.store(0, Ordering::Relaxed);
    app.client.send(Request::Subscribe { pane }).unwrap();
    app.wait_output(pane, "got:^[[?");
}

/// A shell whose channel ends (without an exit status: a dropped connection) before the pane
/// has it leaves an ended pane, not one with a shell installed after the fact.
#[test]
fn a_shell_ending_before_its_pane_has_it_stays_ended() {
    let key = TestKey::new(1);
    let server = serve_with(
        &key,
        Options {
            shell_init: Some("exit 0".into()),
            no_exit_status: true,
            ..Default::default()
        },
    );
    let app = open(&server, key, Mode::Ssh);
    let _delay = DELAY.lock();
    super::SSH_START_DELAY_MS.store(500, Ordering::Relaxed);
    let pane = app.create();
    super::SSH_START_DELAY_MS.store(0, Ordering::Relaxed);
    let info = app.panes().into_iter().find(|p| p.id == pane).unwrap();
    assert!(!info.alive);
    assert!(info.program.is_none(), "{:?}", info.program);
    app.client.send(Request::Subscribe { pane }).unwrap();
    app.wait_output(pane, "[connection lost]");
}

/// One exiting with its status before the pane has it closes the pane.
#[test]
fn a_shell_exiting_before_its_pane_has_it_closes_it() {
    let key = TestKey::new(1);
    let server = serve_with(
        &key,
        Options {
            shell_init: Some("exit 3".into()),
            ..Default::default()
        },
    );
    let app = open(&server, key, Mode::Ssh);
    let _delay = DELAY.lock();
    super::SSH_START_DELAY_MS.store(500, Ordering::Relaxed);
    let req = CreatePane {
        command: None,
        cwd: None,
        env: vec![],
        size: size(80, 24),
        agent_preset: None,
        inherit_cwd_from: None,
        hold: false,
        fork_from: None,
    };
    let created = app.client.request(Request::CreatePane(req));
    super::SSH_START_DELAY_MS.store(0, Ordering::Relaxed);
    assert!(created.is_err(), "{created:?}");
    assert!(app.panes().is_empty());
}

#[test]
fn interleaves_resolved_address_families_and_deduplicates() {
    let v6_a: SocketAddr = "[2001:db8::1]:22".parse().unwrap();
    let v6_b: SocketAddr = "[2001:db8::2]:22".parse().unwrap();
    let v4_a: SocketAddr = "192.0.2.1:22".parse().unwrap();
    let v4_b: SocketAddr = "192.0.2.2:22".parse().unwrap();
    assert_eq!(
        interleave_addrs(vec![v6_a, v6_a, v6_b, v4_a, v4_b, v4_a]),
        vec![v6_a, v4_a, v6_b, v4_b]
    );
    assert_eq!(
        interleave_addrs(vec![v4_a, v4_b, v6_a]),
        vec![v4_a, v6_a, v4_b]
    );
}

#[test]
fn pick_wake_ip_prefers_current_then_same_family_then_nat64() {
    let v4_a: SocketAddr = "192.0.2.1:22".parse().unwrap();
    let v4_b: SocketAddr = "192.0.2.2:22".parse().unwrap();
    let v6_nat64: SocketAddr = "[64:ff9b::192.0.2.1]:22".parse().unwrap();
    // Keeps current IP even if IPv6 is first in the new DNS answer.
    assert_eq!(
        pick_wake_ip(v4_a.ip(), &[v6_nat64, v4_a]),
        Some(v4_a.ip())
    );
    // Prefers same family when host's IPv4 moved.
    assert_eq!(
        pick_wake_ip(v4_a.ip(), &[v6_nat64, v4_b]),
        Some(v4_b.ip())
    );
    // Falls over to NAT64 IPv6 when IPv4 disappears on cellular.
    assert_eq!(
        pick_wake_ip(v4_a.ip(), &[v6_nat64]),
        Some(v6_nat64.ip())
    );
    assert_eq!(pick_wake_ip(v4_a.ip(), &[]), None);
}

#[test]
fn race_candidates_waits_for_sibling_after_auth_error() {
    let bad: SocketAddr = "192.0.2.1:22".parse().unwrap();
    let good: SocketAddr = "192.0.2.2:22".parse().unwrap();
    let won = Arc::new(AtomicBool::new(false));
    let res = race_candidates(
        "dual.example",
        &[bad, good],
        Duration::from_millis(5),
        won,
        Arc::new(AuthGate::new()),
        move |addr| {
            if addr == bad {
                Err(SessionError::KeyRejected)
            } else {
                std::thread::sleep(Duration::from_millis(30));
                Ok("connected-session")
            }
        },
        |_| {},
    );
    assert_eq!(res.unwrap(), ("connected-session", good.ip()));

    // When every candidate fails and one hit a non-transport auth error, surface the auth error.
    let won = Arc::new(AtomicBool::new(false));
    let key = TestKey::new(1);
    let err = race_candidates::<&str, _, _>(
        "dual.example",
        &[bad, good],
        Duration::from_millis(5),
        won,
        Arc::new(AuthGate::new()),
        move |addr| {
            if addr == bad {
                Err(SessionError::KeyRejected)
            } else {
                // Force a real transport-level SessionError::Ssh against an unserved loopback port.
                let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let closed_port = ln.local_addr().unwrap().port();
                drop(ln);
                let t = Target {
                    host: "127.0.0.1".into(),
                    port: closed_port,
                    user: "u".into(),
                    host_keys: vec![],
                    socket: None,
                    allow_tailscale_ssh: false,
                    ssh_compression: None,
                    wireguard: None,
                };
                match Session::connect_checked(&t, key.clone(), Duration::from_secs(1)) {
                    Ok(_) => unreachable!(),
                    Err(e) => Err(e),
                }
            }
        },
        |_| {},
    )
    .unwrap_err();
    assert!(matches!(err, DirectError::KeyRejected), "{err:?}");
}

#[test]
fn delayed_reconnect_finishing_after_shutdown_is_discarded() {
    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let t = direct_target(&server, Mode::Ssh);
    let (_stream, direct) = super::serve(t, key).unwrap();
    // Drop the existing SSH session so `session()` must reconnect.
    if let Some(old) = direct.inner.session.lock().current.take() {
        old.disconnect();
    }
    let _delay = DELAY.lock();
    super::RECONNECT_DELAY_MS.store(300, Ordering::Relaxed);
    let inner = direct.inner.clone();
    let reconnecting = std::thread::spawn(move || inner.session());
    // Wait until the worker enters `connecting = true`.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !direct.inner.session.lock().connecting {
        assert!(Instant::now() < deadline, "reconnect never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    direct.inner.shutdown();
    let outcome = reconnecting.join().unwrap();
    super::RECONNECT_DELAY_MS.store(0, Ordering::Relaxed);
    assert!(outcome.is_err(), "late reconnect must not succeed after shutdown");
    assert!(
        direct.inner.session.lock().current.is_none(),
        "late reconnect must not remain installed after shutdown"
    );
}

#[test]
fn racing_key_blocks_sibling_sign_until_auth_completes() {
    struct CountingKey {
        inner: Arc<TestKey>,
        signs: Arc<AtomicU64>,
    }
    impl DeviceKey for CountingKey {
        fn public_sec1(&self) -> Vec<u8> {
            self.inner.public_sec1()
        }
        fn sign(&self, data: &[u8]) -> Result<Vec<u8>, String> {
            self.signs.fetch_add(1, Ordering::SeqCst);
            self.inner.sign(data)
        }
    }

    let first: SocketAddr = "192.0.2.1:22".parse().unwrap();
    let second: SocketAddr = "192.0.2.2:22".parse().unwrap();

    // Case 1: first dial wins after a post-sign handshake delay; overlapping second dial must
    // block until first finishes and cancel without invoking `sign()` a second time.
    let signs = Arc::new(AtomicU64::new(0));
    let counting: Arc<dyn DeviceKey> = Arc::new(CountingKey {
        inner: TestKey::new(1),
        signs: signs.clone(),
    });
    let won = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(AuthGate::new());
    let won_for_dial = won.clone();
    let gate_for_dial = gate.clone();
    let res = race_candidates(
        "dual.example",
        &[first, second],
        Duration::from_millis(5),
        won,
        gate,
        move |addr| {
            let lease = DialAuthLease::new(gate_for_dial.clone(), won_for_dial.clone());
            let racing = Arc::new(RacingKey::new(counting.clone(), lease.clone()));
            if addr == first {
                racing.sign(b"auth-1").unwrap();
                // Simulate waiting for server USERAUTH_SUCCESS after sign() returns.
                std::thread::sleep(Duration::from_millis(60));
                lease.finish(true);
                Ok("first-won")
            } else {
                // Reaches sign() while `first` is still awaiting USERAUTH_SUCCESS.
                let signed = racing.sign(b"auth-2");
                lease.finish(false);
                assert!(signed.is_err(), "sibling should cancel after winner completes");
                Err(SessionError::KeyRejected)
            }
        },
        |_| {},
    );
    assert_eq!(res.unwrap(), ("first-won", first.ip()));
    assert_eq!(signs.load(Ordering::SeqCst), 1);

    // Case 2: first dial fails after signing; second dial must then be released to sign and win.
    let signs = Arc::new(AtomicU64::new(0));
    let counting: Arc<dyn DeviceKey> = Arc::new(CountingKey {
        inner: TestKey::new(1),
        signs: signs.clone(),
    });
    let won = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(AuthGate::new());
    let won_for_dial = won.clone();
    let gate_for_dial = gate.clone();
    let res = race_candidates(
        "dual.example",
        &[first, second],
        Duration::from_millis(5),
        won,
        gate,
        move |addr| {
            let lease = DialAuthLease::new(gate_for_dial.clone(), won_for_dial.clone());
            let racing = Arc::new(RacingKey::new(counting.clone(), lease.clone()));
            if addr == first {
                racing.sign(b"auth-1").unwrap();
                std::thread::sleep(Duration::from_millis(40));
                lease.finish(false);
                // The connection broke: another address may still work.
                Err(SessionError::Ssh(thurm_remote::SshError::Transient("reset".into())))
            } else {
                racing.sign(b"auth-2").unwrap();
                lease.finish(true);
                Ok("second-won")
            }
        },
        |_| {},
    );
    assert_eq!(res.unwrap(), ("second-won", second.ip()));
    assert_eq!(signs.load(Ordering::SeqCst), 2);
}

/// A rejected key is rejected at every address: the attempt ends after the grace, and no other
/// address prompts for the same key.
#[test]
fn a_rejected_key_ends_the_attempt_without_another_prompt() {
    let first: SocketAddr = "192.0.2.1:22".parse().unwrap();
    let second: SocketAddr = "192.0.2.2:22".parse().unwrap();
    let signs = Arc::new(AtomicU64::new(0));
    let key: Arc<dyn DeviceKey> = TestKey::new(1);
    let won = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(AuthGate::new());
    let (won_d, gate_d, signs_d) = (won.clone(), gate.clone(), signs.clone());
    let started = Instant::now();
    let res = race_candidates(
        "dual.example",
        &[first, second],
        Duration::from_millis(5),
        won,
        gate,
        move |addr| {
            let lease = DialAuthLease::new(gate_d.clone(), won_d.clone());
            let racing = RacingKey::new(key.clone(), lease.clone());
            if addr == first {
                racing.sign(b"auth-1").unwrap();
                signs_d.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(40));
                // As `connect_addrs_with_stagger` does: closed before the gate is released.
                gate_d.close();
                lease.finish(false);
                Err(SessionError::KeyRejected)
            } else {
                // Waits for its turn, then must not get one.
                let signed = racing.sign(b"auth-2");
                if signed.is_ok() {
                    signs_d.fetch_add(1, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_secs(2));
                lease.finish(false);
                Err(SessionError::KeyRejected)
            }
        },
        |_: &str| {},
    );
    assert!(matches!(res, Err(DirectError::KeyRejected)), "{:?}", res.err());
    assert!(started.elapsed() < FATAL_GRACE + Duration::from_millis(500), "{:?}", started.elapsed());
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(signs.load(Ordering::SeqCst), 1);
}

/// The host's key answers for every address: shown after the grace, not after slower dials time
/// out.
#[test]
fn a_host_key_answer_does_not_wait_for_slow_dials() {
    let first: SocketAddr = "192.0.2.1:22".parse().unwrap();
    let second: SocketAddr = "192.0.2.2:22".parse().unwrap();
    let started = Instant::now();
    let res = race_candidates(
        "dual.example",
        &[first, second],
        Duration::from_millis(5),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AuthGate::new()),
        move |addr| {
            if addr == first {
                std::thread::sleep(Duration::from_secs(2));
                Err::<&str, _>(SessionError::Ssh(thurm_remote::SshError::Transient("timed out".into())))
            } else {
                Err(SessionError::UnknownHostKey("SHA256:abc".into()))
            }
        },
        |_| {},
    );
    assert!(matches!(res, Err(DirectError::UnknownHostKey(_))), "{:?}", res.err());
    assert!(started.elapsed() < FATAL_GRACE + Duration::from_millis(500), "{:?}", started.elapsed());
}

/// A dial given up while waiting its turn (its own timeout ran out) never prompts.
#[test]
fn an_abandoned_dial_does_not_sign_when_its_turn_comes() {
    let key: Arc<dyn DeviceKey> = TestKey::new(1);
    let gate = Arc::new(AuthGate::new());
    let won = Arc::new(AtomicBool::new(false));
    let holder_lease = DialAuthLease::new(gate.clone(), won.clone());
    let holder = RacingKey::new(key.clone(), holder_lease.clone());
    holder.sign(b"auth-1").unwrap();
    let waiter_lease = DialAuthLease::new(gate.clone(), won);
    let waiter = Arc::new(RacingKey::new(key, waiter_lease.clone()));
    let w = waiter.clone();
    let waiting = std::thread::spawn(move || w.sign(b"auth-2"));
    std::thread::sleep(Duration::from_millis(50));
    // Its connection timed out while it waited.
    waiter_lease.finish(false);
    holder_lease.finish(false);
    assert!(waiting.join().unwrap().is_err());
}

#[test]
fn racing_key_sign_refusal_cancels_siblings_and_preserves_error() {
    struct RefusingKey {
        inner: Arc<TestKey>,
        signs: Arc<AtomicU64>,
        delay: Duration,
        reason: &'static str,
    }
    impl DeviceKey for RefusingKey {
        fn public_sec1(&self) -> Vec<u8> {
            self.inner.public_sec1()
        }
        fn sign(&self, _data: &[u8]) -> Result<Vec<u8>, String> {
            self.signs.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            Err(self.reason.into())
        }
    }

    // End-to-end against two real in-process SSH servers: both candidates reach authentication,
    // the device key refuses signing once, the sibling never re-prompts, and connect returns the
    // original signing refusal.
    let real_key = TestKey::new(1);
    let s1 = ssh_server(&real_key);
    let s2 = ssh_server(&real_key);
    let t1 = target(&s1);
    let t2 = target(&s2);
    let mut dt = direct_target(&s1, Mode::Ssh);
    dt.host = "dual.example".into();
    dt.host_keys = vec![t1.host_keys[0].clone(), t2.host_keys[0].clone()];
    let addrs = [
        SocketAddr::new(t1.host.parse().unwrap(), t1.port),
        SocketAddr::new(t2.host.parse().unwrap(), t2.port),
    ];

    let signs = Arc::new(AtomicU64::new(0));
    let refusing: Arc<dyn DeviceKey> = Arc::new(RefusingKey {
        inner: real_key,
        signs: signs.clone(),
        delay: Duration::from_millis(80),
        reason: "biometric cancelled",
    });

    let err = connect_addrs_with_stagger(&dt, &addrs, &refusing, Duration::from_millis(5))
        .map(|_| ())
        .expect_err("refusing key must fail connect");
    match err {
        DirectError::Failed(msg) => assert!(
            msg.contains("biometric cancelled"),
            "expected original signing refusal, got: {msg}"
        ),
        other => panic!("expected DirectError::Failed with signing refusal, got: {other:?}"),
    }
    // Give the sibling thread a moment to settle if it was still finishing handshake, and verify
    // the underlying device key was still invoked only once.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(signs.load(Ordering::SeqCst), 1);

    // Deterministic sibling check: sibling enters `racing.sign()` while first holds the gate,
    // first refuses, and sibling returns the same refusal without calling `inner.sign()`.
    let first: SocketAddr = "192.0.2.1:22".parse().unwrap();
    let second: SocketAddr = "192.0.2.2:22".parse().unwrap();
    let signs = Arc::new(AtomicU64::new(0));
    let refusing: Arc<dyn DeviceKey> = Arc::new(RefusingKey {
        inner: TestKey::new(1),
        signs: signs.clone(),
        delay: Duration::from_millis(40),
        reason: "user declined",
    });
    let won = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(AuthGate::new());
    let won_for_dial = won.clone();
    let gate_for_dial = gate.clone();
    let (sibling_done_tx, sibling_done_rx) = mpsc::channel();
    let err = race_candidates::<&str, _, _>(
        "dual.example",
        &[first, second],
        Duration::from_millis(5),
        won,
        gate,
        move |addr| {
            let lease = DialAuthLease::new(gate_for_dial.clone(), won_for_dial.clone());
            let racing = Arc::new(RacingKey::new(refusing.clone(), lease.clone()));
            let res = racing.sign(b"auth");
            lease.finish(false);
            if addr == second {
                let _ = sibling_done_tx.send(res.clone());
            }
            assert_eq!(res.unwrap_err(), "user declined");
            Err(SessionError::KeyRejected)
        },
        |_| {},
    )
    .unwrap_err();
    match err {
        DirectError::Failed(msg) => assert!(msg.contains("user declined"), "{msg}"),
        other => panic!("expected signing refusal, got: {other:?}"),
    }
    let sibling_res = sibling_done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("sibling dial should finish promptly after refusal");
    assert_eq!(sibling_res.unwrap_err(), "user declined");
    assert_eq!(signs.load(Ordering::SeqCst), 1);
}

#[test]
fn wake_resockets_immediately_even_when_dns_stalls_or_fails() {
    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let mut t = direct_target(&server, Mode::Ssh);
    let (_stream, direct) = super::serve(t.clone(), key).unwrap();
    // Switch target host to a hostname so `wake()` exercises the hostname DNS-resolution path.
    let server_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    server_udp
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let server_addr = server_udp.local_addr().unwrap();

    let mosh_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let session =
        MoshSession::start(mosh_rt.handle(), server_addr, [7u8; 16], (80, 24), |_| {}).unwrap();
    let mut buf = [0u8; 4096];
    let (_, initial_src) = server_udp
        .recv_from(&mut buf)
        .expect("mosh should send initial startup datagram");

    t.host = "mosh.example".into();
    let (ours, theirs) = UnixStream::pair().unwrap();
    let inner = Arc::new(Inner {
        target: t,
        auth: DirectAuth::from(AuthOptions {
            device_key: Some(TestKey::new(1)),
            ..Default::default()
        }),
        fd_backed: false,
        wg_tunnel: Mutex::new(None),
        wg_explicit: false,
        session: Mutex::new(SessionSlot {
            current: direct.inner.session.lock().current.clone(),
            session_id: 1,
            ip: Some(server_addr.ip()),
            connecting: false,
        }),
        next_session_id: AtomicU64::new(2),
        session_ready: Condvar::new(),
        panes: Mutex::new(HashMap::from([(
            1,
            Arc::new(Mutex::new(Pane {
                id: 1,
                uid: generate_pane_uid(),
                term: new_terminal(size(80, 24)),
                backend: Backend::Mosh {
                    session,
                    pid: None,
                    origin_session_id: 1,
                    current: 0,
                    snapshots: BTreeMap::new(),
                    status: Status::Connecting,
                },
                subscribed: false,
                alive: true,
                exit_code: None,
                held_replies: Vec::new(),
            })),
        )])),
        next_pane: AtomicU64::new(2),
        pane_uid: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        creating: Mutex::new(0),
        created: Condvar::new(),
        out: Mutex::new(theirs),
        wake_dns: Mutex::new(WakeDnsState::new()),
        idempotency: DirectIdempotencyCache::new(
            DIRECT_IDEMPOTENCY_MAX_ENTRIES,
            DIRECT_IDEMPOTENCY_TTL,
        ),
        has_server_thread: AtomicBool::new(false),
        shutdown_deadline: Mutex::new(None),
        shutdown_done: Mutex::new(false),
        shutdown_cv: Condvar::new(),
        mosh_rt: Mutex::new(Some(mosh_rt)),
    });
    let _keep = ours;
    let host_direct = Direct { inner };

    // Stall DNS on a channel and prove the existing Mosh session moves to a fresh UDP socket
    // immediately before DNS returns (and survives DNS failing afterward).
    let (dns_started_tx, dns_started_rx) = mpsc::channel();
    let (release_dns_tx, release_dns_rx) = mpsc::channel();
    let release_dns_rx = Mutex::new(release_dns_rx);
    let worker = host_direct
        .wake_with(
            Arc::new(move |_host, _port| {
                let _ = dns_started_tx.send(());
                let _ = release_dns_rx.lock().recv();
                Err(DirectError::Failed("dns unavailable".into()))
            }),
            WAKE_DNS_TIMEOUT,
        )
        .expect("hostname wake should spawn background resolver");

    dns_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("DNS worker should start");

    let deadline = Instant::now() + Duration::from_secs(2);
    let woken_src = loop {
        assert!(
            Instant::now() < deadline,
            "Mosh session did not resocket while DNS was stalled (still at {initial_src})"
        );
        let (_, src) = server_udp
            .recv_from(&mut buf)
            .expect("expected datagram after immediate wake");
        if src != initial_src {
            break src;
        }
    };
    assert_ne!(woken_src, initial_src);

    // Unblock the stalled resolver so it fails; await completion cleanly.
    let _ = release_dns_tx.send(());
    let rt = host_direct.inner.mosh_rt.lock().as_ref().unwrap().handle().clone();
    rt.block_on(worker).unwrap();

    // Unchanged DNS IP: wake() moves the socket once immediately, then the worker sees the peer
    // IP is unchanged and does not resocket a second time.
    let (unchanged_tx, unchanged_rx) = mpsc::channel();
    let (allow_unchanged_tx, allow_unchanged_rx) = mpsc::channel();
    let allow_unchanged_rx = Mutex::new(allow_unchanged_rx);
    let worker = host_direct
        .wake_with(
            Arc::new(move |_host, _port| {
                let _ = unchanged_tx.send(());
                let _ = allow_unchanged_rx.lock().recv();
                Ok(vec![server_addr])
            }),
            WAKE_DNS_TIMEOUT,
        )
        .expect("hostname wake should spawn background resolver");
    unchanged_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("second DNS worker should start");
    let deadline = Instant::now() + Duration::from_secs(2);
    let second_src = loop {
        assert!(Instant::now() < deadline, "second immediate wake missing");
        let (_, src) = server_udp.recv_from(&mut buf).unwrap();
        if src != woken_src {
            break src;
        }
    };
    let rt = host_direct
        .inner
        .mosh_rt
        .lock()
        .as_ref()
        .unwrap()
        .handle()
        .clone();
    let _ = allow_unchanged_tx.send(());
    rt.block_on(worker).unwrap();
    // Next datagram arrives from the same socket (unchanged DNS did not trigger a second wake).
    let (_, after_unchanged_src) = server_udp.recv_from(&mut buf).unwrap();
    assert_eq!(after_unchanged_src, second_src);
}

#[test]
fn wake_supersedes_stalled_dns_without_waiting_and_bounds_concurrency() {
    use std::sync::atomic::AtomicUsize;

    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let mut t = direct_target(&server, Mode::Ssh);
    let (_stream, direct) = super::serve(t.clone(), key).unwrap();
    let server_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_udp.local_addr().unwrap();
    let alt_udp = std::net::UdpSocket::bind("[::1]:0")
        .or_else(|_| std::net::UdpSocket::bind("127.0.0.2:0"))
        .expect("alternate loopback socket");
    let alt_ip = alt_udp.local_addr().unwrap().ip();
    assert_ne!(alt_ip, server_addr.ip());

    let mosh_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let session =
        MoshSession::start(mosh_rt.handle(), server_addr, [9u8; 16], (80, 24), |_| {}).unwrap();

    t.host = "roaming.example".into();
    let (ours, theirs) = UnixStream::pair().unwrap();
    let inner = Arc::new(Inner {
        target: t,
        auth: DirectAuth::from(AuthOptions {
            device_key: Some(TestKey::new(1)),
            ..Default::default()
        }),
        fd_backed: false,
        wg_tunnel: Mutex::new(None),
        wg_explicit: false,
        session: Mutex::new(SessionSlot {
            current: direct.inner.session.lock().current.clone(),
            session_id: 1,
            ip: Some(server_addr.ip()),
            connecting: false,
        }),
        next_session_id: AtomicU64::new(2),
        session_ready: Condvar::new(),
        panes: Mutex::new(HashMap::from([(
            1,
            Arc::new(Mutex::new(Pane {
                id: 1,
                uid: generate_pane_uid(),
                term: new_terminal(size(80, 24)),
                backend: Backend::Mosh {
                    session,
                    pid: None,
                    origin_session_id: 1,
                    current: 0,
                    snapshots: BTreeMap::new(),
                    status: Status::Connecting,
                },
                subscribed: false,
                alive: true,
                exit_code: None,
                held_replies: Vec::new(),
            })),
        )])),
        next_pane: AtomicU64::new(2),
        pane_uid: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        creating: Mutex::new(0),
        created: Condvar::new(),
        out: Mutex::new(theirs),
        wake_dns: Mutex::new(WakeDnsState::new()),
        idempotency: DirectIdempotencyCache::new(
            DIRECT_IDEMPOTENCY_MAX_ENTRIES,
            DIRECT_IDEMPOTENCY_TTL,
        ),
        has_server_thread: AtomicBool::new(false),
        shutdown_deadline: Mutex::new(None),
        shutdown_done: Mutex::new(false),
        shutdown_cv: Condvar::new(),
        mosh_rt: Mutex::new(Some(mosh_rt)),
    });
    let _keep = ours;
    let host_direct = Direct { inner };
    let peer_ip = || match &host_direct.inner.pane(1).unwrap().lock().backend {
        Backend::Mosh { session, .. } => session.peer_ip(),
        _ => unreachable!(),
    };

    // 1. Network A's DNS lookup stalls indefinitely; a second wake on Network B must immediately
    // resolve and switch Mosh to `alt_ip` WITHOUT waiting for Network A's lookup to unblock, and
    // Network A's stale return must NOT revert `peer_ip`.
    let (old_started_tx, old_started_rx) = mpsc::channel();
    let (release_old_tx, release_old_rx) = mpsc::channel::<()>();
    let release_old_rx = Mutex::new(release_old_rx);
    let old_waiter = host_direct
        .wake_with(
            Arc::new(move |_host, _port| {
                let _ = old_started_tx.send(());
                let _ = release_old_rx.lock().recv();
                Ok(vec![server_addr])
            }),
            WAKE_DNS_TIMEOUT,
        )
        .expect("wake #1 should start lookup");
    old_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("old lookup should be blocked in DNS");

    let new_addr = SocketAddr::new(alt_ip, server_addr.port());
    let new_waiter = host_direct
        .wake_with(
            Arc::new(move |_host, _port| Ok(vec![new_addr])),
            WAKE_DNS_TIMEOUT,
        )
        .expect("wake #2 must supersede without blocking behind wake #1");
    let rt = host_direct
        .inner
        .mosh_rt
        .lock()
        .as_ref()
        .unwrap()
        .handle()
        .clone();
    rt.block_on(new_waiter).unwrap();
    // Wait for MoshSession driver to install the new peer IP while wake #1 is STILL blocked.
    let deadline = Instant::now() + Duration::from_secs(2);
    while peer_ip() != alt_ip {
        assert!(
            Instant::now() < deadline,
            "wake #2 did not retarget Mosh while wake #1 was stalled (peer={})",
            peer_ip()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Wake #1's async waiter was aborted when wake #2 superseded it.
    let old_res = rt.block_on(old_waiter);
    assert!(old_res.is_err(), "superseded waiter should be cancelled");
    // Now release the stalled old lookup returning `server_addr`; peer must stay on `alt_ip`.
    let _ = release_old_tx.send(());
    let deadline = Instant::now() + Duration::from_secs(2);
    while host_direct.inner.wake_dns.lock().in_flight > 0 {
        assert!(Instant::now() < deadline, "in_flight slot never released");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(peer_ip(), alt_ip, "stale DNS result must not overwrite newer peer");

    // 2. Per-lookup deadline bounds how long the wake waiter stays pending on a hung lookup.
    let (timeout_started_tx, timeout_started_rx) = mpsc::channel();
    let (release_timeout_tx, release_timeout_rx) = mpsc::channel::<()>();
    let release_timeout_rx = Mutex::new(release_timeout_rx);
    let started = Instant::now();
    let timeout_waiter = host_direct
        .wake_with(
            Arc::new(move |_host, _port| {
                let _ = timeout_started_tx.send(());
                let _ = release_timeout_rx.lock().recv();
                Ok(vec![server_addr])
            }),
            Duration::from_millis(50),
        )
        .expect("timeout wake should start");
    timeout_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("timed lookup should start");
    rt.block_on(timeout_waiter).unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    let _ = release_timeout_tx.send(());
    let deadline = Instant::now() + Duration::from_secs(2);
    while host_direct.inner.wake_dns.lock().in_flight > 0 {
        assert!(Instant::now() < deadline, "timed slot never released");
        std::thread::sleep(Duration::from_millis(10));
    }

    // 3. Concurrency cap + coalescing: saturate all `MAX_WAKE_DNS_IN_FLIGHT` slots, then fire 6
    // rapid wakes; no more than `MAX_WAKE_DNS_IN_FLIGHT` blocking lookups run at once, and only
    // ONE coalesced follow-up lookup executes once slots unblock.
    let mut releases = Vec::new();
    let (sat_started_tx, sat_started_rx) = mpsc::channel();
    for _ in 0..MAX_WAKE_DNS_IN_FLIGHT {
        let tx = sat_started_tx.clone();
        let (rel_tx, rel_rx) = mpsc::channel::<()>();
        let rel_rx = Mutex::new(rel_rx);
        releases.push(rel_tx);
        assert!(
            host_direct
                .wake_with(
                    Arc::new(move |_host, _port| {
                        let _ = tx.send(());
                        let _ = rel_rx.lock().recv();
                        Err(DirectError::Failed("stalled".into()))
                    }),
                    WAKE_DNS_TIMEOUT,
                )
                .is_some()
        );
    }
    for _ in 0..MAX_WAKE_DNS_IN_FLIGHT {
        sat_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("slot lookup should start");
    }
    assert_eq!(
        host_direct.inner.wake_dns.lock().in_flight,
        MAX_WAKE_DNS_IN_FLIGHT
    );

    let coalesced_runs = Arc::new(AtomicUsize::new(0));
    let (followup_done_tx, followup_done_rx) = mpsc::channel();
    for i in 0..6 {
        let runs = coalesced_runs.clone();
        let done = followup_done_tx.clone();
        let res = host_direct.wake_with(
            Arc::new(move |_host, _port| {
                runs.fetch_add(1, Ordering::SeqCst);
                let _ = done.send(i);
                Ok(vec![new_addr])
            }),
            WAKE_DNS_TIMEOUT,
        );
        assert!(
            res.is_none(),
            "wake beyond MAX_WAKE_DNS_IN_FLIGHT must coalesce without spawning"
        );
    }
    assert_eq!(coalesced_runs.load(Ordering::SeqCst), 0);

    // Release all stalled slots: exactly one coalesced follow-up runs, and it is the latest one (5).
    for tx in releases {
        let _ = tx.send(());
    }
    let ran_idx = followup_done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("coalesced follow-up should execute once a slot frees");
    assert_eq!(ran_idx, 5, "only the latest coalesced wake should run");
    let deadline = Instant::now() + Duration::from_secs(2);
    while host_direct.inner.wake_dns.lock().in_flight > 0 {
        assert!(Instant::now() < deadline, "all wake slots should drain");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        coalesced_runs.load(Ordering::SeqCst),
        1,
        "6 excess wakes must coalesce into at most one follow-up lookup"
    );
}

/// A lookup judged current must not retarget a session once a newer wake (the network changed
/// again) has registered, even when it got that far before the newer wake came. Holding the
/// pane's lock parks the old result between that judgment and its retarget.
#[test]
fn stale_wake_result_cannot_retarget_after_a_newer_wake_registers() {
    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let mut t = direct_target(&server, Mode::Ssh);
    let (_stream, direct) = super::serve(t.clone(), key).unwrap();
    let server_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_udp.local_addr().unwrap();
    let alt_udp = std::net::UdpSocket::bind("[::1]:0")
        .or_else(|_| std::net::UdpSocket::bind("127.0.0.2:0"))
        .expect("alternate loopback socket");
    let alt_ip = alt_udp.local_addr().unwrap().ip();
    assert_ne!(alt_ip, server_addr.ip());

    let mosh_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let session =
        MoshSession::start(mosh_rt.handle(), server_addr, [9u8; 16], (80, 24), |_| {}).unwrap();
    t.host = "roaming.example".into();
    let (ours, theirs) = UnixStream::pair().unwrap();
    let inner = Arc::new(Inner {
        target: t,
        auth: DirectAuth::from(AuthOptions {
            device_key: Some(TestKey::new(1)),
            ..Default::default()
        }),
        fd_backed: false,
        wg_tunnel: Mutex::new(None),
        wg_explicit: false,
        session: Mutex::new(SessionSlot {
            current: direct.inner.session.lock().current.clone(),
            session_id: 1,
            ip: Some(server_addr.ip()),
            connecting: false,
        }),
        next_session_id: AtomicU64::new(2),
        session_ready: Condvar::new(),
        panes: Mutex::new(HashMap::from([(
            1,
            Arc::new(Mutex::new(Pane {
                id: 1,
                uid: generate_pane_uid(),
                term: new_terminal(size(80, 24)),
                backend: Backend::Mosh {
                    session,
                    pid: None,
                    origin_session_id: 1,
                    current: 0,
                    snapshots: BTreeMap::new(),
                    status: Status::Connecting,
                },
                subscribed: false,
                alive: true,
                exit_code: None,
                held_replies: Vec::new(),
            })),
        )])),
        next_pane: AtomicU64::new(2),
        pane_uid: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        creating: Mutex::new(0),
        created: Condvar::new(),
        out: Mutex::new(theirs),
        wake_dns: Mutex::new(WakeDnsState::new()),
        idempotency: DirectIdempotencyCache::new(
            DIRECT_IDEMPOTENCY_MAX_ENTRIES,
            DIRECT_IDEMPOTENCY_TTL,
        ),
        has_server_thread: AtomicBool::new(false),
        shutdown_deadline: Mutex::new(None),
        shutdown_done: Mutex::new(false),
        shutdown_cv: Condvar::new(),
        mosh_rt: Mutex::new(Some(mosh_rt)),
    });
    let _keep = ours;
    let host_direct = Arc::new(Direct { inner });
    let pane = host_direct.inner.pane(1).unwrap();
    let peer_ip = || match &pane.lock().backend {
        Backend::Mosh { session, .. } => session.peer_ip(),
        _ => unreachable!(),
    };
    let wait_until = |what: &str, cond: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    // Wake #1 (the previous network) resolves to `alt_ip`, once released.
    let alt_addr = SocketAddr::new(alt_ip, server_addr.port());
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let old_waiter = host_direct
        .wake_with(
            Arc::new(move |_host, _port| {
                let _ = started_tx.send(());
                let _ = release_rx.lock().recv();
                Ok(vec![alt_addr])
            }),
            WAKE_DNS_TIMEOUT,
        )
        .expect("wake #1 starts a lookup");
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let old_gen = host_direct.inner.wake_dns.lock().latest_gen;

    // Park wake #1's result after it is judged current, before it can retarget.
    let held = pane.lock();
    let _ = release_tx.send(());
    wait_until("wake #1 to be judged current", &|| {
        host_direct.inner.wake_dns.lock().active_task.is_none()
    });

    // Wake #2 (the network changed again) registers, then waits on the pane for its immediate
    // wake. Its own lookup fails, so only wake #1 could move the peer.
    let second = {
        let d = Arc::clone(&host_direct);
        std::thread::spawn(move || {
            d.wake_with(
                Arc::new(|_host, _port| Err(DirectError::Failed("no DNS here".into()))),
                WAKE_DNS_TIMEOUT,
            )
        })
    };
    wait_until("wake #2 to register its generation", &|| {
        host_direct.inner.wake_dns.lock().latest_gen > old_gen
    });
    drop(held);
    let new_waiter = second.join().unwrap();

    let rt = host_direct
        .inner
        .mosh_rt
        .lock()
        .as_ref()
        .unwrap()
        .handle()
        .clone();
    rt.block_on(old_waiter).unwrap();
    if let Some(w) = new_waiter {
        rt.block_on(w).unwrap();
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        peer_ip(),
        server_addr.ip(),
        "a superseded wake's address must not be installed"
    );
}

#[test]
fn close_and_shutdown_skip_old_mosh_pids_after_ssh_reconnect() {
    struct ChildGuard(Option<std::process::Child>);
    impl ChildGuard {
        fn spawn() -> Self {
            Self(Some(
                std::process::Command::new("sleep")
                    .arg("60")
                    .spawn()
                    .expect("spawn sleep"),
            ))
        }
        fn id(&self) -> u32 {
            self.0.as_ref().unwrap().id()
        }
        fn is_alive(&mut self) -> bool {
            self.0.as_mut().unwrap().try_wait().unwrap().is_none()
        }
    }
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let t = direct_target(&server, Mode::Ssh);
    let (_stream, direct) = super::serve(t, key).unwrap();
    let server_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_udp.local_addr().unwrap();
    let rt = direct.inner.mosh_rt.lock().as_ref().unwrap().handle().clone();

    let mut old_close_child = ChildGuard::spawn();
    let mut old_shutdown_child = ChildGuard::spawn();
    let mut same_session_child = ChildGuard::spawn();

    // Simulate SSH having reconnected to a new session (session_id = 2) while panes 1 & 2 still
    // carry Mosh PIDs started under the previous SSH session (origin_session_id = 1).
    let (reconnected, new_id, _) = {
        if let Some(old) = direct.inner.session.lock().current.take() {
            old.disconnect();
        }
        direct.inner.session().unwrap()
    };
    assert_eq!(new_id, 2);
    drop(reconnected);

    let insert_mosh_pane = |id: PaneId, pid: u32, origin_session_id: u64| {
        let session = MoshSession::start(&rt, server_addr, [3u8; 16], (80, 24), |_| {}).unwrap();
        direct.inner.panes.lock().insert(
            id,
            Arc::new(Mutex::new(Pane {
                id,
                uid: generate_pane_uid(),
                term: new_terminal(size(80, 24)),
                backend: Backend::Mosh {
                    session,
                    pid: Some(pid),
                    origin_session_id,
                    current: 0,
                    snapshots: BTreeMap::new(),
                    status: Status::Connected,
                },
                subscribed: false,
                alive: true,
                exit_code: None,
                held_replies: Vec::new(),
            })),
        );
    };
    insert_mosh_pane(1, old_close_child.id(), 1);
    insert_mosh_pane(2, old_shutdown_child.id(), 1);
    insert_mosh_pane(3, same_session_child.id(), new_id);

    // Closing pane 3 (same SSH session) kills its remote mosh PID cleanly.
    direct.inner.close(3);
    let deadline = Instant::now() + Duration::from_secs(5);
    while same_session_child.is_alive() {
        assert!(
            Instant::now() < deadline,
            "same-session mosh PID should be killed on close"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Closing pane 1 and shutting down pane 2 (origin_session_id = 1 != current session_id = 2)
    // must NOT send `kill <pid>` to the reconnected SSH session.
    direct.inner.close(1);
    direct.inner.shutdown();
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        old_close_child.is_alive(),
        "close() must not kill an old-session PID on a reconnected SSH session"
    );
    assert!(
        old_shutdown_child.is_alive(),
        "shutdown() must not kill an old-session PID on a reconnected SSH session"
    );
}

#[test]
fn serve_fd_serves_ssh_fails_closed_on_disconnect_and_skips_mosh_udp() {
    let key = TestKey::new(1);
    let server = ssh_server(&key);

    // 1. Mode::Ssh over socketpair fd: serves panes and fails closed when SSH session disconnects.
    let mut t = direct_target(&server, Mode::Ssh);
    // Deliberately point host at a non-routable hostname so any accidental OS DNS/TCP fallback
    // cannot hit the local test server.
    t.host = "unroutable.invalid".into();
    let fd = server.connect_socketpair();
    let (stream, direct) = super::serve_fd(fd, t.clone(), key.clone()).unwrap();
    let (tx, events) = mpsc::channel();
    let client = Client::from_stream(
        stream,
        "ios-fd-test",
        false,
        &[thurm_proto::CAP_MOBILE],
        move |ev| {
            let _ = tx.send(ev);
        },
        || {},
    )
    .unwrap();
    let app = App {
        client,
        events,
        _direct: direct,
    };
    let pane = app.create();
    app.client.send(Request::Subscribe { pane }).unwrap();
    app.wait("attach", |ev| {
        matches!(ev, Event::Attach { pane: p, .. } if p == pane).then_some(())
    });
    app.client
        .send(Request::Input {
            pane,
            data: b"echo fd-direct-ok\n".to_vec(),
        })
        .unwrap();
    app.wait_output(pane, "fd-direct-ok");

    // wake() must be a no-op on fd-backed sessions (no DNS/mosh panic).
    app._direct.wake();

    // Disconnect the underlying SSH session: subsequent CreatePane must fail closed rather than
    // dialing OS TCP/DNS.
    if let Some(old) = app._direct.inner.session.lock().current.take() {
        old.disconnect();
    }
    let err = app
        .client
        .request(Request::CreatePane(CreatePane {
            command: None,
            cwd: None,
            env: vec![],
            size: size(80, 24),
            agent_preset: None,
            inherit_cwd_from: None,
            hold: false,
            fork_from: None,
        }))
        .unwrap_err();
    assert!(
        err.to_string().contains("reconnect required"),
        "expected fail-closed reconnect error, got: {err}"
    );
    drop(app);

    // 2. Mode::Mosh over fd: falls straight back to SSH without 10s UDP stall and notes why.
    let mut t_mosh = direct_target(&server, Mode::Mosh);
    t_mosh.host = "unroutable.invalid".into();
    let start = Instant::now();
    let fd = server.connect_socketpair();
    let (stream, direct) = super::serve_fd(fd, t_mosh, key.clone()).unwrap();
    let (tx, events) = mpsc::channel();
    let client = Client::from_stream(
        stream,
        "ios-fd-mosh-fallback",
        false,
        &[thurm_proto::CAP_MOBILE],
        move |ev| {
            let _ = tx.send(ev);
        },
        || {},
    )
    .unwrap();
    let app = App {
        client,
        events,
        _direct: direct,
    };
    let pane = app.create();
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "Mode::Mosh over fd stalled instead of falling back immediately"
    );
    let info = app.panes().into_iter().find(|p| p.id == pane).unwrap();
    assert_eq!(info.program.unwrap().id, "ssh");
    app.client.send(Request::Subscribe { pane }).unwrap();
    app.wait_output(pane, "unavailable over stream connection; using ssh");
    drop(app);

    // 3. Mode::MoshOnly over fd: CreatePane fails cleanly without spawning mosh-server.
    let mut t_mosh_only = direct_target(&server, Mode::MoshOnly);
    t_mosh_only.host = "unroutable.invalid".into();
    let fd = server.connect_socketpair();
    let (stream, direct) = super::serve_fd(fd, t_mosh_only, key).unwrap();
    let client = Client::from_stream(
        stream,
        "ios-fd-mosh-only",
        false,
        &[thurm_proto::CAP_MOBILE],
        |_| {},
        || {},
    )
    .unwrap();
    let err = client
        .request(Request::CreatePane(CreatePane {
            command: None,
            cwd: None,
            env: vec![],
            size: size(80, 24),
            agent_preset: None,
            inherit_cwd_from: None,
            hold: false,
            fork_from: None,
        }))
        .unwrap_err();
    assert!(err.to_string().contains("mosh is not available"), "{err}");
    drop(direct);
}

#[test]
fn serve_with_auth_supports_tailscale_ssh_none_and_check_url_over_fd() {
    use thurm_ssh::testing::CheckUrlKbi;

    let key = TestKey::new(1);
    let server = serve_with(
        &key,
        Options {
            reject_publickey: true,
            check_url_kbi: Some(CheckUrlKbi {
                name: "Tailscale SSH".into(),
                instructions: "https://auth.example.com/check/direct1".into(),
                prompts: vec![],
                approve: true,
                delay: Duration::ZERO,
            }),
            ..Default::default()
        },
    );
    let mut t = direct_target(&server, Mode::Ssh);
    t.allow_tailscale_ssh = true;

    let (url_tx, url_rx) = mpsc::channel();
    struct UrlCapture(mpsc::Sender<String>);
    impl AuthCallback for UrlCapture {
        fn on_check_url(&self, url: &str) {
            let _ = self.0.send(url.to_owned());
        }
    }

    let fd = server.connect_socketpair();
    let (stream, direct) = super::serve_fd_with_auth(
        fd,
        t,
        AuthOptions {
            allow_tailscale_ssh: true,
            callback: Some(Arc::new(UrlCapture(url_tx))),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        url_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        "https://auth.example.com/check/direct1"
    );
    let client = Client::from_stream(stream, "ios-ts", false, &[thurm_proto::CAP_MOBILE], |_| {}, || {})
        .unwrap();
    let pane = match client.request(Request::CreatePane(CreatePane {
        command: None,
        cwd: None,
        env: vec![],
        size: size(80, 24),
        agent_preset: None,
        inherit_cwd_from: None,
        hold: false,
        fork_from: None,
    })) {
        Ok(Response::PaneCreated { pane }) => pane,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        client.request(Request::ListPanes).ok().and_then(|r| match r {
            Response::Panes(p) => Some(p.into_iter().map(|i| i.id).collect::<Vec<_>>()),
            _ => None,
        }),
        Some(vec![pane])
    );
    drop(client);
    drop(direct);
}

#[test]
fn dual_address_device_key_rejection_falls_back_to_check_url_without_deadlock() {
    use thurm_ssh::testing::CheckUrlKbi;

    let key = TestKey::new(1);
    let opts = Options {
        reject_publickey: true,
        check_url_kbi: Some(CheckUrlKbi {
            name: "Tailscale SSH".into(),
            instructions: "https://auth.example.com/check/dual1".into(),
            prompts: vec![],
            approve: true,
            delay: Duration::ZERO,
        }),
        ..Default::default()
    };
    let s1 = serve_with(&key, opts.clone());
    let s2 = serve_with(&key, opts);
    let t1 = target(&s1);
    let t2 = target(&s2);
    let mut dt = direct_target(&s1, Mode::Ssh);
    dt.host = "dual.example".into();
    dt.allow_tailscale_ssh = true;
    dt.host_keys = vec![t1.host_keys[0].clone(), t2.host_keys[0].clone()];
    let addrs = [
        SocketAddr::new(t1.host.parse().unwrap(), t1.port),
        SocketAddr::new(t2.host.parse().unwrap(), t2.port),
    ];

    let (url_tx, url_rx) = mpsc::channel();
    struct UrlCapture(mpsc::Sender<String>);
    impl AuthCallback for UrlCapture {
        fn on_check_url(&self, url: &str) {
            let _ = self.0.send(url.to_owned());
        }
    }

    let auth = DirectAuth::from(AuthOptions {
        device_key: Some(key),
        allow_tailscale_ssh: true,
        callback: Some(Arc::new(UrlCapture(url_tx))),
        ..Default::default()
    });
    let started = Instant::now();
    let (session, _ip) =
        connect_addrs_with_auth(&dt, &addrs, &auth, Duration::from_millis(5), None, None)
            .expect("dual-address fallback to check-URL after publickey rejection must not deadlock");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        url_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        "https://auth.example.com/check/dual1"
    );
    session.disconnect();
}

#[test]
fn direct_supports_password_kbi_imported_key_compression_and_auth_gate_prompt_serialization() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use thurm_ssh::testing::KbiChallenge;

    let key = TestKey::new(1);

    // 1. DirectTarget.ssh_compression defaults to None (-> true) and can be set to Some(false).
    let default_target = direct_target(&ssh_server(&key), Mode::Ssh);
    assert_eq!(default_target.ssh_compression, None);
    assert!(default_target.ssh_compression.unwrap_or(true));

    // 2. Static password & imported Ed25519 PEM via Direct::serve_with_auth.
    let pw_server = serve_with(
        &key,
        Options {
            reject_publickey: true,
            password: Some("direct-pw".into()),
            ..Default::default()
        },
    );
    let mut t_pw = direct_target(&pw_server, Mode::Ssh);
    t_pw.ssh_compression = Some(false);
    let (stream, direct) = super::serve_with_auth(
        t_pw,
        DirectAuth {
            password: Some(SecretString::new("direct-pw".into())),
            ..Default::default()
        },
    )
    .unwrap();
    let client = Client::from_stream(stream, "ios-pw", false, &[thurm_proto::CAP_MOBILE], |_| {}, || {})
        .unwrap();
    assert!(matches!(
        client.request(Request::ListPanes),
        Ok(Response::Panes(_))
    ));
    drop(client);
    drop(direct);

    let (ed_pub, ed_pem) = thurm_ssh::testing::ed25519_keypair([55; 32]);
    let ed_server = serve_with(
        &key,
        Options {
            allowed_public_keys: vec![ed_pub],
            ..Default::default()
        },
    );
    let (stream, direct) = super::serve_with_auth(
        direct_target(&ed_server, Mode::Ssh),
        DirectAuth {
            private_key_pem: Some(thurm_ssh::SecretBytes::new(ed_pem.as_bytes().to_vec())),
            ..Default::default()
        },
    )
    .unwrap();
    let client = Client::from_stream(stream, "ios-ed", false, &[thurm_proto::CAP_MOBILE], |_| {}, || {})
        .unwrap();
    assert!(matches!(
        client.request(Request::ListPanes),
        Ok(Response::Panes(_))
    ));
    drop(client);
    drop(direct);

    // 3. KBI via serve_fd_with_auth.
    let kbi_server = serve_with(
        &key,
        Options {
            reject_publickey: true,
            kbi_challenge: Some(KbiChallenge {
                name: "Auth".into(),
                instructions: "Code".into(),
                prompts: vec![("Code: ".into(), true)],
                expected_answers: vec!["777".into()],
            }),
            ..Default::default()
        },
    );
    struct CodePrompter;
    impl AuthCallback for CodePrompter {
        fn supports_prompt(&self) -> bool {
            true
        }

        fn on_prompt(&self, _req: PromptRequest) -> PromptOutcome {
            PromptOutcome::Answered(vec![SecretString::new("777".into())])
        }
    }
    let fd = kbi_server.connect_socketpair();
    let (stream, direct) = super::serve_fd_with_auth(
        fd,
        direct_target(&kbi_server, Mode::Ssh),
        DirectAuth {
            base: AuthOptions {
                callback: Some(Arc::new(CodePrompter)),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    drop(stream);
    drop(direct);

    // 4. AuthGate serializes `on_prompt` across concurrent Happy Eyeballs dials and aborts
    //    siblings immediately when the user cancels (returns PromptOutcome::Cancelled).
    let prompt_calls = Arc::new(AtomicUsize::new(0));
    struct CancelFirstPrompter(Arc<AtomicUsize>);
    impl AuthCallback for CancelFirstPrompter {
        fn supports_prompt(&self) -> bool {
            true
        }

        fn on_prompt(&self, _req: PromptRequest) -> PromptOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(60));
            PromptOutcome::Cancelled
        }
    }
    let gate = Arc::new(AuthGate::new());
    let won = Arc::new(AtomicBool::new(false));
    let cb: Arc<dyn AuthCallback> = Arc::new(CancelFirstPrompter(prompt_calls.clone()));
    let lease1 = DialAuthLease::new(gate.clone(), won.clone());
    let lease2 = DialAuthLease::new(gate, won);
    let r1 = Arc::new(RacingCallback::new(cb.clone(), lease1.clone()));
    let r2 = Arc::new(RacingCallback::new(cb, lease2.clone()));

    let r1_bg = r1.clone();
    let lease1_bg = lease1.clone();
    let t1 = std::thread::spawn(move || {
        let out = r1_bg.on_prompt(PromptRequest {
            kind: PromptKind::Password,
            name: String::new(),
            instructions: String::new(),
            prompts: vec![PromptItem {
                prompt: "Password".into(),
                echo: false,
            }],
        });
        lease1_bg.finish(false);
        out
    });
    std::thread::sleep(Duration::from_millis(15));
    let out2 = r2.on_prompt(PromptRequest {
        kind: PromptKind::Password,
        name: String::new(),
        instructions: String::new(),
        prompts: vec![PromptItem {
            prompt: "Password".into(),
            echo: false,
        }],
    });
    lease2.finish(false);
    let out1 = t1.join().unwrap();
    assert!(matches!(out1, PromptOutcome::Cancelled));
    assert!(matches!(out2, PromptOutcome::Cancelled));
    assert_eq!(
        prompt_calls.load(Ordering::SeqCst),
        1,
        "cancelled first prompt must prevent sibling dials from re-prompting"
    );
}

#[test]
fn dual_address_device_key_rejection_falls_back_to_prompt_without_deadlock() {
    use thurm_ssh::testing::KbiChallenge;

    let key = TestKey::new(1);
    let opts = Options {
        reject_publickey: true,
        kbi_challenge: Some(KbiChallenge {
            name: "Auth".into(),
            instructions: "Enter OTP".into(),
            prompts: vec![("OTP: ".into(), true)],
            expected_answers: vec!["424242".into()],
        }),
        ..Default::default()
    };
    let s1 = serve_with(&key, opts.clone());
    let s2 = serve_with(&key, opts);
    let t1 = target(&s1);
    let t2 = target(&s2);
    let mut dt = direct_target(&s1, Mode::Ssh);
    dt.host = "dual.example".into();
    dt.host_keys = vec![t1.host_keys[0].clone(), t2.host_keys[0].clone()];
    let addrs = [
        SocketAddr::new(t1.host.parse().unwrap(), t1.port),
        SocketAddr::new(t2.host.parse().unwrap(), t2.port),
    ];

    struct OtpPrompter;
    impl AuthCallback for OtpPrompter {
        fn supports_prompt(&self) -> bool {
            true
        }

        fn on_prompt(&self, req: PromptRequest) -> PromptOutcome {
            assert_eq!(req.kind, PromptKind::KeyboardInteractive);
            PromptOutcome::Answered(vec![SecretString::new("424242".into())])
        }
    }

    let auth = DirectAuth {
        base: AuthOptions {
            device_key: Some(key),
            callback: Some(Arc::new(OtpPrompter)),
            ..Default::default()
        },
        ..Default::default()
    };
    let started = Instant::now();
    let (session, _ip) =
        connect_addrs_with_auth(&dt, &addrs, &auth, Duration::from_millis(5), None, None)
            .expect("dual-address fallback to on_prompt after publickey rejection must not deadlock");
    assert!(started.elapsed() < Duration::from_secs(5));
    session.disconnect();
}

#[test]
fn pre_cancelled_token_skips_passphrase_prompt_in_serve_with_auth() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use thurm_ssh::{CancelToken, SecretBytes};

    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let dt = direct_target(&server, Mode::Ssh);

    let prompt_calls = Arc::new(AtomicUsize::new(0));
    struct CountingPrompter(Arc<AtomicUsize>);
    impl AuthCallback for CountingPrompter {
        fn supports_prompt(&self) -> bool {
            true
        }

        fn on_prompt(&self, _req: PromptRequest) -> PromptOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            PromptOutcome::Answered(vec![SecretString::new("unused".into())])
        }
    }

    let cancel = CancelToken::new();
    cancel.cancel();

    let encrypted_pem = b"-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n";
    let auth = DirectAuth {
        base: AuthOptions {
            callback: Some(Arc::new(CountingPrompter(prompt_calls.clone()))),
            cancel: Some(cancel),
            ..Default::default()
        },
        private_key_pem: Some(SecretBytes::new(encrypted_pem.to_vec())),
        ..Default::default()
    };

    assert!(matches!(
        super::serve_with_auth(dt.clone(), auth.clone()),
        Err(DirectError::AuthCancelled)
    ));
    let fd = server.connect_socketpair();
    assert!(matches!(
        super::serve_fd_with_auth(fd, dt, auth),
        Err(DirectError::AuthCancelled)
    ));
    assert_eq!(
        prompt_calls.load(Ordering::SeqCst),
        0,
        "pre-cancelled CancelToken must prevent prepare_direct_auth from invoking on_prompt"
    );

    // Mid-prompt cancellation while `prepare_direct_auth` is waiting on `PromptKind::Passphrase`
    // also aborts immediately without waiting for `on_prompt` to return.
    struct BlockingPassphrasePrompt(mpsc::Sender<()>);
    impl AuthCallback for BlockingPassphrasePrompt {
        fn supports_prompt(&self) -> bool {
            true
        }

        fn on_prompt(&self, req: PromptRequest) -> PromptOutcome {
            assert_eq!(req.kind, PromptKind::Passphrase);
            let _ = self.0.send(());
            std::thread::sleep(Duration::from_secs(30));
            PromptOutcome::Cancelled
        }
    }
    let (entered_tx, entered_rx) = mpsc::channel();
    let cancel_mid = CancelToken::new();
    let cancel_mid_bg = cancel_mid.clone();
    let canceller = std::thread::spawn(move || {
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        cancel_mid_bg.cancel();
    });
    let started = Instant::now();
    let res = super::serve_with_auth(
        direct_target(&server, Mode::Ssh),
        DirectAuth {
            base: AuthOptions {
                callback: Some(Arc::new(BlockingPassphrasePrompt(entered_tx))),
                cancel: Some(cancel_mid),
                ..Default::default()
            },
            private_key_pem: Some(SecretBytes::new(encrypted_pem.to_vec())),
            ..Default::default()
        },
    );
    canceller.join().unwrap();
    assert!(matches!(res, Err(DirectError::AuthCancelled)));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn url_only_callback_never_breaks_direct_auth_or_acquires_lease() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use thurm_ssh::SecretBytes;
    use thurm_ssh::testing::KbiChallenge;

    struct UrlOnlyCallback(AtomicUsize);
    impl AuthCallback for UrlOnlyCallback {
        fn on_check_url(&self, _url: &str) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    // 1. RacingCallback delegates supports_prompt() == false and never acquires DialAuthLease
    //    or cancels AuthGate when prompting is unsupported.
    let gate = Arc::new(AuthGate::new());
    let won = Arc::new(AtomicBool::new(false));
    let lease = DialAuthLease::new(gate.clone(), won);
    let url_cb = Arc::new(UrlOnlyCallback(AtomicUsize::new(0)));
    let racing = RacingCallback::new(url_cb.clone(), lease.clone());
    assert!(!racing.supports_prompt());
    assert!(racing.supports_check_url());
    let out = racing.on_prompt(PromptRequest {
        kind: PromptKind::Password,
        name: String::new(),
        instructions: String::new(),
        prompts: vec![PromptItem {
            prompt: "Password".into(),
            echo: false,
        }],
    });
    assert!(matches!(out, PromptOutcome::Unsupported));
    assert!(!lease.holding.load(Ordering::Acquire));
    assert!(!gate.signing());
    assert!(matches!(*gate.state.lock(), AuthState::Idle));

    // 2. Scenario A: Direct::serve_with_auth with static password succeeds against single-prompt
    //    hidden KBI server (PAM) when a URL-only callback is set.
    let key = TestKey::new(1);
    let pam_server = serve_with(
        &key,
        Options {
            reject_publickey: true,
            kbi_challenge: Some(KbiChallenge {
                name: String::new(),
                instructions: String::new(),
                prompts: vec![("Password: ".into(), false)],
                expected_answers: vec!["direct-pam-pw".into()],
            }),
            ..Default::default()
        },
    );
    let dt_pam = direct_target(&pam_server, Mode::Ssh);
    let (stream, direct) = super::serve_with_auth(
        dt_pam.clone(),
        DirectAuth {
            base: AuthOptions {
                callback: Some(url_cb.clone()),
                ..Default::default()
            },
            password: Some(SecretString::new("direct-pam-pw".into())),
            ..Default::default()
        },
    )
    .unwrap();
    let client = Client::from_stream(stream, "ios-pam", false, &[thurm_proto::CAP_MOBILE], |_| {}, || {})
        .unwrap();
    assert!(matches!(
        client.request(Request::ListPanes),
        Ok(Response::Panes(_))
    ));
    drop(client);
    drop(direct);

    // 3. Scenario B: Encrypted PEM without key_passphrase returns PassphraseRequired, not AuthCancelled.
    let encrypted_pem = b"-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n";
    assert!(matches!(
        super::serve_with_auth(
            dt_pam,
            DirectAuth {
                base: AuthOptions {
                    callback: Some(url_cb.clone()),
                    ..Default::default()
                },
                private_key_pem: Some(SecretBytes::new(encrypted_pem.to_vec())),
                ..Default::default()
            },
        ),
        Err(DirectError::PassphraseRequired)
    ));

    // 4. Scenario C: Rejected DeviceKey on a server advertising password + keyboard-interactive
    //    returns KeyRejected, not AuthCancelled.
    let multi_server = serve_with(
        &key,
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
    let dt_multi = direct_target(&multi_server, Mode::Ssh);
    assert!(matches!(
        super::serve_with_auth(
            dt_multi,
            DirectAuth {
                base: AuthOptions {
                    device_key: Some(key),
                    callback: Some(url_cb.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
        ),
        Err(DirectError::KeyRejected)
    ));
    assert_eq!(url_cb.0.load(Ordering::SeqCst), 0);
}

#[test]
fn direct_serve_wg_supports_shells_blocks_udp_mosh_and_reconnects_over_tunnel() {
    use std::sync::atomic::Ordering;
    use thurm_remote::wireguard::WireGuardSpec;

    let key = TestKey::new(11);
    let server = ssh_server(&key);
    let base = target(&server);
    let server_port = base.port;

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
        .expect("direct bridge listener ready");

    let wg_target = |mode: Mode| DirectTarget {
        host: "10.66.66.1".into(),
        port: 2223,
        user: base.user.clone(),
        host_keys: base.host_keys.clone(),
        mode,
        mosh_server: None,
        mosh_ports: None,
        allow_tailscale_ssh: false,
        ssh_compression: Some(false),
        wireguard: Some(WireGuardSpec {
            profile: Some("home".into()),
            private_key: Some("AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=".into()),
            ..Default::default()
        }),
    };

    // Debug output on DirectTarget never leaks WireGuard secrets.
    let dbg = format!("{:?}", wg_target(Mode::Mosh));
    assert!(!dbg.contains("AQEBAQEBAQE"));
    assert!(dbg.contains("[REDACTED]"));

    // 1. serve_fd rejects combining FD + WireGuard fail-closed, and fd_backed stays SSH-only.
    let (fd_end, _other_end) = UnixStream::pair().unwrap();
    assert!(matches!(
        super::serve_fd(fd_end.into(), wg_target(Mode::Ssh), key.clone()),
        Err(DirectError::Failed(ref msg)) if msg.contains("fd")
    ));
    {
        let fd = server.connect_socketpair();
        let (stream, direct) =
            super::serve_fd(fd, direct_target(&server, Mode::MoshOnly), key.clone()).unwrap();
        let client = Client::from_stream(
            stream,
            "ios-fd-mosh-only",
            false,
            &[thurm_proto::CAP_MOBILE],
            |_| {},
            || {},
        )
        .unwrap();
        let err = client
            .request(Request::CreatePane(CreatePane {
                size: size(80, 24),
                ..Default::default()
            }))
            .unwrap_err();
        assert!(err.to_string().contains("stream connection"), "{err}");
        drop(client);
        drop(direct);
    }

    // Bind a silent WG UDP socket on peer_b (simulating firewalled WG UDP) + script.
    let silent_wg_udp = peer_b.bind_udp().expect("bind silent wg udp");
    let silent_wg_port = silent_wg_udp.local_addr().unwrap().port();
    let silent_script = write_temp_mosh_script("wg-silent", silent_wg_port);

    // 2. Mode::MoshOnly over WgTunnel fails cleanly when WG UDP is silent (never dials OS UDP).
    {
        let mut t = wg_target(Mode::MoshOnly);
        t.mosh_server = Some(silent_script.path.clone());
        let (stream, direct) = super::serve_wg(Arc::clone(&peer_a), t, key.clone()).unwrap();
        let client = Client::from_stream(
            stream,
            "ios-wg-mosh-only-silent",
            false,
            &[thurm_proto::CAP_MOBILE],
            |_| {},
            || {},
        )
        .unwrap();
        let err = client
            .request(Request::CreatePane(CreatePane {
                size: size(80, 24),
                ..Default::default()
            }))
            .unwrap_err();
        assert!(
            err.to_string().contains("no answer from mosh-server"),
            "{err}"
        );
        drop(client);
        drop(direct);
    }

    // 3. Mode::Mosh falls back to SSH over WireGuard when WG UDP is silent, handles I/O,
    //    and reconnects transparently through WgTunnel when the SSH session drops.
    {
        let mut t = wg_target(Mode::Mosh);
        t.mosh_server = Some(silent_script.path.clone());
        let (stream, direct) = super::serve_wg(Arc::clone(&peer_a), t, key.clone()).unwrap();
        // wake() must not trigger raw OS DNS when WireGuard is configured.
        let wake_handle = direct.wake_with(
            Arc::new(|_, _| panic!("OS DNS must never be called for WireGuard")),
            WAKE_DNS_TIMEOUT,
        );
        if let Some(h) = wake_handle {
            let rt = direct
                .inner
                .mosh_rt
                .lock()
                .as_ref()
                .unwrap()
                .handle()
                .clone();
            let _ = rt.block_on(h);
        }

        let (tx, events) = mpsc::channel();
        let client = Client::from_stream(
            stream,
            "ios-wg-mosh-fallback",
            false,
            &[thurm_proto::CAP_MOBILE],
            move |ev| {
                let _ = tx.send(ev);
            },
            || {},
        )
        .unwrap();
        let Response::PaneCreated { pane } = client
            .request(Request::CreatePane(CreatePane {
                size: size(80, 24),
                ..Default::default()
            }))
            .unwrap()
        else {
            panic!("expected PaneCreated");
        };
        let info = match client.request(Request::ListPanes).unwrap() {
            Response::Panes(p) => p.into_iter().find(|p| p.id == pane).unwrap(),
            other => panic!("{other:?}"),
        };
        assert_eq!(info.program.unwrap().id, "ssh");
        let _ = client.request(Request::Subscribe { pane }).unwrap();
        client
            .request(Request::Input {
                pane,
                data: b"echo WG_DIRECT_OK\n".to_vec(),
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_output = false;
        let mut collected = String::new();
        while Instant::now() < deadline {
            if let Ok(ev) = events.recv_timeout(Duration::from_millis(100))
                && let Event::Output { data, .. } = ev
            {
                collected.push_str(&String::from_utf8_lossy(&data));
                if collected.contains("WG_DIRECT_OK") {
                    saw_output = true;
                    break;
                }
            }
        }
        assert!(saw_output, "expected shell output over WG; got {collected:?}");

        // Drop the underlying SSH session and verify Inner::session() reconnects over peer_a.
        let prev_id = direct.inner.session.lock().session_id;
        if let Some(old) = direct.inner.session.lock().current.take() {
            old.disconnect();
        }
        let Response::PaneCreated { pane: pane2 } = client
            .request(Request::CreatePane(CreatePane {
                size: size(80, 24),
                ..Default::default()
            }))
            .unwrap()
        else {
            panic!("expected second PaneCreated after WG reconnect");
        };
        assert_ne!(pane2, pane);
        assert!(direct.inner.session.lock().session_id > prev_id);

        let wg_cancel = direct.inner.wake_dns.lock().wg_cancel.clone();
        drop(client);
        drop(direct);
        assert!(wg_cancel.is_cancelled());
    }

    drop(silent_wg_udp);
    drop(silent_script);

    // 4. Mode::MoshOnly succeeds over WgTunnel UDP with live SSP traffic and survives Direct::wake().
    {
        let mock_udp = peer_b.bind_udp().expect("bind mock wg mosh udp");
        let mock_port = mock_udp.local_addr().unwrap().port();
        let mock_handle = spawn_mock_wg_mosh_server(mock_udp, [0u8; 16]);
        let live_script = write_temp_mosh_script("wg-live", mock_port);

        let mut t = wg_target(Mode::MoshOnly);
        t.mosh_server = Some(live_script.path.clone());
        let (stream, direct) = super::serve_wg(Arc::clone(&peer_a), t, key.clone()).unwrap();
        let (tx, events) = mpsc::channel();
        let client = Client::from_stream(
            stream,
            "ios-wg-mosh-live",
            false,
            &[thurm_proto::CAP_MOBILE],
            move |ev| {
                let _ = tx.send(ev);
            },
            || {},
        )
        .unwrap();
        let app = App {
            client,
            events,
            _direct: direct,
        };
        let pane = app.create();
        let info = app.panes().into_iter().find(|p| p.id == pane).unwrap();
        assert_eq!(info.program.unwrap().id, "mosh");
        app.client.request(Request::Subscribe { pane }).unwrap();
        app.wait_output(pane, "WG_MOSH_HELLO");

        app.client
            .request(Request::Input {
                pane,
                data: b"PING1".to_vec(),
            })
            .unwrap();
        app.wait_output(pane, "PONG1");

        // Rebind outer WG UDP + resocket inner WgUdpSocket via wake_with off the 1-worker runtime.
        let prev_outer = peer_a.local_udp_addr();
        let wake_handle = app
            ._direct
            .wake_with(
                Arc::new(|_, _| panic!("OS DNS must never run for WireGuard wake")),
                WAKE_DNS_TIMEOUT,
            )
            .expect("serve_wg wake should spawn WgRebind task");
        let rt = app
            ._direct
            .inner
            .mosh_rt
            .lock()
            .as_ref()
            .unwrap()
            .handle()
            .clone();
        rt.block_on(wake_handle).unwrap();
        assert_ne!(
            peer_a.local_udp_addr(),
            prev_outer,
            "Direct::wake() should rebind peer_a outer UDP port"
        );

        app.client
            .request(Request::Input {
                pane,
                data: b"PING2".to_vec(),
            })
            .unwrap();
        app.wait_output(pane, "PONG2");

        app.client
            .request(Request::Input {
                pane,
                data: b"EXIT".to_vec(),
            })
            .unwrap();
        app.wait("close", |ev| {
            matches!(ev, Event::PaneClosed { pane: p } if p == pane).then_some(())
        });

        drop(app);
        mock_handle.stop();
        drop(live_script);
    }

    stop.store(true, Ordering::Release);
    peer_b.shutdown();
    drop(peer_a);
    drop(peer_b);
    let _ = bridge_thread.join();
}

#[test]
fn probe_host_key_returns_fingerprint_without_auth() {
    let key = TestKey::new(71);
    let server = ssh_server(&key);
    let mut t = direct_target(&server, Mode::Ssh);
    let expected = t.host_keys[0].clone();
    t.host_keys.clear();

    let probe = probe_host_key(&t, None).expect("probe_host_key should succeed without credentials");
    assert_eq!(probe.algorithm, "ssh-ed25519");
    assert_eq!(probe.fingerprint, expected);
}

#[test]
fn shutdown_and_wait_bounds_creating_teardown() {
    let key = TestKey::new(72);
    let server = ssh_server(&key);
    let app = open(&server, key, Mode::Ssh);

    // Hold a simulated slow `creating` worker and verify `shutdown_and_wait` returns within
    // the requested bounded timeout while marking the server closed.
    *app._direct.inner.creating.lock() = 1;
    let t0 = Instant::now();
    app._direct.shutdown_and_wait(Duration::from_millis(120));
    let elapsed = t0.elapsed();
    assert!(
        elapsed >= Duration::from_millis(80) && elapsed < Duration::from_secs(1),
        "shutdown_and_wait took unexpected time: {elapsed:?}"
    );
    assert!(app._direct.inner.closed.load(Ordering::SeqCst));
    *app._direct.inner.creating.lock() = 0;
    app._direct.inner.created.notify_all();
}

#[test]
fn default_shutdown_keeps_full_kill_timeout_when_creating_times_out() {
    let key = TestKey::new(73);
    let server = ssh_server(&key);
    let app = open(&server, key, Mode::Ssh);

    // Put a live SSH session and a Mosh pane with a remote PID onto `inner`, and leave
    // `shutdown_deadline` as `None` (the Drop / default shutdown() path).
    let (ours, theirs) = UnixStream::pair().unwrap();
    let mosh_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mosh_session =
        MoshSession::start(mosh_rt.handle(), udp.local_addr().unwrap(), [9u8; 16], (80, 24), |_| {})
            .unwrap();
    let inner = Arc::new(Inner {
        target: direct_target(&server, Mode::Ssh),
        auth: DirectAuth::from(AuthOptions {
            device_key: Some(TestKey::new(73)),
            ..Default::default()
        }),
        fd_backed: false,
        wg_tunnel: Mutex::new(None),
        wg_explicit: false,
        session: Mutex::new(SessionSlot {
            current: app._direct.inner.session.lock().current.clone(),
            session_id: 1,
            ip: None,
            connecting: false,
        }),
        next_session_id: AtomicU64::new(2),
        session_ready: Condvar::new(),
        panes: Mutex::new(HashMap::from([(
            1,
            Arc::new(Mutex::new(Pane {
                id: 1,
                uid: generate_pane_uid(),
                term: new_terminal(size(80, 24)),
                backend: Backend::Mosh {
                    session: mosh_session,
                    pid: Some(4242),
                    origin_session_id: 1,
                    current: 0,
                    snapshots: BTreeMap::new(),
                    status: Status::Connected,
                },
                subscribed: false,
                alive: true,
                exit_code: None,
                held_replies: Vec::new(),
            })),
        )])),
        next_pane: AtomicU64::new(2),
        pane_uid: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        creating: Mutex::new(1),
        created: Condvar::new(),
        out: Mutex::new(theirs),
        wake_dns: Mutex::new(WakeDnsState::new()),
        idempotency: DirectIdempotencyCache::new(
            DIRECT_IDEMPOTENCY_MAX_ENTRIES,
            DIRECT_IDEMPOTENCY_TTL,
        ),
        has_server_thread: AtomicBool::new(false),
        shutdown_deadline: Mutex::new(None),
        shutdown_done: Mutex::new(false),
        shutdown_cv: Condvar::new(),
        mosh_rt: Mutex::new(Some(mosh_rt)),
    });
    let _keep = ours;

    // Force the `creating` wait to time out against a short default creating timeout.
    // Even after `creating` times out, remote kill must still receive full EXEC_TIMEOUT.
    let mut observed: Option<(Vec<u32>, Duration)> = None;
    inner.shutdown_with(Duration::from_millis(25), |_session, pids, timeout| {
        observed = Some((pids.to_vec(), timeout));
    });
    let (pids, timeout) = observed.expect("kill_fn must be invoked even when creating timed out");
    assert_eq!(pids, vec![4242]);
    assert_eq!(
        timeout, EXEC_TIMEOUT,
        "default shutdown(None) must give remote kill full EXEC_TIMEOUT after creating wait"
    );

    // Conversely, when `shutdown_deadline` is Some(dl) and already expired waiting for `creating`,
    // the shared deadline is honored and kill timeout is clamped to zero.
    let (ours2, theirs2) = UnixStream::pair().unwrap();
    let mosh_rt2 = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let mosh_session2 =
        MoshSession::start(mosh_rt2.handle(), udp.local_addr().unwrap(), [8u8; 16], (80, 24), |_| {})
            .unwrap();
    let inner2 = Arc::new(Inner {
        target: direct_target(&server, Mode::Ssh),
        auth: DirectAuth::from(AuthOptions {
            device_key: Some(TestKey::new(73)),
            ..Default::default()
        }),
        fd_backed: false,
        wg_tunnel: Mutex::new(None),
        wg_explicit: false,
        session: Mutex::new(SessionSlot {
            current: app._direct.inner.session.lock().current.clone(),
            session_id: 1,
            ip: None,
            connecting: false,
        }),
        next_session_id: AtomicU64::new(2),
        session_ready: Condvar::new(),
        panes: Mutex::new(HashMap::from([(
            1,
            Arc::new(Mutex::new(Pane {
                id: 1,
                uid: generate_pane_uid(),
                term: new_terminal(size(80, 24)),
                backend: Backend::Mosh {
                    session: mosh_session2,
                    pid: Some(4343),
                    origin_session_id: 1,
                    current: 0,
                    snapshots: BTreeMap::new(),
                    status: Status::Connected,
                },
                subscribed: false,
                alive: true,
                exit_code: None,
                held_replies: Vec::new(),
            })),
        )])),
        next_pane: AtomicU64::new(2),
        pane_uid: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        creating: Mutex::new(1),
        created: Condvar::new(),
        out: Mutex::new(theirs2),
        wake_dns: Mutex::new(WakeDnsState::new()),
        idempotency: DirectIdempotencyCache::new(
            DIRECT_IDEMPOTENCY_MAX_ENTRIES,
            DIRECT_IDEMPOTENCY_TTL,
        ),
        has_server_thread: AtomicBool::new(false),
        shutdown_deadline: Mutex::new(Some(Instant::now() + Duration::from_millis(20))),
        shutdown_done: Mutex::new(false),
        shutdown_cv: Condvar::new(),
        mosh_rt: Mutex::new(Some(mosh_rt2)),
    });
    let _keep2 = ours2;
    let mut observed2: Option<(Vec<u32>, Duration)> = None;
    inner2.shutdown_with(CREATING_TIMEOUT, |_session, pids, timeout| {
        observed2 = Some((pids.to_vec(), timeout));
    });
    let (pids2, timeout2) = observed2.expect("kill_fn must be invoked");
    assert_eq!(pids2, vec![4343]);
    assert_eq!(
        timeout2,
        Duration::ZERO,
        "shutdown_and_wait with expired shared deadline must clamp kill_timeout to zero"
    );
}

struct TempScript {
    path: String,
}

impl Drop for TempScript {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn write_temp_mosh_script(name: &str, port: u16) -> TempScript {
    let dir = std::env::temp_dir();
    let path = dir
        .join(format!("thurm-direct-{name}-{}.sh", std::process::id()))
        .to_string_lossy()
        .into_owned();
    std::fs::write(
        &path,
        format!("#!/bin/sh\necho 'MOSH CONNECT {port} AAAAAAAAAAAAAAAAAAAAAA'\n"),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    TempScript { path }
}

struct MockWgMoshHandle {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl MockWgMoshHandle {
    fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for MockWgMoshHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn mock_host_instruction(old_num: u64, new_num: u64, ack_num: u64, diff: &[u8]) -> thurm_mosh::wire::Instruction {
    let mut host_bytes = Vec::new();
    if !diff.is_empty() {
        assert!(diff.len() < 120);
        let inner_len = 2 + diff.len() as u8;
        let outer_len = 2 + inner_len;
        host_bytes.extend_from_slice(&[
            0x0a,
            outer_len,
            0x12,
            inner_len,
            0x22,
            diff.len() as u8,
        ]);
        host_bytes.extend_from_slice(diff);
    }
    thurm_mosh::wire::Instruction {
        protocol_version: thurm_mosh::wire::PROTOCOL_VERSION,
        old_num,
        new_num,
        ack_num,
        throwaway_num: 0,
        diff: host_bytes,
    }
}

fn spawn_mock_wg_mosh_server(
    udp: thurm_wg::WgUdpSocket,
    key: [u8; 16],
) -> MockWgMoshHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let join = std::thread::Builder::new()
        .name("mock-wg-mosh".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let crypto = thurm_mosh::crypto::Crypto::new(&key);
            let mut assembly = thurm_mosh::fragment::Assembly::default();
            let mut client_ack = 0u64;
            let mut host_state = 0u64;
            let mut srv_seq = 1u64;
            let mut buf = [0u8; 4096];

            rt.block_on(async {
                let mut send_inst = async |peer: SocketAddr, inst: &thurm_mosh::wire::Instruction| {
                    let frag = thurm_mosh::fragment::split(
                        srv_seq,
                        &thurm_mosh::wire::compress(&inst.encode()),
                    )
                    .remove(0);
                    let dgram = crypto.seal(
                        thurm_mosh::crypto::TO_CLIENT,
                        &thurm_mosh::crypto::Packet {
                            seq: srv_seq,
                            timestamp: 1000u16.wrapping_add(srv_seq as u16),
                            timestamp_reply: thurm_mosh::crypto::NO_TIMESTAMP,
                            payload: frag,
                        },
                    );
                    srv_seq += 1;
                    let _ = udp.send_to(&dgram, peer).await;
                };

                while !stop_bg.load(Ordering::Acquire) {
                    let Ok(Ok((n, src))) =
                        tokio::time::timeout(Duration::from_millis(50), udp.recv_from(&mut buf))
                            .await
                    else {
                        continue;
                    };
                    let Ok(pkt) = crypto.open(0, &buf[..n]) else {
                        continue;
                    };
                    let Ok(Some(whole)) = assembly.add(&pkt.payload) else {
                        continue;
                    };
                    let Ok(raw) = thurm_mosh::wire::decompress(&whole) else {
                        continue;
                    };
                    let Ok(inst) = thurm_mosh::wire::Instruction::decode(&raw) else {
                        continue;
                    };
                    client_ack = client_ack.max(inst.new_num);
                    if inst.new_num == thurm_mosh::ssp::SHUTDOWN {
                        send_inst(
                            src,
                            &mock_host_instruction(
                                host_state,
                                host_state,
                                thurm_mosh::ssp::SHUTDOWN,
                                b"",
                            ),
                        )
                        .await;
                        break;
                    }
                    if host_state == 0 {
                        host_state = 1;
                        send_inst(
                            src,
                            &mock_host_instruction(0, 1, client_ack, b"WG_MOSH_HELLO\r\n"),
                        )
                        .await;
                        continue;
                    }
                    if inst.diff.windows(4).any(|w| w == b"EXIT") {
                        send_inst(
                            src,
                            &mock_host_instruction(
                                host_state,
                                thurm_mosh::ssp::SHUTDOWN,
                                client_ack,
                                b"",
                            ),
                        )
                        .await;
                    } else if inst.diff.windows(5).any(|w| w == b"PING1") {
                        let next = host_state + 1;
                        send_inst(
                            src,
                            &mock_host_instruction(host_state, next, client_ack, b"PONG1\r\n"),
                        )
                        .await;
                        host_state = next;
                    } else if inst.diff.windows(5).any(|w| w == b"PING2") {
                        let next = host_state + 1;
                        send_inst(
                            src,
                            &mock_host_instruction(host_state, next, client_ack, b"PONG2\r\n"),
                        )
                        .await;
                        host_state = next;
                    } else {
                        send_inst(
                            src,
                            &mock_host_instruction(host_state, host_state, client_ack, b""),
                        )
                        .await;
                    }
                }
            });
        })
        .unwrap();
    MockWgMoshHandle {
        stop,
        join: Some(join),
    }
}

#[test]
fn resolve_wg_target_ip_validates_literals_families_and_allowed_ips() {
    use thurm_wg::{IpCidr, SecretKey, WgConfig, WgEndpoint, WgListenConfig, WgListenPeerConfig, WgPeerConfig, WgServer, WgTunnel};

    let srv_key = SecretKey::generate();
    let srv_pub = srv_key.public_key();
    let cli_key = SecretKey::generate();
    let cli_pub = cli_key.public_key();

    let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let listen_addr = probe.local_addr().unwrap();
    drop(probe);

    let _srv = WgServer::listen(WgListenConfig {
        private_key: srv_key,
        addresses: vec!["10.66.66.1/24".parse::<IpCidr>().unwrap()],
        listen_addr,
        mtu: 1280,
        peers: vec![WgListenPeerConfig {
            name: Some("cli".into()),
            public_key: cli_pub,
            preshared_key: None,
            allowed_ips: vec!["10.66.66.2/32".parse::<IpCidr>().unwrap()],
        }],
    })
    .unwrap();

    // IPv4-only interface with AllowedIPs covering 10.66.66.1/32 and fd00:66::1/128.
    let tunnel = WgTunnel::connect(WgConfig {
        private_key: cli_key,
        addresses: vec!["10.66.66.2/24".parse::<IpCidr>().unwrap()],
        mtu: 1280,
        dns: vec![],
        peer: WgPeerConfig {
            public_key: srv_pub,
            preshared_key: None,
            endpoint: WgEndpoint::Ip(listen_addr),
            allowed_ips: vec![
                "10.66.66.1/32".parse::<IpCidr>().unwrap(),
                "fd00:66::1/128".parse::<IpCidr>().unwrap(),
            ],
            persistent_keepalive: None,
        },
    })
    .unwrap();

    assert_eq!(
        resolve_wg_target_ip(&tunnel, "10.66.66.1").unwrap(),
        "10.66.66.1".parse::<IpAddr>().unwrap()
    );
    // IPv4-mapped IPv6 normalizes to IPv4.
    assert_eq!(
        resolve_wg_target_ip(&tunnel, "[::ffff:10.66.66.1]").unwrap(),
        "10.66.66.1".parse::<IpAddr>().unwrap()
    );
    // Hostnames must be rejected without OS DNS.
    assert!(resolve_wg_target_ip(&tunnel, "localhost").is_err());
    assert!(resolve_wg_target_ip(&tunnel, "mosh.example").is_err());
    // Disallowed IP outside AllowedIPs.
    assert!(resolve_wg_target_ip(&tunnel, "8.8.8.8").is_err());
    // IPv6 address without an IPv6 local interface address fails closed.
    assert!(resolve_wg_target_ip(&tunnel, "[fd00:66::1]").is_err());
    // Special IPs fail closed.
    assert!(resolve_wg_target_ip(&tunnel, "0.0.0.0").is_err());
    assert!(resolve_wg_target_ip(&tunnel, "224.0.0.1").is_err());
    assert!(resolve_wg_target_ip(&tunnel, "255.255.255.255").is_err());
}

fn b64_encode(input: &[u8], pad: bool) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

#[test]
fn direct_target_wireguard_runs_mosh_over_wg_pool_and_roams_on_wake() {
    use std::sync::atomic::Ordering;
    use thurm_remote::wireguard::{WgPool, WireGuardSpec};
    use thurm_wg::{IpCidr, SecretKey, WgListenConfig, WgListenPeerConfig, WgServer};

    let key = TestKey::new(12);
    let server = ssh_server(&key);
    let base = target(&server);
    let server_port = base.port;

    let srv_key = SecretKey::generate();
    let srv_pub = srv_key.public_key();
    let cli_key = SecretKey::generate();
    let cli_pub = cli_key.public_key();
    let psk = SecretKey::generate();

    let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let wg_listen_addr = probe.local_addr().unwrap();
    drop(probe);

    let wg_server = Arc::new(
        WgServer::listen(WgListenConfig {
            private_key: srv_key,
            addresses: vec!["10.66.77.1/24".parse::<IpCidr>().unwrap()],
            listen_addr: wg_listen_addr,
            mtu: 1280,
            peers: vec![WgListenPeerConfig {
                name: Some("direct-pool-peer".into()),
                public_key: cli_pub,
                preshared_key: Some(psk.clone()),
                allowed_ips: vec!["10.66.77.2/32".parse::<IpCidr>().unwrap()],
            }],
        })
        .expect("start WgServer"),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let wg_srv_bridge = Arc::clone(&wg_server);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
    let bridge_thread = std::thread::spawn(move || {
        let mut ready_tx = Some(ready_tx);
        let mut proxies = Vec::new();
        while !stop_srv.load(Ordering::Acquire) {
            let Ok(listener) = wg_srv_bridge.bind_listener(2224) else {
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
        .expect("wg server bridge ready");

    let profile_name = format!("direct-m2-pool-{}", std::process::id());
    let spec = WireGuardSpec {
        profile: Some(profile_name.clone()),
        endpoint: Some(wg_listen_addr.to_string()),
        server_public_key: Some(srv_pub.to_base64()),
        private_key: Some(thurm_config::RedactedSecret::new(b64_encode(
            cli_key.as_bytes(),
            true,
        ))),
        preshared_key: Some(thurm_config::RedactedSecret::new(b64_encode(
            psk.as_bytes(),
            true,
        ))),
        address: Some("10.66.77.2/24".into()),
        mtu: Some(1280),
        persistent_keepalive_secs: Some(0),
        allowed_ips: Some(vec!["10.66.77.1/32".into()]),
        ..Default::default()
    };
    let pool_key = spec.pool_key(&spec.resolve().unwrap());

    // Hostname in target.host must fail closed without OS DNS.
    let bad_target = DirectTarget {
        host: "not-an-ip.example".into(),
        port: 2224,
        user: base.user.clone(),
        host_keys: base.host_keys.clone(),
        mode: Mode::MoshOnly,
        mosh_server: None,
        mosh_ports: None,
        allow_tailscale_ssh: false,
        ssh_compression: Some(false),
        wireguard: Some(spec.clone()),
    };
    assert!(super::serve(bad_target, key.clone()).is_err());

    // Live Mosh over DirectTarget.wireguard (WgPool) + wake() roaming to a replacement WgTunnel.
    let mock_udp = wg_server.bind_udp().expect("bind mock wg server udp");
    let mock_port = mock_udp.local_addr().unwrap().port();
    let mock_handle = spawn_mock_wg_mosh_server(mock_udp, [0u8; 16]);
    let live_script = write_temp_mosh_script("wg-pool-live", mock_port);

    let t = DirectTarget {
        host: "10.66.77.1".into(),
        port: 2224,
        user: base.user.clone(),
        host_keys: base.host_keys.clone(),
        mode: Mode::MoshOnly,
        mosh_server: Some(live_script.path.clone()),
        mosh_ports: None,
        allow_tailscale_ssh: false,
        ssh_compression: Some(false),
        wireguard: Some(spec),
    };
    let (stream, direct) = super::serve(t, key).unwrap();
    let (tx, events) = mpsc::channel();
    let client = Client::from_stream(
        stream,
        "ios-wg-pool-mosh",
        false,
        &[thurm_proto::CAP_MOBILE],
        move |ev| {
            let _ = tx.send(ev);
        },
        || {},
    )
    .unwrap();
    let app = App {
        client,
        events,
        _direct: direct,
    };
    let pane = app.create();
    let info = app.panes().into_iter().find(|p| p.id == pane).unwrap();
    assert_eq!(info.program.unwrap().id, "mosh");
    app.client.request(Request::Subscribe { pane }).unwrap();
    app.wait_output(pane, "WG_MOSH_HELLO");

    app.client
        .request(Request::Input {
            pane,
            data: b"PING1".to_vec(),
        })
        .unwrap();
    app.wait_output(pane, "PONG1");

    let old_tunnel = app
        ._direct
        .inner
        .wg_tunnel
        .lock()
        .clone()
        .expect("initial wg_tunnel installed");

    // Trigger wake_with: must NEVER invoke OS DNS resolver, must NEVER prematurely clear
    // wg_tunnel to None before replacement connects, and must swap to a fresh WgTunnel via wake_wg.
    let wake_handle = app
        ._direct
        .wake_with(
            Arc::new(|_, _| panic!("OS DNS must never be called for DirectTarget.wireguard")),
            WAKE_DNS_TIMEOUT,
        )
        .expect("DirectTarget.wireguard wake should spawn WgReconnect task");
    assert!(
        app._direct.inner.wg_tunnel.lock().is_some(),
        "wg_tunnel must not be prematurely cleared to None while reconnecting"
    );
    let rt = app
        ._direct
        .inner
        .mosh_rt
        .lock()
        .as_ref()
        .unwrap()
        .handle()
        .clone();
    rt.block_on(wake_handle).unwrap();

    let new_tunnel = app
        ._direct
        .inner
        .wg_tunnel
        .lock()
        .clone()
        .expect("replacement wg_tunnel installed");
    assert!(
        !Arc::ptr_eq(&old_tunnel, &new_tunnel),
        "Direct::wake() should swap to a replacement pooled WgTunnel"
    );

    app.client
        .request(Request::Input {
            pane,
            data: b"PING2".to_vec(),
        })
        .unwrap();
    app.wait_output(pane, "PONG2");

    app.client
        .request(Request::Input {
            pane,
            data: b"EXIT".to_vec(),
        })
        .unwrap();
    app.wait("close", |ev| {
        matches!(ev, Event::PaneClosed { pane: p } if p == pane).then_some(())
    });

    drop(app);
    drop(old_tunnel);
    drop(new_tunnel);
    WgPool::shared().invalidate(&pool_key);
    mock_handle.stop();
    drop(live_script);

    stop.store(true, Ordering::Release);
    wg_server.shutdown();
    drop(wg_server);
    let _ = bridge_thread.join();
}

#[test]
fn direct_serve_wg_talks_to_real_mosh_server_when_installed() {
    use std::process::Command;

    let Ok(out) = Command::new("mosh-server")
        .args([
            "new",
            "-i",
            "127.0.0.1",
            "-c",
            "256",
            "-l",
            "LANG=en_US.UTF-8",
            "--",
            "/bin/sh",
        ])
        .env("LANG", "en_US.UTF-8")
        .output()
    else {
        eprintln!("no mosh-server here; skipped");
        return;
    };
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let connect = thurm_mosh::bootstrap::parse_connect(&text)
        .unwrap_or_else(|| panic!("no MOSH CONNECT in: {text}"))
        .unwrap();
    let real_port = connect.port;
    let key_b64 = b64_encode(&connect.key, false);
    struct PidKillGuard(Option<u32>);
    impl Drop for PidKillGuard {
        fn drop(&mut self) {
            if let Some(pid) = self.0 {
                let _ = Command::new("kill").arg(pid.to_string()).status();
            }
        }
    }
    let _mosh_pid_guard = PidKillGuard(connect.pid);

    let key = TestKey::new(13);
    let server = ssh_server(&key);
    let base = target(&server);
    let server_port = base.port;

    let (peer_a, peer_b) = thurm_wg::testing::make_peer_pair(1280);
    let peer_a = Arc::new(peer_a);
    let peer_b = Arc::new(peer_b);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let peer_b_srv = Arc::clone(&peer_b);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
    let bridge_thread = std::thread::spawn(move || {
        let mut ready_tx = Some(ready_tx);
        let mut proxies = Vec::new();
        while !stop_srv.load(Ordering::Acquire) {
            let Ok(listener) = peer_b_srv.bind_listener(2225) else {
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
    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    // Bridge peer_b WgUdpSocket <-> real mosh-server on 127.0.0.1:real_port.
    let wg_udp = peer_b.bind_udp().unwrap();
    let wg_udp_port = wg_udp.local_addr().unwrap().port();
    let stop_udp = Arc::clone(&stop);
    let udp_bridge = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let real_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            real_udp
                .connect(("127.0.0.1", real_port))
                .await
                .unwrap();
            let mut wg_buf = [0u8; 4096];
            let mut os_buf = [0u8; 4096];
            let mut client_wg_addr: Option<SocketAddr> = None;
            while !stop_udp.load(Ordering::Acquire) {
                tokio::select! {
                    r = wg_udp.recv_from(&mut wg_buf) => match r {
                        Ok((n, src)) => {
                            client_wg_addr = Some(src);
                            let _ = real_udp.send(&wg_buf[..n]).await;
                        }
                        Err(_) => break,
                    },
                    r = real_udp.recv(&mut os_buf) => match r {
                        Ok(n) => {
                            if let Some(dst) = client_wg_addr {
                                let _ = wg_udp.send_to(&os_buf[..n], dst).await;
                            }
                        }
                        Err(_) => break,
                    },
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        });
    });

    let dir = std::env::temp_dir();
    let script_path = dir
        .join(format!("thurm-direct-wg-real-{}.sh", std::process::id()))
        .to_string_lossy()
        .into_owned();
    std::fs::write(
        &script_path,
        format!("#!/bin/sh\necho 'MOSH CONNECT {wg_udp_port} {key_b64}'\n"),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _script_cleanup = TempScript {
        path: script_path.clone(),
    };

    let t = DirectTarget {
        host: "10.66.66.1".into(),
        port: 2225,
        user: base.user,
        host_keys: base.host_keys,
        mode: Mode::MoshOnly,
        mosh_server: Some(script_path),
        mosh_ports: None,
        allow_tailscale_ssh: false,
        ssh_compression: Some(false),
        wireguard: None,
    };
    let (stream, direct) = super::serve_wg(Arc::clone(&peer_a), t, key).unwrap();
    let (tx, events) = mpsc::channel();
    let client = Client::from_stream(
        stream,
        "ios-wg-real-mosh",
        false,
        &[thurm_proto::CAP_MOBILE],
        move |ev| {
            let _ = tx.send(ev);
        },
        || {},
    )
    .unwrap();
    let app = App {
        client,
        events,
        _direct: direct,
    };
    let pane = app.create();
    let info = app.panes().into_iter().find(|p| p.id == pane).unwrap();
    assert_eq!(info.program.unwrap().id, "mosh");
    app.client.request(Request::Subscribe { pane }).unwrap();
    app.client
        .request(Request::Input {
            pane,
            data: b"printf 'wg-real-%d\\n' 42\r".to_vec(),
        })
        .unwrap();
    app.wait_output(pane, "wg-real-42");

    let wake_handle = app
        ._direct
        .wake_with(
            Arc::new(|_, _| panic!("OS DNS must never run")),
            WAKE_DNS_TIMEOUT,
        )
        .unwrap();
    let rt = app
        ._direct
        .inner
        .mosh_rt
        .lock()
        .as_ref()
        .unwrap()
        .handle()
        .clone();
    rt.block_on(wake_handle).unwrap();
    app.client
        .request(Request::Input {
            pane,
            data: b"echo wg-after-wake\r".to_vec(),
        })
        .unwrap();
    app.wait_output(pane, "wg-after-wake");

    app.client
        .request(Request::Input {
            pane,
            data: b"exit\r".to_vec(),
        })
        .unwrap();
    app.wait("close", |ev| {
        matches!(ev, Event::PaneClosed { pane: p } if p == pane).then_some(())
    });

    drop(app);
    stop.store(true, Ordering::Release);
    peer_b.shutdown();
    drop(peer_a);
    drop(peer_b);
    let _ = udp_bridge.join();
    let _ = bridge_thread.join();
}

#[cfg(target_vendor = "apple")]
#[test]
fn direct_socket_sets_so_nosigpipe() {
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

    let key = TestKey::new(1);
    let server = ssh_server(&key);
    let (stream, _direct) = super::serve(direct_target(&server, Mode::Ssh), key).unwrap();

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
    assert_ne!(val, 0, "direct transport socket must set SO_NOSIGPIPE");
}
