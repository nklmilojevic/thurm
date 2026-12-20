//! End-to-end security & functional regression suite for ephemeral sharing (`CAP_SHARE`) and
//! live peer presence (`CAP_PRESENCE`) against the real `thurmd` daemon.

#![allow(clippy::disallowed_methods)] // a test process of its own: `thurmd`'s SPAWN_LOCK is not reachable

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, unbounded};
use thurm_client::{Client, ConnectOptions};
use thurm_proto::layout::{
    FloatingPluginBlock, Layout, LayoutNode, TabLayout, WallOrigin, WindowLayout, Workspace,
};
use thurm_proto::tailnet::{IngressPreamble, write_ingress, write_ingress_with_share};
use thurm_proto::*;

struct Env {
    dir: PathBuf,
    socket: PathBuf,
}

impl Env {
    fn new(name: &str) -> Self {
        Self::with_config(name, "")
    }

    fn with_config(name: &str, extra_toml: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("thurm-share-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        std::fs::write(
            dir.join("config/config.toml"),
            format!(
                "[terminal]\nshell = [\"/bin/sh\"]\n[session]\nsnapshot_interval_secs = 1\n{extra_toml}"
            ),
        )
        .unwrap();
        let socket = dir.join("d.sock");
        Self { dir, socket }
    }

    fn start(&self) -> DaemonGuard {
        self.start_with_env(&[])
    }

    fn start_with_env(&self, extra_env: &[(&str, &Path)]) -> DaemonGuard {
        let home = self.dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_thurmd"));
        cmd.args(["--foreground", "--socket"])
            .arg(&self.socket)
            .env("HOME", &home)
            .env("THURM_CONFIG_DIR", self.dir.join("config"))
            .env("THURM_STATE_DIR", self.dir.join("state"))
            .env("SHELL", "/bin/sh")
            .env("PS1", "$ ")
            .env("THURM_TRUST_UI_CLIENTS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("spawn thurmd");
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&self.socket).is_err() {
            assert!(Instant::now() < deadline, "thurmd did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        DaemonGuard { child }
    }

    fn connect_local(&self, ui: bool) -> (Arc<Client>, Receiver<Event>) {
        let (tx, rx) = unbounded();
        let c = Client::connect_with(
            ConnectOptions {
                socket: self.socket.clone(),
                spawn_daemon: None,
                client_name: "share-e2e-local",
                ui,
            },
            &[thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT],
            move |ev| {
                let _ = tx.send(ev);
            },
            || {},
        )
        .expect("connect local");
        (c, rx)
    }

    fn connect_tailnet_raw(&self, principal: &Principal, share_id: Option<&str>) -> RawClient {
        let mut stream = UnixStream::connect(&self.socket).expect("connect socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        if let Some(id) = share_id {
            let preamble = IngressPreamble {
                principal: principal.clone(),
                share_id: Some(id.to_owned()),
            };
            write_ingress_with_share(&mut stream, &preamble).unwrap();
        } else {
            write_ingress(&mut stream, principal).unwrap();
        }
        RawClient { stream, next_id: 1 }
    }

    fn connect_share_raw(&self, share_id: &str, name: &str) -> RawClient {
        let p = Principal {
            kind: PrincipalKind::Tailscale,
            display: name.into(),
            user_id: Some(88),
            node: Some("guest-browser".into()),
            via: Some("node".into()),
            ..Default::default()
        };
        self.connect_tailnet_raw(&p, Some(share_id))
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct DaemonGuard {
    child: Child,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct RawClient {
    stream: UnixStream,
    next_id: u64,
}

impl RawClient {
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
                .expect("daemon closed connection unexpectedly");
            match codec::decode::<ServerMessage>(&frame).expect("decode ServerMessage") {
                ServerMessage::Response { id: got, result } if got == id => {
                    return (result, events);
                }
                ServerMessage::Response { .. } => {}
                ServerMessage::Event(ev) => events.push(ev),
            }
        }
    }

    fn hello(&mut self, ui: bool, capabilities: &[&str]) -> Response {
        let (res, _) = self.send_req(Request::Hello {
            client: "guest".into(),
            version: PROTOCOL_VERSION,
            ui,
            capabilities: capabilities.iter().map(|s| (*s).to_owned()).collect(),
        });
        res.expect("Hello failed")
    }

    fn try_read_msg(&mut self, timeout: Duration) -> Option<ServerMessage> {
        self.stream.set_read_timeout(Some(timeout)).unwrap();
        let res = match codec::read_frame(&mut self.stream) {
            Ok(Some(frame)) => Some(codec::decode::<ServerMessage>(&frame).unwrap()),
            Ok(None) => None,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                None
            }
            Err(_) => None,
        };
        self.stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        res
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
                    assert!(Instant::now() < deadline, "socket did not close in time");
                }
                Err(_) => return events,
            }
        }
    }
}

fn create_cat_pane(c: &Client, dir: &Path) -> PaneId {
    let Response::PaneCreated { pane } = c
        .request(Request::CreatePane(CreatePane {
            command: Some(vec!["/bin/cat".into()]),
            cwd: Some(dir.display().to_string()),
            size: PaneSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            ..Default::default()
        }))
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    pane
}

fn make_tab(pane: PaneId) -> TabLayout {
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

fn wait_for_event<F>(rx: &Receiver<Event>, timeout: Duration, mut pred: F) -> Event
where
    F: FnMut(&Event) -> bool,
{
    let deadline = Instant::now() + timeout;
    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
        if rem.is_zero() {
            break;
        }
        if let Ok(ev) = rx.recv_timeout(rem)
            && pred(&ev)
        {
            return ev;
        }
    }
    panic!("timed out waiting for expected event");
}

#[test]
fn token_hashing_creation_validation_and_auth_failure_closes_socket() {
    let env = Env::new("tok-hash");
    let _daemon = env.start();
    let (local, _) = env.connect_local(true);

    let pane = create_cat_pane(&local, &env.dir);
    let dead_pane = create_cat_pane(&local, &env.dir);
    local
        .request(Request::ClosePane { pane: dead_pane })
        .unwrap();
    let quarantined_pane = create_cat_pane(&local, &env.dir);
    local
        .request(Request::ClosePaneUndoable {
            pane: quarantined_pane,
            undoable_for_secs: 60,
        })
        .unwrap();

    // Validation rejections: dead, quarantined, nonexistent, bad TTL, bad label, bad/remote workspace.
    assert!(
        local
            .request(Request::CreateShare {
                scope: ShareScope::Pane(dead_pane),
                mode: ShareMode::ReadOnly,
                ttl_secs: 60,
                label: None,
            })
            .is_err()
    );
    assert!(
        local
            .request(Request::CreateShare {
                scope: ShareScope::Pane(quarantined_pane),
                mode: ShareMode::ReadOnly,
                ttl_secs: 60,
                label: None,
            })
            .is_err()
    );
    assert!(
        local
            .request(Request::CreateShare {
                scope: ShareScope::Pane(99_999),
                mode: ShareMode::ReadOnly,
                ttl_secs: 60,
                label: None,
            })
            .is_err()
    );
    for bad_ttl in [0, 9, 86_401] {
        assert!(
            local
                .request(Request::CreateShare {
                    scope: ShareScope::Pane(pane),
                    mode: ShareMode::ReadOnly,
                    ttl_secs: bad_ttl,
                    label: None,
                })
                .is_err()
        );
    }
    assert!(
        local
            .request(Request::CreateShare {
                scope: ShareScope::Pane(pane),
                mode: ShareMode::ReadOnly,
                ttl_secs: 60,
                label: Some("bad\x1b[31m".into()),
            })
            .is_err()
    );

    // Remote / unknown workspace rejected.
    let layout = Layout {
        windows: vec![WindowLayout {
            frame: None,
            tabs: vec![make_tab(pane)],
            selected_tab: 0,
            fullscreen: false,
            workspace: 1,
        }],
        workspaces: vec![
            Workspace {
                id: 1,
                name: "local".into(),
                ..Default::default()
            },
            Workspace {
                id: 2,
                name: "remote".into(),
                host: Some("devbox".into()),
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
    assert!(
        local
            .request(Request::CreateShare {
                scope: ShareScope::Workspace(2),
                mode: ShareMode::ReadOnly,
                ttl_secs: 60,
                label: None,
            })
            .is_err()
    );
    assert!(
        local
            .request(Request::CreateShare {
                scope: ShareScope::Workspace(999),
                mode: ShareMode::ReadOnly,
                ttl_secs: 60,
                label: None,
            })
            .is_err()
    );

    // Valid share returns secret once; ListShares never contains secret.
    let Response::ShareCreated { share, secret } = local
        .request(Request::CreateShare {
            scope: ShareScope::Pane(pane),
            mode: ShareMode::ReadOnly,
            ttl_secs: 120,
            label: Some("pair".into()),
        })
        .unwrap()
    else {
        panic!("expected ShareCreated");
    };
    assert_eq!(share.id.len(), SHARE_ID_LEN);
    assert_eq!(secret.len(), SHARE_SECRET_LEN);

    let Response::Shares(list) = local.request(Request::ListShares).unwrap() else {
        panic!("expected Shares");
    };
    assert_eq!(list.len(), 1);
    let listed_json = serde_json::to_string(&list).unwrap();
    assert!(!listed_json.contains(&secret));

    // Non-local tailnet caller cannot create/list/revoke shares.
    let mut tailnet_peer = env.connect_tailnet_raw(
        &Principal {
            kind: PrincipalKind::Tailscale,
            display: "member@ts".into(),
            via: Some("node".into()),
            ..Default::default()
        },
        None,
    );
    tailnet_peer.hello(false, &[CAP_SHARE]);
    assert!(
        tailnet_peer
            .send_req(Request::CreateShare {
                scope: ShareScope::Pane(pane),
                mode: ShareMode::ReadOnly,
                ttl_secs: 60,
                label: None,
            })
            .0
            .is_err()
    );
    assert!(tailnet_peer.send_req(Request::ListShares).0.is_err());
    assert!(
        tailnet_peer
            .send_req(Request::RevokeShare { share_id: None })
            .0
            .is_err()
    );

    // Auth failures: wrong secret, wrong share_id, empty secret, malformed ID -> identical error
    // AND immediate socket close.
    let b_id = "B".repeat(22);
    let c_id = "C".repeat(22);
    for (ingress_id, req_id, req_secret) in [
        (share.id.as_str(), share.id.as_str(), "A".repeat(43)),
        (share.id.as_str(), b_id.as_str(), secret.clone()),
        (c_id.as_str(), c_id.as_str(), secret.clone()),
        (share.id.as_str(), share.id.as_str(), String::new()),
        (share.id.as_str(), "bad-id!", secret.clone()),
    ] {
        let mut guest = env.connect_share_raw(ingress_id, "bad-guest");
        guest.hello(false, &[CAP_SHARE]);
        let (res, _) = guest.send_req(Request::AuthenticateShare {
            share_id: req_id.to_owned(),
            secret: req_secret,
        });
        assert_eq!(res.unwrap_err(), "invalid or expired share token");
        let _ = guest.wait_closed();
    }
}

#[test]
fn pre_auth_gate_hello_sanitization_and_ports_ui_isolation() {
    let env = Env::new("preauth-hello");
    let _daemon = env.start();
    let (local, _) = env.connect_local(false);
    let pane = create_cat_pane(&local, &env.dir);

    let Response::ShareCreated { share, secret } = local
        .request(Request::CreateShare {
            scope: ShareScope::Pane(pane),
            mode: ShareMode::ReadOnly,
            ttl_secs: 120,
            label: None,
        })
        .unwrap()
    else {
        panic!("expected ShareCreated");
    };

    // Spoofed `kind: Peer` + `uid: 0` + `is_owner: true` in ingress preamble with `share_id`
    // MUST still be sanitized to `Tailscale`, `uid: None`, `share_pending: true`.
    let spoof = Principal {
        kind: PrincipalKind::Peer,
        uid: Some(0),
        display: "spoof".into(),
        via: Some("node".into()),
        ..Default::default()
    };
    let mut guest = env.connect_tailnet_raw(&spoof, Some(&share.id));
    guest.hello(
        true,
        &[
            CAP_MOBILE,
            CAP_PASSIVE_UI,
            CAP_EXT_UI,
            CAP_CLIP_QUERY,
            CAP_ACTIVE_SIZE,
            CAP_PORT_EVENTS,
            CAP_TODO,
            CAP_AGENT_POLICY,
            CAP_UI_LAYOUT,
            CAP_HOST_BOOK_SYNC,
            CAP_SHARE,
            CAP_PRESENCE,
        ],
    );

    // Pre-auth: ONLY Hello, AuthenticateShare, and Ping succeed; everything else fails closed.
    assert!(matches!(guest.send_req(Request::Ping).0, Ok(Response::Ok)));

    for req in [
        Request::Whoami,
        Request::ListPanes,
        Request::GetLayout,
        Request::PaneInfo { pane },
        Request::Capture {
            pane,
            opts: CaptureOpts::default(),
        },
        Request::Subscribe { pane },
    ] {
        assert_eq!(
            guest.send_req(req).0.unwrap_err(),
            "share authentication required"
        );
    }

    // Complete authentication.
    let (auth_res, _) = guest.send_req(Request::AuthenticateShare {
        share_id: share.id.clone(),
        secret,
    });
    assert!(matches!(auth_res, Ok(Response::ShareSession(_))));

    // Post-auth: Whoami reflects Tailscale with uid=None (spoofed Peer/uid=0 was stripped).
    let (whoami_res, _) = guest.send_req(Request::Whoami);
    let Ok(Response::Whoami(p)) = whoami_res else {
        panic!("expected Whoami");
    };
    assert_eq!(p.kind, PrincipalKind::Tailscale);
    assert_eq!(p.uid, None);

    // Guest claiming `ui: true` and `CAP_UI_LAYOUT` is NOT counted as a UI window.
    let err = local.request(Request::CheckUi).unwrap_err().to_string();
    assert!(err.contains("no Thurm window"), "{err}");

    // Broadcast a Todo change & a local UI command -> guest never receives them.
    local
        .request(Request::TodoSet {
            list: TodoListKey::Named("secret-todo".into()),
            groups: vec![TodoGroup {
                title: "Secret".into(),
                progress: None,
                items: vec![TodoItem {
                    id: 1,
                    text: "Private".into(),
                    status: TodoStatus::Pending,
                }],
            }],
            next_id: None,
        })
        .unwrap();
    assert!(guest.try_read_msg(Duration::from_millis(120)).is_none());
}

#[test]
fn revoke_share_disconnects_clients_and_syncs_tailnet_helper() {
    // Configure tailscale.serve_socket = true so thurmd spawns the helper on startup.
    let cfg_env = Env::with_config(
        "revoke-tailnet-cfg",
        "[tailscale]\nserve_socket = true\n",
    );
    let log_path = cfg_env.dir.join("helper-cmds.jsonl");
    let script_path = cfg_env.dir.join("stub-tailnet.sh");
    std::fs::write(
        &script_path,
        format!(
            "#!/bin/sh\n\
             while IFS= read -r line <&3; do\n\
               printf '%s\\n' \"$line\" >> \"{}\"\n\
               id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n\
               if [ -n \"$id\" ]; then\n\
                 printf '{{\"id\":%s,\"status\":{{\"state\":\"running\",\"hostname\":\"mac\"}},\"build\":\"test\"}}\\n' \"$id\" >&3\n\
               fi\n\
             done\n",
            log_path.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let _daemon = cfg_env.start_with_env(&[("THURM_TAILNET", &script_path)]);
    let (local, local_rx) = cfg_env.connect_local(true);
    let pane = create_cat_pane(&local, &cfg_env.dir);

    let Response::ShareCreated { share, secret } = local
        .request(Request::CreateShare {
            scope: ShareScope::Pane(pane),
            mode: ShareMode::ReadOnly,
            ttl_secs: 120,
            label: None,
        })
        .unwrap()
    else {
        panic!("expected ShareCreated");
    };

    let mut guest = cfg_env.connect_share_raw(&share.id, "guest-1");
    guest.hello(false, &[CAP_SHARE]);
    assert!(
        guest
            .send_req(Request::AuthenticateShare {
                share_id: share.id.clone(),
                secret: secret.clone(),
            })
            .0
            .is_ok()
    );

    // RevokeShare immediately sends ShareRevoked and disconnects active guest socket.
    local
        .request(Request::RevokeShare {
            share_id: Some(share.id.clone()),
        })
        .unwrap();
    let guest_events = guest.wait_closed();
    assert!(
        guest_events
            .iter()
            .any(|ev| matches!(ev, Event::ShareRevoked { share_id, .. } if share_id == &share.id)),
        "expected ShareRevoked before EOF, got {guest_events:?}"
    );
    wait_for_event(&local_rx, Duration::from_secs(2), |ev| {
        matches!(ev, Event::ShareRevoked { share_id, .. } if share_id == &share.id)
    });

    // Reconnect after revocation fails.
    let mut guest2 = cfg_env.connect_share_raw(&share.id, "guest-2");
    guest2.hello(false, &[CAP_SHARE]);
    assert_eq!(
        guest2
            .send_req(Request::AuthenticateShare {
                share_id: share.id.clone(),
                secret,
            })
            .0
            .unwrap_err(),
        "invalid or expired share token"
    );
    let _ = guest2.wait_closed();

    // Verify helper received both `"shares":[<id>]` on create and `"shares":[]` on revoke.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_create = false;
    let mut saw_revoke = false;
    while Instant::now() < deadline && (!saw_create || !saw_revoke) {
        if let Ok(f) = std::fs::File::open(&log_path) {
            for line in BufReader::new(f).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line)
                    && v.get("cmd").and_then(|c| c.as_str()) == Some("shares")
                    && let Some(arr) = v.get("shares").and_then(|s| s.as_array())
                {
                    if arr.iter().any(|x| x.as_str() == Some(share.id.as_str())) {
                        saw_create = true;
                    }
                    if arr.is_empty() && saw_create {
                        saw_revoke = true;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_create, "helper did not receive create shares cmd");
    assert!(saw_revoke, "helper did not receive empty shares cmd after revoke");
}

#[test]
fn pane_scope_isolation_and_oracle_prevention() {
    let env = Env::new("pane-oracle");
    let _daemon = env.start();
    let (local, _) = env.connect_local(true);
    let pane_a = create_cat_pane(&local, &env.dir);
    let pane_b = create_cat_pane(&local, &env.dir);
    let nonexistent: PaneId = 99_999;

    let Response::ShareCreated { share, secret } = local
        .request(Request::CreateShare {
            scope: ShareScope::Pane(pane_a),
            mode: ShareMode::Interactive,
            ttl_secs: 120,
            label: None,
        })
        .unwrap()
    else {
        panic!("expected ShareCreated");
    };

    let mut guest = env.connect_share_raw(&share.id, "guest-a");
    guest.hello(false, &[CAP_SHARE, CAP_PRESENCE, CAP_PANE_TITLES]);
    guest
        .send_req(Request::AuthenticateShare {
            share_id: share.id.clone(),
            secret: secret.clone(),
        })
        .0
        .unwrap();

    // ListPanes returns ONLY pane_a.
    let (list_res, _) = guest.send_req(Request::ListPanes);
    let Ok(Response::PanesWithTitles(panes)) = list_res else {
        panic!("expected PanesWithTitles");
    };
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0].info.id, pane_a);

    // A second guest negotiating CAP_PANE_UID through the real share Hello receives
    // Response::PanesWithIdentity scoped strictly to pane_a with a valid UID.
    let mut guest_uid = env.connect_share_raw(&share.id, "guest-uid");
    guest_uid.hello(false, &[CAP_SHARE, CAP_PRESENCE, thurm_proto::CAP_PANE_UID]);
    guest_uid
        .send_req(Request::AuthenticateShare {
            share_id: share.id.clone(),
            secret,
        })
        .0
        .unwrap();
    let (uid_list_res, _) = guest_uid.send_req(Request::ListPanes);
    let Ok(Response::PanesWithIdentity(uid_panes)) = uid_list_res else {
        panic!("expected PanesWithIdentity for CAP_PANE_UID share guest, got {uid_list_res:?}");
    };
    assert_eq!(uid_panes.len(), 1);
    assert_eq!(uid_panes[0].info.id, pane_a);
    assert!(
        thurm_proto::is_valid_pane_uid(&uid_panes[0].uid),
        "scoped share guest identity list must include a valid pane UID"
    );

    // GetLayout / GetLayoutVersioned returns synthesized layout containing ONLY pane_a.
    let (layout_res, _) = guest.send_req(Request::GetLayout);
    let Ok(Response::Layout(Some(layout_json))) = layout_res else {
        panic!("expected Layout");
    };
    let parsed: Layout = serde_json::from_str(&layout_json).unwrap();
    assert_eq!(parsed.panes(), vec![pane_a]);

    // Existing pane_b AND non-existent 99_999 MUST produce identical `Err("not allowed for this share")`.
    for target in [pane_b, nonexistent] {
        let requests = vec![
            Request::Subscribe { pane: target },
            Request::SubscribeSince {
                pane: target,
                since_seq: 1,
            },
            Request::Unsubscribe { pane: target },
            Request::PaneInfo { pane: target },
            Request::PaneModes { pane: target },
            Request::Capture {
                pane: target,
                opts: CaptureOpts::default(),
            },
            Request::CopySelection { pane: target },
            Request::Selection {
                pane: target,
                op: SelectionOp::Clear,
            },
            Request::Search {
                pane: target,
                query: Some("x".into()),
                direction: SearchDirection::Backward,
            },
            Request::GitDiff { pane: target },
            Request::GitDiffScoped {
                pane: target,
                scope: GitDiffScope::Working,
            },
            Request::GitCommits {
                pane: target,
                limit: Some(5),
            },
            Request::SubscribeAgent {
                pane: target,
                limit: Some(10),
            },
            Request::SubscribeAgentV2 {
                pane: target,
                limit: Some(10),
            },
            Request::UnsubscribeAgent { pane: target },
            Request::AgentStreamPage {
                pane: target,
                before_seq: None,
                limit: Some(5),
            },
            Request::AgentStreamPageV2 {
                pane: target,
                before_seq: None,
                limit: Some(5),
            },
            Request::ReadAgentMedia {
                pane: target,
                id: "0".repeat(64),
                offset: 0,
                max_bytes: 1024,
            },
            Request::GetPendingPrompt { pane: target },
            Request::GetPendingPromptV2 { pane: target },
            Request::UpdatePresence {
                pane: target,
                col: Some(1),
                row: Some(1),
            },
            Request::Input {
                pane: target,
                data: b"x\n".to_vec(),
            },
            Request::Paste {
                pane: target,
                text: "x".into(),
            },
            Request::Key {
                pane: target,
                key: KeyEvent {
                    key: Key::Named(NamedKey::Enter),
                    mods: 0,
                    action: KeyAction::Press,
                    text: String::new(),
                    shifted: None,
                    base_layout: None,
                },
            },
            Request::Resize {
                pane: target,
                size: PaneSize::default(),
            },
            Request::ClearScrollback { pane: target },
            Request::Reset { pane: target },
        ];
        for req in requests {
            let err = guest.send_req(req).0.unwrap_err();
            assert_eq!(err, "not allowed for this share", "target={target}");
        }
    }

    // Outbound events for pane_b (Bell/Close/etc.) never reach guest_a.
    local
        .request(Request::Input {
            pane: pane_b,
            data: b"\x07hello-b\n".to_vec(),
        })
        .unwrap();
    local
        .request(Request::ClosePane { pane: pane_b })
        .unwrap();
    while let Some(msg) = guest.try_read_msg(Duration::from_millis(120)) {
        if let ServerMessage::Event(ev) = msg {
            let ev_json = serde_json::to_string(&ev).unwrap();
            assert!(
                !ev_json.contains(&format!("\"pane\":{pane_b}")),
                "leaked pane_b event to guest_a: {ev:?}"
            );
        }
    }
}

#[test]
fn workspace_scope_filtering_and_dynamic_layout_drift() {
    let env = Env::new("ws-drift");
    let _daemon = env.start();
    let (local, _) = env.connect_local(true);

    let p_w1_a = create_cat_pane(&local, &env.dir);
    let p_w1_b = create_cat_pane(&local, &env.dir);
    let p_w2 = create_cat_pane(&local, &env.dir);
    let p_quick = create_cat_pane(&local, &env.dir);

    // Rich layout containing W1 (with remote leaf, floating remote, handoff, frame, out-of-scope wall),
    // W2, remote W3, and Quick terminal.
    let mut tab_w1 = TabLayout {
        title: Some("w1".into()),
        root: LayoutNode::Split {
            dir: SplitDir::Right,
            ratio: 0.5,
            first: Box::new(LayoutNode::local(p_w1_a)),
            second: Box::new(LayoutNode::Split {
                dir: SplitDir::Down,
                ratio: 0.5,
                first: Box::new(LayoutNode::local(p_w1_b)),
                second: Box::new(LayoutNode::Split {
                    dir: SplitDir::Right,
                    ratio: 0.5,
                    first: Box::new(LayoutNode::Pane {
                        id: 777,
                        host: Some("remote-box".into()),
                    }),
                    second: Box::new(LayoutNode::PluginBlock {
                        id: "blk-tiled".into(),
                        plugin: "secret-plugin".into(),
                        kind: "panel".into(),
                        title: "Secret Block".into(),
                        icon: None,
                        host: None,
                        pane: Some(p_w1_a),
                    }),
                }),
            }),
        },
        focused: p_w1_a,
        zoomed: None,
        handoff: Some("secret/handoff-branch".into()),
        wall: Some(vec![WallOrigin {
            index: 0,
            after: None,
            tab: make_tab(p_w2),
        }]),
        floating: vec![FloatingPane {
            id: 888,
            host: Some("remote-box".into()),
            frame: [0.1, 0.1, 0.5, 0.5],
            zoomed: false,
            cells: None,
            minimized: false,
            chip: None,
        }],
        floating_hidden: false,
        pinned: false,
        muted: false,
        unread: false,
        floating_browsers: vec![],
        focused_browser: None,
        zoomed_browser: None,
        floating_plugin_blocks: vec![FloatingPluginBlock {
            id: "blk-secret".into(),
            plugin: "secret-plugin".into(),
            kind: "card".into(),
            title: "Secret Floating Block".into(),
            icon: None,
            host: None,
            pane: Some(p_w1_a),
            frame: [0.2, 0.2, 0.4, 0.4],
            zoomed: false,
            minimized: false,
            chip: None,
        }],
        focused_plugin_block: Some("blk-secret".into()),
        zoomed_plugin_block: Some("blk-tiled".into()),
        floating_order: Vec::new(),
        focused_plugin_block_host: None,
        zoomed_plugin_block_host: None,
    };

    let layout = Layout {
        windows: vec![
            WindowLayout {
                frame: Some([10.0, 20.0, 800.0, 600.0]),
                tabs: vec![tab_w1.clone()],
                selected_tab: 0,
                fullscreen: false,
                workspace: 1,
            },
            WindowLayout {
                frame: Some([50.0, 50.0, 400.0, 400.0]),
                tabs: vec![make_tab(p_w2)],
                selected_tab: 0,
                fullscreen: false,
                workspace: 2,
            },
        ],
        workspaces: vec![
            Workspace {
                id: 1,
                name: "Primary".into(),
                ..Default::default()
            },
            Workspace {
                id: 2,
                name: "SecretWS".into(),
                ..Default::default()
            },
            Workspace {
                id: 3,
                name: "RemoteWS".into(),
                host: Some("remote-box".into()),
                ..Default::default()
            },
        ],
        quick: Some(make_tab(p_quick)),
    };
    local
        .request(Request::SetLayout {
            json: serde_json::to_string(&layout).unwrap(),
        })
        .unwrap();

    let Response::ShareCreated { share, secret } = local
        .request(Request::CreateShare {
            scope: ShareScope::Workspace(1),
            mode: ShareMode::ReadOnly,
            ttl_secs: 120,
            label: None,
        })
        .unwrap()
    else {
        panic!("expected ShareCreated");
    };

    let mut guest = env.connect_share_raw(&share.id, "ws-guest");
    guest.hello(false, &[CAP_SHARE, CAP_PRESENCE]);
    guest
        .send_req(Request::AuthenticateShare {
            share_id: share.id.clone(),
            secret,
        })
        .0
        .unwrap();

    // ListPanes contains ONLY p_w1_a and p_w1_b.
    let (list_res, _) = guest.send_req(Request::ListPanes);
    let Ok(Response::Panes(panes)) = list_res else {
        panic!("expected Panes");
    };
    let mut ids: Vec<PaneId> = panes.into_iter().map(|p| p.id).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![p_w1_a, p_w1_b]);

    // GetLayoutVersioned strips W2, W3, quick, remote leaves, remote floating, handoff, frame, wall.
    let (ver_res, _) = guest.send_req(Request::GetLayoutVersioned);
    let Ok(Response::LayoutVersioned {
        json: Some(filtered_json),
        rev,
    }) = ver_res
    else {
        panic!("expected LayoutVersioned");
    };
    let filtered: Layout = serde_json::from_str(&filtered_json).unwrap();
    assert_eq!(filtered.windows.len(), 1);
    assert_eq!(filtered.windows[0].frame, None);
    assert_eq!(filtered.workspaces.len(), 1);
    assert_eq!(filtered.workspaces[0].id, 1);
    assert!(filtered.quick.is_none());
    let mut filtered_panes = filtered.panes();
    filtered_panes.sort_unstable();
    assert_eq!(filtered_panes, vec![p_w1_a, p_w1_b]);
    let t = &filtered.windows[0].tabs[0];
    assert!(t.handoff.is_none());
    assert!(t.floating.is_empty());
    assert!(t.floating_plugin_blocks.is_empty());
    assert!(t.focused_plugin_block.is_none());
    assert!(t.zoomed_plugin_block.is_none());
    assert!(t.wall.is_none());
    assert!(!filtered_json.contains("remote-box"));
    assert!(!filtered_json.contains("SecretWS"));
    assert!(!filtered_json.contains("blk-tiled"));
    assert!(!filtered_json.contains("blk-secret"));
    assert!(!filtered_json.contains("secret-plugin"));

    // Subscribe to both panes and set presence on p_w1_b.
    assert!(guest.send_req(Request::Subscribe { pane: p_w1_a }).0.is_ok());
    assert!(guest.send_req(Request::Subscribe { pane: p_w1_b }).0.is_ok());
    assert!(
        guest
            .send_req(Request::UpdatePresence {
                pane: p_w1_b,
                col: Some(2),
                row: Some(1),
            })
            .0
            .is_ok()
    );

    // Edit ONLY W2 -> guest in W1 must NOT receive LayoutChanged.
    let mut edit_w2 = layout.clone();
    edit_w2.windows[1].fullscreen = true;
    local
        .request(Request::SetLayoutIfMatch {
            json: serde_json::to_string(&edit_w2).unwrap(),
            expected_rev: rev,
        })
        .unwrap();
    while let Some(msg) = guest.try_read_msg(Duration::from_millis(120)) {
        if let ServerMessage::Event(Event::LayoutChanged) = msg {
            panic!("unexpected LayoutChanged for edit in W2");
        }
    }

    // Move p_w1_b out of W1 into W2!
    let mut moved = edit_w2;
    tab_w1.root = LayoutNode::local(p_w1_a);
    tab_w1.handoff = None;
    tab_w1.wall = None;
    tab_w1.floating.clear();
    moved.windows[0].tabs = vec![tab_w1];
    moved.windows[1].tabs.push(make_tab(p_w1_b));
    let Response::LayoutUpdate { applied: true, .. } = local
        .request(Request::SetLayoutIfMatch {
            json: serde_json::to_string(&moved).unwrap(),
            expected_rev: rev + 1,
        })
        .unwrap()
    else {
        panic!("expected SetLayoutIfMatch applied");
    };

    // Guest must receive PaneClosed{p_w1_b} + LayoutChanged, and lose access + output to p_w1_b.
    let mut saw_closed = false;
    let mut saw_layout = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && (!saw_closed || !saw_layout) {
        if let Some(ServerMessage::Event(ev)) = guest.try_read_msg(Duration::from_millis(200)) {
            match ev {
                Event::PaneClosed { pane } if pane == p_w1_b => saw_closed = true,
                Event::LayoutChanged => saw_layout = true,
                _ => {}
            }
        }
    }
    assert!(saw_closed, "missing PaneClosed for departed pane");
    assert!(saw_layout, "missing LayoutChanged for W1 edit");

    assert_eq!(
        guest
            .send_req(Request::Capture {
                pane: p_w1_b,
                opts: CaptureOpts::default(),
            })
            .0
            .unwrap_err(),
        "not allowed for this share"
    );
    local
        .request(Request::Input {
            pane: p_w1_b,
            data: b"after-move-secret\n".to_vec(),
        })
        .unwrap();
    while let Some(msg) = guest.try_read_msg(Duration::from_millis(120)) {
        if let ServerMessage::Event(Event::Output { pane, .. }) = msg {
            assert_ne!(pane, p_w1_b, "leaked output from departed pane");
        }
    }
}

#[test]
fn read_only_and_privileged_rpc_prohibition() {
    let env = Env::new("ro-priv");
    let _daemon = env.start();
    let (local, _) = env.connect_local(true);
    let pane = create_cat_pane(&local, &env.dir);

    let Response::ShareCreated {
        share: ro_share,
        secret: ro_secret,
    } = local
        .request(Request::CreateShare {
            scope: ShareScope::Pane(pane),
            mode: ShareMode::ReadOnly,
            ttl_secs: 120,
            label: None,
        })
        .unwrap()
    else {
        panic!("expected ShareCreated");
    };
    let Response::ShareCreated {
        share: rw_share,
        secret: rw_secret,
    } = local
        .request(Request::CreateShare {
            scope: ShareScope::Pane(pane),
            mode: ShareMode::Interactive,
            ttl_secs: 120,
            label: None,
        })
        .unwrap()
    else {
        panic!("expected ShareCreated");
    };

    let mut ro = env.connect_share_raw(&ro_share.id, "ro-guest");
    ro.hello(false, &[CAP_SHARE]);
    ro.send_req(Request::AuthenticateShare {
        share_id: ro_share.id.clone(),
        secret: ro_secret,
    })
    .0
    .unwrap();

    // Read-only allows observation.
    assert!(ro.send_req(Request::Subscribe { pane }).0.is_ok());
    assert!(
        ro.send_req(Request::Capture {
            pane,
            opts: CaptureOpts::default(),
        })
        .0
        .is_ok()
    );
    assert!(ro.send_req(Request::CopySelection { pane }).0.is_ok());

    // Read-only blocks ALL PTY / terminal / agent mutating requests server-side.
    for req in [
        Request::Input {
            pane,
            data: b"bad\n".to_vec(),
        },
        Request::Paste {
            pane,
            text: "bad".into(),
        },
        Request::Key {
            pane,
            key: KeyEvent {
                key: Key::Named(NamedKey::Enter),
                mods: 0,
                action: KeyAction::Press,
                text: String::new(),
                shifted: None,
                base_layout: None,
            },
        },
        Request::Mouse {
            pane,
            event: MouseEvent {
                kind: MouseKind::Press,
                button: MouseButton::Left,
                col: 0,
                row: 0,
                right_half: false,
                mods: 0,
                clicks: 1,
                x: 0,
                y: 0,
            },
        },
        Request::Wheel {
            pane,
            lines: 1,
            col: 0,
            row: 0,
            mods: 0,
        },
        Request::Focus {
            pane,
            focused: true,
        },
        Request::Resize {
            pane,
            size: PaneSize::default(),
        },
        Request::Selection {
            pane,
            op: SelectionOp::Clear,
        },
        Request::Search {
            pane,
            query: Some("x".into()),
            direction: SearchDirection::Backward,
        },
        Request::AnswerPermission {
            pane,
            prompt: 1,
            allow: true,
        },
        Request::AnswerPermissionWith {
            pane,
            prompt: 1,
            action: PermissionAction::AllowOnce,
        },
        Request::InterruptAgent { pane },
        Request::AgentPrompt {
            pane,
            text: "hi".into(),
            wait: false,
            timeout_ms: 1000,
        },
        Request::ClearScrollback { pane },
        Request::ClearScreen { pane },
        Request::Reset { pane },
    ] {
        assert_eq!(ro.send_req(req).0.unwrap_err(), "share is read-only");
    }

    // Privileged RPCs are blocked for BOTH read-only and interactive shares.
    let mut rw = env.connect_share_raw(&rw_share.id, "rw-guest");
    rw.hello(false, &[CAP_SHARE]);
    rw.send_req(Request::AuthenticateShare {
        share_id: rw_share.id.clone(),
        secret: rw_secret,
    })
    .0
    .unwrap();

    for guest in [&mut ro, &mut rw] {
        for req in [
            Request::SetLayout {
                json: "{}".into(),
            },
            Request::SetLayoutIfMatch {
                json: "{}".into(),
                expected_rev: 0,
            },
            Request::CreatePane(CreatePane::default()),
            Request::CreatePaneIdempotent {
                pane: CreatePane::default(),
                idempotency_key: Some("k1".into()),
            },
            Request::ClosePane { pane },
            Request::ClosePaneUndoable {
                pane,
                undoable_for_secs: 10,
            },
            Request::UndoClose,
            Request::RunCommand {
                name: "x".into(),
                pane: Some(pane),
            },
            Request::SetSetting {
                key: "a.b".into(),
                value: "1".into(),
            },
            Request::ReloadConfig,
            Request::SaveSnapshot,
            Request::Shutdown { kill_panes: false },
            Request::Ext {
                method: "x".into(),
                params: "{}".into(),
            },
            Request::Scroll {
                pane,
                scroll: ScrollCmd::Lines(1),
            },
            Request::DialBegin { port: 80 },
            Request::CopyTo {
                path: "/tmp/x".into(),
                name: "x".into(),
                size: 1,
                mode: 0o600,
                replace: true,
            },
            Request::CopyFrom {
                path: "/etc/passwd".into(),
            },
            Request::UploadBegin {
                pane,
                name: "x".into(),
                size: 1,
                batch: None,
            },
            Request::UploadBeginCwd {
                pane,
                name: "x".into(),
                size: 1,
                batch: None,
                destination: thurm_proto::UploadDestination::PaneCwd,
                entry_kind: thurm_proto::UploadEntryKind::File,
                mode: None,
                root_index: Some(0),
            },
            Request::DownloadBegin {
                pane,
                path: "x".into(),
                if_version: None,
            },
            Request::WriteTempFile {
                name: "x".into(),
                data: b"1".to_vec(),
            },
            Request::TodoListAll,
            Request::GetPolicyAudit(PolicyAuditQuery::default()),
            Request::ResumeRecords { pane: None },
            Request::ResumeRecordsV2 { pane: None },
            Request::TakeResume {
                ticket: "x".into(),
            },
            Request::CreateShare {
                scope: ShareScope::Pane(pane),
                mode: ShareMode::ReadOnly,
                ttl_secs: 60,
                label: None,
            },
            Request::ListShares,
            Request::RevokeShare { share_id: None },
            Request::AnswerShareControl {
                request_id: 1,
                allow: true,
            },
            Request::DaemonId,
            Request::Ports { pane: None },
            Request::Processes { pane: None },
            Request::FocusHistory,
        ] {
            assert_eq!(guest.send_req(req).0.unwrap_err(), "not allowed for this share");
        }
    }
}

#[test]
fn per_peer_host_approved_control_upgrade_and_disconnect_cleanup() {
    let env = Env::new("ctrl-upgrade");
    let _daemon = env.start();
    let (local, local_rx) = env.connect_local(true);
    let pane = create_cat_pane(&local, &env.dir);

    let Response::ShareCreated { share, secret } = local
        .request(Request::CreateShare {
            scope: ShareScope::Pane(pane),
            mode: ShareMode::ReadOnly,
            ttl_secs: 120,
            label: None,
        })
        .unwrap()
    else {
        panic!("expected ShareCreated");
    };

    let mut guest1 = env.connect_share_raw(&share.id, "guest-1");
    guest1.hello(false, &[CAP_SHARE]);
    let (res1, _) = guest1.send_req(Request::AuthenticateShare {
        share_id: share.id.clone(),
        secret: secret.clone(),
    });
    let Ok(Response::ShareSession(sess1)) = res1 else {
        panic!("expected ShareSession");
    };
    assert!(!sess1.interactive);

    let mut guest2 = env.connect_share_raw(&share.id, "guest-2");
    guest2.hello(false, &[CAP_SHARE]);
    guest2
        .send_req(Request::AuthenticateShare {
            share_id: share.id.clone(),
            secret: secret.clone(),
        })
        .0
        .unwrap();

    // Non-share tailnet peer also connected -> must NEVER receive ShareControlRequested or be
    // allowed to call AnswerShareControl.
    let mut tailnet_member = env.connect_tailnet_raw(
        &Principal {
            kind: PrincipalKind::Tailscale,
            display: "other@ts".into(),
            via: Some("node".into()),
            ..Default::default()
        },
        None,
    );
    tailnet_member.hello(false, &[CAP_SHARE]);

    // Guest 1 requests keyboard control.
    let (req_res, _) = guest1.send_req(Request::RequestShareControl {
        reason: Some("  need to\nrun tests  ".into()),
    });
    let Ok(Response::ShareSession(req_sess)) = req_res else {
        panic!("expected ShareSession");
    };
    assert!(req_sess.control_requested);
    assert!(!req_sess.interactive);

    // Duplicate control request is rejected (at most 1 pending per peer).
    assert!(
        guest1
            .send_req(Request::RequestShareControl { reason: None })
            .0
            .is_err()
    );

    // Only verified local peer receives ShareControlRequested.
    let Event::ShareControlRequested(ctrl_req) = wait_for_event(
        &local_rx,
        Duration::from_secs(2),
        |ev| matches!(ev, Event::ShareControlRequested(_)),
    ) else {
        unreachable!()
    };
    assert_eq!(ctrl_req.peer_id, sess1.peer_id);
    assert_eq!(ctrl_req.reason.as_deref(), Some("need to run tests"));
    assert!(guest2.try_read_msg(Duration::from_millis(80)).is_none());
    assert!(tailnet_member.try_read_msg(Duration::from_millis(80)).is_none());

    // Guest and non-local tailnet peer cannot approve.
    assert!(
        guest1
            .send_req(Request::AnswerShareControl {
                request_id: ctrl_req.request_id,
                allow: true,
            })
            .0
            .is_err()
    );
    assert!(
        tailnet_member
            .send_req(Request::AnswerShareControl {
                request_id: ctrl_req.request_id,
                allow: true,
            })
            .0
            .is_err()
    );

    // Verified local peer approves guest1 ONLY.
    local
        .request(Request::AnswerShareControl {
            request_id: ctrl_req.request_id,
            allow: true,
        })
        .unwrap();

    let upd = guest1.try_read_msg(Duration::from_secs(2)).expect("expected ShareControlUpdated");
    assert!(matches!(
        upd,
        ServerMessage::Event(Event::ShareControlUpdated {
            peer_id,
            interactive: true,
            approved_by_host: true,
            ..
        }) if peer_id == sess1.peer_id
    ));
    // Guest 2 does NOT receive guest 1's ShareControlUpdated and stays read-only.
    assert!(guest2.try_read_msg(Duration::from_millis(80)).is_none());
    assert_eq!(
        guest2
            .send_req(Request::Input {
                pane,
                data: b"denied\n".to_vec(),
            })
            .0
            .unwrap_err(),
        "share is read-only"
    );

    // Future guest 3 also stays read-only.
    let mut guest3 = env.connect_share_raw(&share.id, "guest-3");
    guest3.hello(false, &[CAP_SHARE]);
    let (res3, _) = guest3.send_req(Request::AuthenticateShare {
        share_id: share.id.clone(),
        secret,
    });
    let Ok(Response::ShareSession(sess3)) = res3 else {
        panic!("expected ShareSession");
    };
    assert!(!sess3.interactive);

    // Guest 1 can now type into the pane!
    assert!(
        guest1
            .send_req(Request::Input {
                pane,
                data: b"guest1-typed\n".to_vec(),
            })
            .0
            .is_ok()
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let Response::Text(screen) = local
            .request(Request::Capture {
                pane,
                opts: CaptureOpts::default(),
            })
            .unwrap()
        else {
            panic!("expected Text");
        };
        if screen.contains("guest1-typed") {
            break;
        }
        assert!(Instant::now() < deadline, "guest1 input never appeared");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Guest 2 requests control, then disconnects -> pending request is cancelled immediately.
    assert!(
        guest2
            .send_req(Request::RequestShareControl {
                reason: Some("later".into()),
            })
            .0
            .is_ok()
    );
    drop(guest2);
    drop(guest1);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let Response::Shares(list) = local.request(Request::ListShares).unwrap() else {
            panic!("expected Shares");
        };
        if list.len() == 1
            && list[0].peer_count == 1
            && list[0].pending_control_requests.is_empty()
        {
            break;
        }
        assert!(Instant::now() < deadline, "disconnect cleanup did not run");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn presence_cursors_bounds_cross_pane_and_cleanup() {
    let env = Env::new("presence");
    let _daemon = env.start();
    let (local, _) = env.connect_local(true);
    let pane_a = create_cat_pane(&local, &env.dir);
    let pane_b = create_cat_pane(&local, &env.dir);

    let Response::ShareCreated {
        share: share_a,
        secret: secret_a,
    } = local
        .request(Request::CreateShare {
            scope: ShareScope::Pane(pane_a),
            mode: ShareMode::ReadOnly,
            ttl_secs: 120,
            label: None,
        })
        .unwrap()
    else {
        panic!("expected ShareCreated");
    };
    let Response::ShareCreated {
        share: share_b,
        secret: secret_b,
    } = local
        .request(Request::CreateShare {
            scope: ShareScope::Pane(pane_b),
            mode: ShareMode::ReadOnly,
            ttl_secs: 120,
            label: None,
        })
        .unwrap()
    else {
        panic!("expected ShareCreated");
    };

    let mut guest_a = env.connect_share_raw(&share_a.id, "Alice");
    guest_a.hello(false, &[CAP_SHARE, CAP_PRESENCE]);
    let (res_a, _) = guest_a.send_req(Request::AuthenticateShare {
        share_id: share_a.id.clone(),
        secret: secret_a,
    });
    let Ok(Response::ShareSession(sess_a)) = res_a else {
        panic!("expected ShareSession");
    };

    let mut guest_b = env.connect_share_raw(&share_b.id, "Bob");
    guest_b.hello(false, &[CAP_SHARE, CAP_PRESENCE]);
    guest_b
        .send_req(Request::AuthenticateShare {
            share_id: share_b.id.clone(),
            secret: secret_b,
        })
        .0
        .unwrap();

    // Out-of-bounds coordinates rejected; cross-pane rejected.
    assert!(
        guest_a
            .send_req(Request::UpdatePresence {
                pane: pane_a,
                col: Some(999),
                row: Some(0),
            })
            .0
            .is_err()
    );
    assert_eq!(
        guest_a
            .send_req(Request::UpdatePresence {
                pane: pane_b,
                col: Some(1),
                row: Some(1),
            })
            .0
            .unwrap_err(),
        "not allowed for this share"
    );

    // Valid presence update broadcasts to guest_a (and never to guest_b!).
    let (up_res, mut evs) = guest_a.send_req(Request::UpdatePresence {
        pane: pane_a,
        col: Some(10),
        row: Some(4),
    });
    assert!(up_res.is_ok());
    if !evs
        .iter()
        .any(|e| matches!(e, Event::PanePresence { pane, .. } if *pane == pane_a))
        && let Some(ServerMessage::Event(ev)) = guest_a.try_read_msg(Duration::from_secs(1))
    {
        evs.push(ev);
    }
    assert!(evs.iter().any(|ev| matches!(
        ev,
        Event::PanePresence { pane, peers }
            if *pane == pane_a
                && peers.len() == 1
                && peers[0].peer_id == sess_a.peer_id
                && peers[0].col == Some(10)
                && peers[0].row == Some(4)
    )));
    assert!(guest_b.try_read_msg(Duration::from_millis(80)).is_none());

    // Unsubscribe clears guest_a's presence on pane_a.
    let (unsub_res, mut unsub_evs) = guest_a.send_req(Request::Unsubscribe { pane: pane_a });
    assert!(unsub_res.is_ok());
    if !unsub_evs
        .iter()
        .any(|e| matches!(e, Event::PanePresence { pane, .. } if *pane == pane_a))
        && let Some(ServerMessage::Event(ev)) = guest_a.try_read_msg(Duration::from_secs(1))
    {
        unsub_evs.push(ev);
    }
    assert!(unsub_evs.iter().any(|ev| matches!(
        ev,
        Event::PanePresence { pane, peers } if *pane == pane_a && peers.is_empty()
    )));
}
