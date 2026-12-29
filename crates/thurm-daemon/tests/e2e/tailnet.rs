use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;

use thurm_proto::tailnet::{TailscaleState, write_ingress};

use super::*;

fn send(s: &mut UnixStream, id: u64, request: Request) -> Result<Response, String> {
    s.write_all(&codec::encode(&Envelope { id, request }).unwrap())
        .unwrap();
    loop {
        let frame = codec::read_frame(s).unwrap().expect("daemon closed");
        if let ServerMessage::Response { id: got, result } = codec::decode(&frame).unwrap()
            && got == id
        {
            return result;
        }
    }
}

fn hello(s: &mut UnixStream) {
    let r = send(
        s,
        1,
        Request::Hello {
            client: "e2e-tailnet".into(),
            version: PROTOCOL_VERSION,
            ui: false,
            capabilities: vec![],
        },
    );
    assert!(matches!(r, Ok(Response::Hello { .. })), "{r:?}");
}

fn whoami(s: &mut UnixStream) -> Principal {
    match send(s, 2, Request::Whoami) {
        Ok(Response::Whoami(p)) => p,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_local_peer_is_its_uid() {
    let env = Env::new("tailnet-peer");
    let _daemon = env.start();
    let mut s = UnixStream::connect(&env.socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    hello(&mut s);
    let p = whoami(&mut s);
    assert_eq!(p.kind, PrincipalKind::Peer);
    assert_eq!(p.uid, Some(unsafe { libc::getuid() }));
}

#[test]
fn an_ingress_preamble_makes_a_tailnet_caller() {
    let env = Env::new("tailnet-ingress");
    let _daemon = env.start();
    let mut s = UnixStream::connect(&env.socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let caller = Principal {
        kind: PrincipalKind::Tailscale,
        display: "me@example.com".into(),
        user_id: Some(42),
        login_name: Some("me@example.com".into()),
        node: Some("phone".into()),
        via: Some("node".into()),
        ..Default::default()
    };
    write_ingress(&mut s, &caller).unwrap();
    hello(&mut s);
    assert_eq!(whoami(&mut s), caller);
}

#[test]
fn a_preamble_after_the_first_frame_ends_the_connection() {
    let env = Env::new("tailnet-late-ingress");
    let _daemon = env.start();
    let mut s = UnixStream::connect(&env.socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    hello(&mut s);
    // Read as a frame, the magic is too long: the daemon may drop the connection immediately upon
    // reading the 4-byte magic, before the remaining preamble bytes finish writing.
    if let Err(err) = write_ingress(&mut s, &Principal::default()) {
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ),
            "unexpected write_ingress error: {err}"
        );
    }
    let mut buf = [0u8; 1];
    let n = s.read(&mut buf).unwrap_or(0);
    assert_eq!(n, 0, "connection still open");
}

/// A helper that answers every command as a running node.
fn stub_helper(env: &Env) -> PathBuf {
    let path = env.dir.join("thurm-tailnet");
    std::fs::write(
        &path,
        r#"#!/bin/sh
while IFS= read -r line <&3; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  printf '{"id":%s,"error":null,"status":{"state":"running","hostname":"stub","dns_name":"stub.tail1234.ts.net","url":"wss://stub.tail1234.ts.net/v1/connect","tags":[],"host_urls":[],"https":{"state":"ready"}}}\n' "$id" >&3
done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn enable_runs_the_helper_and_reports_its_status() {
    let env = Env::new("tailnet-enable");
    let helper = stub_helper(&env);
    let _daemon = env.start_with(&[("THURM_TAILNET", &helper)]);
    let (c, rx) = env.connect();
    let r = c
        .request_timeout(
            Request::TailscaleEnable {
                hostname: Some("stub".into()),
                allow_tailnet_members: false,
                advertise_tags: vec![],
                auth_key: None,
            },
            Some(Duration::from_secs(10)),
        )
        .unwrap();
    let Response::TailscaleStatus(status) = r else {
        panic!("{r:?}")
    };
    assert_eq!(status.state, TailscaleState::Running);
    assert_eq!(status.dns_name.as_deref(), Some("stub.tail1234.ts.net"));

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Event::TailscaleStatusChanged(s)) if s.state == TailscaleState::Running => break,
            Ok(_) => continue,
            Err(_) => panic!("no TailscaleStatusChanged event"),
        }
    }
    match c.request(Request::TailscaleStatus).unwrap() {
        Response::TailscaleStatus(s) => assert_eq!(s.state, TailscaleState::Running),
        other => panic!("{other:?}"),
    }
}

#[test]
fn enable_refuses_tags_without_members() {
    let env = Env::new("tailnet-tags");
    let _daemon = env.start();
    let (c, _rx) = env.connect();
    let r = c.request(Request::TailscaleEnable {
        hostname: None,
        allow_tailnet_members: false,
        advertise_tags: vec!["tag:thurm".into()],
        auth_key: None,
    });
    let err = format!("{:?}", r.unwrap_err());
    assert!(err.contains("owner-only"), "{err}");
}

#[test]
fn enable_without_the_helper_reports_it_missing() {
    let env = Env::new("tailnet-missing");
    let missing = env.dir.join("no-such-helper");
    let _daemon = env.start_with(&[("THURM_TAILNET", &missing)]);
    let (c, _rx) = env.connect();
    let r = c.request(Request::TailscaleEnable {
        hostname: None,
        allow_tailnet_members: false,
        advertise_tags: vec![],
        auth_key: None,
    });
    assert!(r.is_err(), "{r:?}");
    match c.request(Request::TailscaleStatus).unwrap() {
        Response::TailscaleStatus(s) => {
            assert_eq!(s.state, TailscaleState::Error);
            assert!(s.error.is_some());
        }
        other => panic!("{other:?}"),
    }
}

/// A helper answering every command as a running node enrolled with a tag.
fn tagged_helper(env: &Env) -> PathBuf {
    let path = env.dir.join("thurm-tailnet");
    std::fs::write(
        &path,
        r#"#!/bin/sh
while IFS= read -r line <&3; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  printf '{"id":%s,"error":null,"status":{"state":"running","hostname":"stub","tags":["tag:thurm"],"host_urls":[],"allow_tailnet_members":true,"https":{"state":"ready"}}}\n' "$id" >&3
done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn enable(c: &Client, allow_tailnet_members: bool) -> Result<Response, String> {
    c.request_timeout(
        Request::TailscaleEnable {
            hostname: None,
            allow_tailnet_members,
            advertise_tags: vec![],
            auth_key: None,
        },
        Some(Duration::from_secs(10)),
    )
    .map_err(|e| format!("{e:?}"))
}

#[test]
fn a_tagged_node_is_not_narrowed_to_its_owner() {
    let env = Env::new("tailnet-tagged-again");
    let helper = tagged_helper(&env);
    let _daemon = env.start_with(&[("THURM_TAILNET", &helper)]);
    let (c, _rx) = env.connect();
    enable(&c, true).unwrap();
    // `thurm tailscale on` again without --allow-tailnet-members.
    let err = enable(&c, false).unwrap_err();
    assert!(err.contains("tagged"), "{err}");
    match c.request(Request::TailscaleStatus).unwrap() {
        Response::TailscaleStatus(s) => assert!(s.allow_tailnet_members, "{s:?}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn logout_without_the_helper_is_not_reported_done() {
    let env = Env::new("tailnet-logout-missing");
    let missing = env.dir.join("no-such-helper");
    let _daemon = env.start_with(&[("THURM_TAILNET", &missing)]);
    let (c, _rx) = env.connect();
    let r = c.request_timeout(Request::TailscaleLogout, Some(Duration::from_secs(10)));
    assert!(r.is_err(), "{r:?}");
}

#[test]
fn a_helper_that_exits_is_restarted_once_it_can_start_again() {
    let env = Env::new("tailnet-restart");
    let path = env.dir.join("thurm-tailnet");
    let runs = env.dir.join("runs");
    // The first run answers, then exits; later ones keep running.
    std::fs::write(
        &path,
        format!(
            r#"#!/bin/sh
echo run >> '{runs}'
while IFS= read -r line <&3; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  printf '{{"id":%s,"error":null,"status":{{"state":"running","hostname":"stub","tags":[],"host_urls":[],"https":{{"state":"ready"}}}}}}\n' "$id" >&3
  [ "$(wc -l < '{runs}')" -eq 1 ] && exit 0
done
"#,
            runs = runs.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let away = env.dir.join("thurm-tailnet.away");
    let _daemon = env.start_with(&[("THURM_TAILNET", &path)]);
    let (c, _rx) = env.connect();
    enable(&c, false).unwrap();
    // The helper exits; while it can't be started, restarting fails.
    std::fs::rename(&path, &away).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    std::fs::rename(&away, &path).unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let restarted = std::fs::read_to_string(&runs)
            .unwrap_or_default()
            .lines()
            .count()
            >= 2;
        let running = matches!(
            c.request(Request::TailscaleStatus).unwrap(),
            Response::TailscaleStatus(s) if s.state == TailscaleState::Running
        );
        if restarted && running {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the helper was not started again"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A helper that writes its pid to `pids` and, with `says_build`, reports the sha256 of its own
/// file as the real helper does. Written beside and renamed over, as an update replaces it.
fn build_helper(env: &Env, says_build: bool, version: &str) -> PathBuf {
    let path = env.dir.join("thurm-tailnet");
    let pids = env.dir.join("pids");
    let build = if says_build { r#","build":"%s""# } else { "" };
    let script = format!(
        r#"#!/bin/sh
# {version}
build=$(shasum -a 256 "$0" | cut -d' ' -f1)
# Only once its build is read: the test may replace the file as soon as it sees the pid.
echo $$ >> '{pids}'
while IFS= read -r line <&3; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  printf '{{"id":%s,"error":null,"status":{{"state":"running","hostname":"stub","tags":[],"host_urls":[],"https":{{"state":"ready"}}}}{build}}}\n' "$id" "$build" >&3
done
"#,
        pids = pids.display()
    );
    let next = env.dir.join("thurm-tailnet.next");
    std::fs::write(&next, script).unwrap();
    std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&next, &path).unwrap();
    path
}

/// Serving from the config, as `tailscale.enabled` keeps it, so the new image serves too.
fn serve_from_config(env: &Env) {
    let mut cfg = std::fs::OpenOptions::new()
        .append(true)
        .open(env.dir.join("config/config.toml"))
        .unwrap();
    writeln!(cfg, "\n[tailscale]\nenabled = true\nhostname = \"stub\"").unwrap();
}

fn first_helper(env: &Env) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(&pid) = helper_pids(env).first() {
            return pid;
        }
        assert!(Instant::now() < deadline, "no helper started");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn helper_pids(env: &Env) -> Vec<i32> {
    std::fs::read_to_string(env.dir.join("pids"))
        .unwrap_or_default()
        .lines()
        .map(|l| l.parse().unwrap())
        .collect()
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

/// What an update does, then a connection to the new image.
fn upgrade(env: &Env, daemon: &Daemon, c: Arc<Client>) -> Arc<Client> {
    let mut req = env.socket.as_os_str().to_owned();
    req.push(".upgrade");
    std::fs::write(PathBuf::from(req), env!("CARGO_BIN_EXE_thurmd")).unwrap();
    assert_eq!(
        unsafe { libc::kill(daemon.child.id() as i32, libc::SIGUSR2) },
        0
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while c.is_alive() {
        assert!(Instant::now() < deadline, "old image kept the connection");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(c);
    env.connect().0
}

fn wait_for_replacement(env: &Env, c: &Client, old: i32) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let pids = helper_pids(env);
        let running = matches!(
            c.request(Request::TailscaleStatus).unwrap(),
            Response::TailscaleStatus(s) if s.state == TailscaleState::Running
        );
        if pids.len() == 2 && alive(pids[1]) && !alive(old) && running {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "helper {old} was not replaced: {pids:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn an_upgrade_replaces_a_helper_whose_executable_changed() {
    let env = Env::new("tailnet-upgrade-new");
    let helper = build_helper(&env, true, "v1");
    serve_from_config(&env);
    let daemon = env.start_with(&[("THURM_TAILNET", &helper)]);
    let (c, _rx) = env.connect();
    let old = first_helper(&env);

    build_helper(&env, true, "v2");
    let c = upgrade(&env, &daemon, c);
    wait_for_replacement(&env, &c, old);
}

#[test]
fn an_upgrade_replaces_a_helper_too_old_to_say_its_build() {
    let env = Env::new("tailnet-upgrade-old");
    let helper = build_helper(&env, false, "v1");
    serve_from_config(&env);
    let daemon = env.start_with(&[("THURM_TAILNET", &helper)]);
    let (c, _rx) = env.connect();
    let old = first_helper(&env);

    let c = upgrade(&env, &daemon, c);
    wait_for_replacement(&env, &c, old);
}

#[test]
fn an_upgrade_keeps_a_helper_that_is_current() {
    let env = Env::new("tailnet-upgrade-same");
    let helper = build_helper(&env, true, "v1");
    serve_from_config(&env);
    let daemon = env.start_with(&[("THURM_TAILNET", &helper)]);
    let (c, _rx) = env.connect();
    let old = first_helper(&env);

    let c = upgrade(&env, &daemon, c);
    match c.request(Request::TailscaleStatus).unwrap() {
        Response::TailscaleStatus(s) => assert_eq!(s.state, TailscaleState::Running),
        other => panic!("{other:?}"),
    }
    // Long enough for the new image to have compared builds.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(helper_pids(&env), vec![old]);
    assert!(alive(old));
}

#[test]
fn an_upgrade_replaces_a_helper_that_fails_the_status_probe() {
    let env = Env::new("tailnet-upgrade-failing");
    let path = env.dir.join("thurm-tailnet");
    let pids = env.dir.join("pids");
    // An old helper (no build) that answers `status` with an error.
    std::fs::write(
        &path,
        format!(
            r#"#!/bin/sh
echo $$ >> '{pids}'
while IFS= read -r line <&3; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
  *'"cmd":"status"'*) printf '{{"id":%s,"error":"broken","status":null}}\n' "$id" >&3 ;;
  *) printf '{{"id":%s,"error":null,"status":{{"state":"running","hostname":"stub","tags":[],"host_urls":[],"https":{{"state":"ready"}}}}}}\n' "$id" >&3 ;;
  esac
done
"#,
            pids = pids.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    serve_from_config(&env);
    let daemon = env.start_with(&[("THURM_TAILNET", &path)]);
    let (c, _rx) = env.connect();
    let old = first_helper(&env);

    // The installed helper is a working one.
    build_helper(&env, true, "v2");
    let c = upgrade(&env, &daemon, c);
    wait_for_replacement(&env, &c, old);
}
