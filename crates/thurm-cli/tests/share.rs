//! Integration tests for `thurm share` CLI against a live `thurmd` daemon.

use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use thurm_client::{Client, ConnectOptions};
use thurm_proto::layout::{Layout, LayoutNode, TabLayout, WindowLayout, Workspace};
use thurm_proto::tailnet::{IngressPreamble, Principal, PrincipalKind, write_ingress_with_share};
use thurm_proto::{
    CAP_PRESENCE, CAP_SHARE, CreatePane, Envelope, Event, PROTOCOL_VERSION, PaneId, PaneSize,
    Request, Response, ServerMessage, ShareInfo, codec,
};

fn binaries() -> PathBuf {
    let thurm = PathBuf::from(env!("CARGO_BIN_EXE_thurm"));
    let dir = thurm.parent().unwrap().to_path_buf();
    if !dir.join("thurmd").is_file() {
        let mut c = Command::new(env!("CARGO"));
        c.args(["build", "-p", "thurm-daemon"]);
        if dir.ends_with("release") {
            c.arg("--release");
        }
        let up = dir.parent().unwrap();
        if up.join("CACHEDIR.TAG").is_file() {
            c.arg("--target-dir").arg(up);
        } else if let Some(root) = up.parent().filter(|r| r.join("CACHEDIR.TAG").is_file()) {
            c.arg("--target-dir").arg(root);
            c.arg("--target").arg(up.file_name().unwrap());
        }
        assert!(c.status().unwrap().success(), "building thurmd");
    }
    dir
}

struct TestEnv {
    dir: PathBuf,
    socket: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
    home: PathBuf,
    daemon: Child,
}

impl TestEnv {
    fn start(name: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "thurm-cli-share-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let config_dir = dir.join("config");
        let state_dir = dir.join("state");
        let home = dir.join("home");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            "[terminal]\nshell = [\"/bin/sh\"]\n[tailscale]\nweb = false\n",
        )
        .unwrap();

        let socket = dir.join("d.sock");
        let bins = binaries();
        let daemon = Command::new(bins.join("thurmd"))
            .args(["--foreground", "--socket"])
            .arg(&socket)
            .env("HOME", &home)
            .env("THURM_CONFIG_DIR", &config_dir)
            .env("THURM_STATE_DIR", &state_dir)
            .env("SHELL", "/bin/sh")
            .env("PS1", "$ ")
            .env("THURM_TRUST_UI_CLIENTS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn thurmd");

        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            assert!(Instant::now() < deadline, "thurmd did not start");
            std::thread::sleep(Duration::from_millis(20));
        }

        Self {
            dir,
            socket,
            config_dir,
            state_dir,
            home,
            daemon,
        }
    }

    fn connect_local(&self, ui: bool) -> Client {
        std::sync::Arc::try_unwrap(
            Client::connect(
                ConnectOptions {
                    socket: self.socket.clone(),
                    spawn_daemon: None,
                    client_name: "share-cli-test",
                    ui,
                },
                |_| {},
                || {},
            )
            .expect("connect local"),
        )
        .unwrap_or_else(|_| panic!("expected single Arc owner"))
    }

    fn thurm(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_thurm"));
        cmd.env("HOME", &self.home)
            .env("THURM_SOCKET", &self.socket)
            .env("THURM_CONFIG_DIR", &self.config_dir)
            .env("THURM_STATE_DIR", &self.state_dir)
            .env_remove("THURM_PANE_ID");
        cmd
    }

    fn connect_share_guest(&self, share_id: &str, name: &str) -> GuestConn {
        let mut stream = UnixStream::connect(&self.socket).expect("connect guest socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let preamble = IngressPreamble {
            principal: Principal {
                kind: PrincipalKind::Tailscale,
                display: name.into(),
                user_id: Some(77),
                node: Some("guest-laptop".into()),
                via: Some("node".into()),
                ..Default::default()
            },
            share_id: Some(share_id.to_owned()),
        };
        write_ingress_with_share(&mut stream, &preamble).unwrap();
        GuestConn { stream, next_id: 1 }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct GuestConn {
    stream: UnixStream,
    next_id: u64,
}

impl GuestConn {
    fn send_req(&mut self, request: Request) -> (Result<Response, String>, Vec<Event>) {
        let id = self.next_id;
        self.next_id += 1;
        self.stream
            .write_all(&codec::encode(&Envelope { id, request }).unwrap())
            .unwrap();
        self.stream.flush().unwrap();
        let mut events = Vec::new();
        loop {
            let frame = codec::read_frame(&mut self.stream)
                .expect("read frame")
                .expect("daemon closed unexpectedly");
            match codec::decode::<ServerMessage>(&frame).expect("decode ServerMessage") {
                ServerMessage::Response { id: got, result } if got == id => {
                    return (result, events);
                }
                ServerMessage::Response { .. } => {}
                ServerMessage::Event(ev) => events.push(ev),
            }
        }
    }

    fn wait_closed(&mut self) -> Vec<Event> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut events = Vec::new();
        let _ = self
            .stream
            .set_read_timeout(Some(Duration::from_millis(200)));
        loop {
            match codec::read_frame(&mut self.stream) {
                Ok(Some(frame)) => {
                    if let Ok(ServerMessage::Event(ev)) = codec::decode::<ServerMessage>(&frame) {
                        events.push(ev);
                    }
                }
                Ok(None) => return events,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    assert!(Instant::now() < deadline, "guest socket did not close");
                }
                Err(_) => return events,
            }
        }
    }
}

fn create_cat_pane(c: &Client) -> PaneId {
    let Response::PaneCreated { pane } = c
        .request(Request::CreatePane(CreatePane {
            command: Some(vec!["/bin/cat".into()]),
            size: PaneSize::default(),
            ..Default::default()
        }))
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    pane
}

fn simple_tab(pane: PaneId) -> TabLayout {
    TabLayout {
        title: None,
        root: LayoutNode::local(pane),
        focused: pane,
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

#[test]
fn share_create_default_env_and_list_never_exposes_secret() {
    let env = TestEnv::start("create-list");
    let local = env.connect_local(false);
    let p1 = create_cat_pane(&local);

    // 1. Explicit --pane with --json, label, ttl; tailscale.web=false warns on stderr.
    let out1 = env
        .thurm()
        .args([
            "share",
            "--pane",
            &p1.to_string(),
            "--ttl",
            "120",
            "--label",
            "pair debug",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "thurm share failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        stderr1.contains("tailscale.web"),
        "expected tailscale.web warning in stderr: {stderr1}"
    );
    let v1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
    let id1 = v1["id"].as_str().unwrap().to_owned();
    let secret1 = v1["secret"].as_str().unwrap().to_owned();
    assert_eq!(id1.len(), 22);
    assert_eq!(secret1.len(), 43);
    assert_eq!(v1["url"].as_str().unwrap(), format!("/s/{id1}#{secret1}"));
    assert_eq!(v1["scope"]["pane"], p1);
    assert_eq!(v1["mode"], "read_only");
    assert_eq!(v1["label"], "pair debug");

    // 2. Default to $THURM_PANE_ID when neither --pane nor --workspace is given.
    let out2 = env
        .thurm()
        .env("THURM_PANE_ID", p1.to_string())
        .args(["share", "--interactive"])
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "default pane share failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let url2 = String::from_utf8_lossy(&out2.stdout).trim().to_owned();
    let (path2, secret2) = url2.split_once('#').expect("url must have #secret");
    let id2 = path2.strip_prefix("/s/").expect("url must have /s/<id>");
    assert_eq!(id2.len(), 22);
    assert_eq!(secret2.len(), 43);

    // 3. `thurm share list` (plain + JSON) never exposes secrets.
    let list_json = env
        .thurm()
        .args(["share", "list", "--json"])
        .output()
        .unwrap();
    assert!(list_json.status.success());
    let list_stdout = String::from_utf8_lossy(&list_json.stdout);
    assert!(!list_stdout.contains(&secret1), "list leaked secret1");
    assert!(!list_stdout.contains(secret2), "list leaked secret2");
    let shares: Vec<ShareInfo> = serde_json::from_slice(&list_json.stdout).unwrap();
    assert_eq!(shares.len(), 2);

    let list_plain = env.thurm().args(["share", "list"]).output().unwrap();
    assert!(list_plain.status.success());
    let plain_stdout = String::from_utf8_lossy(&list_plain.stdout);
    assert!(plain_stdout.contains(&id1));
    assert!(plain_stdout.contains(id2));
    assert!(plain_stdout.contains("pair debug"));
    assert!(!plain_stdout.contains(&secret1));
    assert!(!plain_stdout.contains(secret2));
}

#[test]
fn share_workspace_resolves_unique_name_and_fails_closed_on_ambiguous_remote_or_unknown() {
    let env = TestEnv::start("workspace");
    let local = env.connect_local(true);
    let p1 = create_cat_pane(&local);
    let p2 = create_cat_pane(&local);
    let p3 = create_cat_pane(&local);

    let layout = Layout {
        windows: vec![WindowLayout {
            tabs: vec![simple_tab(p1)],
            workspace: 10,
            ..Default::default()
        }],
        workspaces: vec![
            Workspace {
                id: 10,
                name: "alpha".into(),
                ..Default::default()
            },
            Workspace {
                id: 11,
                name: "dup".into(),
                tabs: vec![simple_tab(p2)],
                ..Default::default()
            },
            Workspace {
                id: 12,
                name: "dup".into(),
                tabs: vec![simple_tab(p3)],
                ..Default::default()
            },
            Workspace {
                id: 13,
                name: "remote-box".into(),
                host: Some("devbox".into()),
                tabs: vec![TabLayout {
                    title: None,
                    root: LayoutNode::Pane {
                        id: 999,
                        host: Some("devbox".into()),
                    },
                    focused: 999,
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
                }],
                ..Default::default()
            },
        ],
        quick: None,
    };
    local
        .request(Request::SetLayout {
            json: serde_json::to_string(&layout).unwrap(),
        })
        .unwrap();

    // By unique name:
    let by_name = env
        .thurm()
        .args(["share", "--workspace", "alpha", "--json"])
        .output()
        .unwrap();
    assert!(
        by_name.status.success(),
        "{}",
        String::from_utf8_lossy(&by_name.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&by_name.stdout).unwrap();
    assert_eq!(v["scope"]["workspace"], 10);

    // By numeric ID:
    let by_id = env
        .thurm()
        .args(["share", "--workspace", "11", "--json"])
        .output()
        .unwrap();
    assert!(by_id.status.success());
    let v: serde_json::Value = serde_json::from_slice(&by_id.stdout).unwrap();
    assert_eq!(v["scope"]["workspace"], 11);

    // Ambiguous name must fail closed:
    let ambig = env
        .thurm()
        .args(["share", "--workspace", "dup"])
        .output()
        .unwrap();
    assert!(!ambig.status.success());
    let ambig_err = String::from_utf8_lossy(&ambig.stderr);
    assert!(ambig_err.contains("ambiguous"), "{ambig_err}");

    // Remote workspace by name and ID must fail closed:
    let remote_name = env
        .thurm()
        .args(["share", "--workspace", "remote-box"])
        .output()
        .unwrap();
    assert!(!remote_name.status.success());
    assert!(String::from_utf8_lossy(&remote_name.stderr).contains("remote"));

    let remote_id = env
        .thurm()
        .args(["share", "--workspace", "13"])
        .output()
        .unwrap();
    assert!(!remote_id.status.success());
    assert!(String::from_utf8_lossy(&remote_id.stderr).contains("remote"));

    // Unknown workspace must fail closed:
    let missing = env
        .thurm()
        .args(["share", "--workspace", "does-not-exist"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("not found"));
}

#[test]
fn share_approve_deny_and_revoke_lifecycle() {
    let env = TestEnv::start("approve-deny-revoke");
    let local = env.connect_local(false);
    let p1 = create_cat_pane(&local);

    let created = env
        .thurm()
        .args(["share", "--pane", &p1.to_string(), "--read-only", "--json"])
        .output()
        .unwrap();
    assert!(created.status.success());
    let v: serde_json::Value = serde_json::from_slice(&created.stdout).unwrap();
    let share_id = v["id"].as_str().unwrap().to_owned();
    let secret = v["secret"].as_str().unwrap().to_owned();

    // Guest 1 authenticates and requests control.
    let mut g1 = env.connect_share_guest(&share_id, "alice@example.com");
    let (hello1, _) = g1.send_req(Request::Hello {
        client: "web-guest-1".into(),
        version: PROTOCOL_VERSION,
        ui: false,
        capabilities: vec![CAP_SHARE.into(), CAP_PRESENCE.into()],
    });
    assert!(hello1.is_ok());
    let (auth1, _) = g1.send_req(Request::AuthenticateShare {
        share_id: share_id.clone(),
        secret: secret.clone(),
    });
    assert!(matches!(auth1, Ok(Response::ShareSession(s)) if !s.interactive));

    // Read-only guest cannot type yet.
    let (ro_input, _) = g1.send_req(Request::Input {
        pane: p1,
        data: b"nope\n".to_vec(),
    });
    assert!(ro_input.is_err());

    let (req1, _) = g1.send_req(Request::RequestShareControl {
        reason: Some("let me run tests".into()),
    });
    assert!(matches!(req1, Ok(Response::ShareSession(s)) if s.control_requested));

    // `thurm share list` shows the pending control request.
    let list_out = env
        .thurm()
        .args(["share", "list", "--json"])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let shares: Vec<ShareInfo> = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(shares.len(), 1);
    assert_eq!(shares[0].pending_control_requests.len(), 1);
    let req_id_1 = shares[0].pending_control_requests[0].request_id;

    // Approve via CLI.
    let approve = env
        .thurm()
        .args(["share", "approve", &req_id_1.to_string()])
        .output()
        .unwrap();
    assert!(
        approve.status.success(),
        "{}",
        String::from_utf8_lossy(&approve.stderr)
    );

    // Guest 1 can now send Input.
    let (rw_input, events1) = g1.send_req(Request::Input {
        pane: p1,
        data: b"hello\n".to_vec(),
    });
    assert!(rw_input.is_ok(), "{rw_input:?}");
    assert!(events1.iter().any(|ev| matches!(
        ev,
        Event::ShareControlUpdated { share_id: sid, interactive: true, approved_by_host: true, .. } if sid == &share_id
    )));

    // Guest 2 joins same share (stays read-only!) and requests control -> denied via CLI.
    let mut g2 = env.connect_share_guest(&share_id, "bob@example.com");
    let (hello2, _) = g2.send_req(Request::Hello {
        client: "web-guest-2".into(),
        version: PROTOCOL_VERSION,
        ui: false,
        capabilities: vec![CAP_SHARE.into(), CAP_PRESENCE.into()],
    });
    assert!(hello2.is_ok());
    let (auth2, _) = g2.send_req(Request::AuthenticateShare {
        share_id: share_id.clone(),
        secret,
    });
    assert!(matches!(auth2, Ok(Response::ShareSession(s)) if !s.interactive));
    g2.send_req(Request::RequestShareControl {
        reason: Some("me too".into()),
    })
    .0
    .unwrap();

    let list_out2 = env
        .thurm()
        .args(["share", "list", "--json"])
        .output()
        .unwrap();
    let shares2: Vec<ShareInfo> = serde_json::from_slice(&list_out2.stdout).unwrap();
    assert_eq!(shares2[0].pending_control_requests.len(), 1);
    let req_id_2 = shares2[0].pending_control_requests[0].request_id;

    let deny = env
        .thurm()
        .args(["share", "deny", &req_id_2.to_string()])
        .output()
        .unwrap();
    assert!(deny.status.success());

    let (denied_input, events2) = g2.send_req(Request::Input {
        pane: p1,
        data: b"still-no\n".to_vec(),
    });
    assert!(denied_input.is_err());
    assert!(events2.iter().any(|ev| matches!(
        ev,
        Event::ShareControlUpdated { share_id: sid, interactive: false, approved_by_host: true, .. } if sid == &share_id
    )));

    // Revoke single share via CLI -> both guests receive ShareRevoked and disconnect.
    let revoke = env
        .thurm()
        .args(["share", "revoke", &share_id])
        .output()
        .unwrap();
    assert!(revoke.status.success());

    let closed1 = g1.wait_closed();
    let closed2 = g2.wait_closed();
    assert!(
        closed1
            .iter()
            .any(|ev| matches!(ev, Event::ShareRevoked { share_id: sid, .. } if sid == &share_id))
    );
    assert!(
        closed2
            .iter()
            .any(|ev| matches!(ev, Event::ShareRevoked { share_id: sid, .. } if sid == &share_id))
    );

    // Create two more shares and revoke --all.
    for _ in 0..2 {
        let out = env
            .thurm()
            .args(["share", "--pane", &p1.to_string()])
            .output()
            .unwrap();
        assert!(out.status.success());
    }
    let revoke_all = env
        .thurm()
        .args(["share", "revoke", "--all"])
        .output()
        .unwrap();
    assert!(revoke_all.status.success());

    let empty_list = env
        .thurm()
        .args(["share", "list", "--json"])
        .output()
        .unwrap();
    let empty: Vec<ShareInfo> = serde_json::from_slice(&empty_list.stdout).unwrap();
    assert!(empty.is_empty());
}

#[test]
fn share_revoke_accepts_hyphen_prefixed_share_ids_end_to_end() {
    static SEQ: AtomicU64 = AtomicU64::new(0);

    for hyphen_id in ["-voS2St0WWmCPP_gN45hww", "-hAbCdEf0123456789_-ab"] {
        let dir = std::env::temp_dir().join(format!(
            "thurm-cli-share-hyphen-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("d.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reqs = Vec::new();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
                let result = match env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: std::process::id(),
                        restored: false,
                        build: thurm_proto::BUILD.into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                    req => {
                        reqs.push(req);
                        Ok(Response::Ok)
                    }
                };
                codec::write_message(&mut stream, &ServerMessage::Response { id: env.id, result })
                    .unwrap();
            }
            reqs
        });

        let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
            .env("THURM_SOCKET", &socket)
            .args(["share", "revoke", hyphen_id, "--json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "revoke {hyphen_id} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(parsed["revoked"], hyphen_id);
        assert_eq!(parsed["all"], false);

        let reqs = srv.join().unwrap();
        assert!(
            matches!(
                reqs.as_slice(),
                [Request::RevokeShare { share_id: Some(id) }] if id == hyphen_id
            ),
            "unexpected requests: {reqs:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Short hyphen-prefixed invalid share ID `-v` must reach share_id validation rather than
    // failing in clap as an unexpected `-v` flag.
    let dir = std::env::temp_dir().join(format!(
        "thurm-cli-share-hyphen-bad-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("d.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let srv = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
            let result = match env.request {
                Request::Hello { .. } => Ok(Response::Hello {
                    version: PROTOCOL_VERSION,
                    daemon_pid: std::process::id(),
                    restored: false,
                    build: thurm_proto::BUILD.into(),
                    capabilities: thurm_proto::CAPABILITIES
                        .iter()
                        .map(|c| (*c).to_owned())
                        .collect(),
                }),
                _ => Ok(Response::Ok),
            };
            codec::write_message(&mut stream, &ServerMessage::Response { id: env.id, result })
                .unwrap();
        }
    });
    let bad = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_SOCKET", &socket)
        .args(["share", "revoke", "-v"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("invalid share id"), "{stderr}");
    let _ = srv.join();
    let _ = std::fs::remove_dir_all(&dir);
}
