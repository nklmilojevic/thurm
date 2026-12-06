//! A `[[remote]]` with `tailnet`, end to end but for Tailscale (see `support/tailnet_fakes.rs`):
//! the supervisor relays its local socket over the stand-ins.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use thurm_config::RemoteConfig;
use thurm_remote::Ssh;
use thurm_remote::tailnet::Via;
use thurm_remote::tunnel::{Phase, Status, Supervisor, Transport, ping};

#[path = "support/tailnet_fakes.rs"]
mod fakes;
use fakes::{daemon, gateway, switchable_gateway};

/// The stand-in dial socket, once, where the environment points.
fn dial_socket() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let base = base();
        let path = thurm_config::tailnet_dial_socket_path();
        assert!(path.starts_with(base), "{}", path.display());
        fakes::dial_socket(&path);
    });
}

/// The test's directory; the environment points the dial socket and the tunnels into it once,
/// for every test in this file.
fn base() -> &'static Path {
    static BASE: OnceLock<PathBuf> = OnceLock::new();
    BASE.get_or_init(|| {
        // Short: Unix socket paths are limited to about 104 bytes.
        let base = std::env::temp_dir().join(format!("thtn{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("remote")).unwrap();
        // SAFETY: set before any test thread reads them, under the OnceLock.
        unsafe {
            std::env::set_var("THURM_SOCKET", base.join("thurmd.sock"));
            std::env::set_var("THURM_REMOTE_DIR", base.join("remote"));
        }
        base
    })
}

fn remote(name: &str, tailnet: &str) -> RemoteConfig {
    RemoteConfig {
        name: name.into(),
        // Never a real host: a daemon that is down gets started over ssh.
        host: "thurm-test.invalid".into(),
        socket: None,
        enabled: true,
        clipboard_read: Default::default(),
        tailnet: Some(tailnet.into()),
        forward_links: true,
        daemon_id: None,
        icon: None,
        wireguard: None,
    }
}

fn start(r: RemoteConfig) -> Supervisor {
    // Never the real tunnels' directory.
    let base = base();
    assert!(thurm_config::remote_dir().starts_with(base));
    let ssh = r.ssh_target().map(|t| Ssh::new(t).unwrap());
    Supervisor::start(r, ssh, true, |_| {})
}

fn wait_for(sup: &Supervisor, want: impl Fn(&Status) -> bool) -> Status {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let s = sup.status();
        if want(&s) {
            return s;
        }
        assert!(
            Instant::now() < deadline,
            "gave up waiting; last status {s:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn stand_in_daemon(name: &str) -> PathBuf {
    let path = base().join(format!("{name}.d"));
    daemon(&path);
    path
}

#[test]
fn connects_through_the_dial_socket_and_relays() {
    let d = stand_in_daemon("ok");
    dial_socket();
    let (port, stop) = gateway(d, None);
    let sup = start(remote("ok", &format!("ws://127.0.0.1:{port}/v1/connect")));
    let s = wait_for(&sup, |s| s.phase == Phase::Connected);
    assert_eq!(s.transport, Transport::Tailnet);
    assert_eq!(s.via, Some(Via::Node));
    assert_eq!(s.tunnel_pid, None);
    assert_eq!(s.remote_build.as_deref(), Some(thurm_proto::BUILD));
    // The local socket is the tunnel, as with ssh: a client says Hello through it, twice.
    let local = thurm_config::remote_socket_path("ok");
    for _ in 0..2 {
        let (version, _) = ping(&local, Duration::from_secs(10)).unwrap();
        assert_eq!(version, thurm_proto::PROTOCOL_VERSION);
    }
    // `thurm --remote` reads the same state.
    let file = Status::read("ok").unwrap();
    assert_eq!(file.transport, Transport::Tailnet);

    // The host goes away: a restart notices, and the tunnel waits for it.
    stop.send(true).unwrap();
    sup.kick(true);
    wait_for(&sup, |s| {
        s.phase == Phase::Reconnecting && s.message.is_some()
    });
}

#[test]
fn a_stream_goes_through_the_relay_on_its_own_connection() {
    let d = stand_in_daemon("stream");
    dial_socket();
    let (port, _stop) = gateway(d, None);
    let sup = start(remote(
        "stream",
        &format!("ws://127.0.0.1:{port}/v1/connect"),
    ));
    wait_for(&sup, |s| s.phase == Phase::Connected);
    let local = thurm_config::remote_socket_path("stream");
    let c = thurm_client::Client::connect(
        thurm_client::ConnectOptions {
            socket: local.clone(),
            spawn_daemon: None,
            client_name: "tailnet-stream",
            ui: false,
        },
        |_| {},
        || {},
    )
    .unwrap();
    let ticket = c.dial_begin(8080).unwrap();
    assert_eq!(ticket.ticket, "ticket-8080");
    let (mut r, mut w) = thurm_client::stream::open(&local, &ticket.ticket).unwrap();
    // More than one frame, and bytes of every value: the relay passes frames as they are.
    let sent: Vec<u8> = (0..3 * 1024 * 1024 + 17).map(|i| (i % 256) as u8).collect();
    let mine = sent.clone();
    let writer = std::thread::spawn(move || {
        w.write_all(&mine).unwrap();
        w.finish().unwrap();
    });
    let mut got = Vec::new();
    r.read_to_end(&mut got).unwrap();
    writer.join().unwrap();
    assert!(got == sent, "{} bytes back of {}", got.len(), sent.len());
    r.wait_closed().unwrap();
    // The control connection goes on beside it.
    assert!(matches!(
        c.request(thurm_proto::Request::ListPanes),
        Ok(thurm_proto::Response::Ok)
    ));
}

#[test]
fn a_refusing_host_needs_attention_with_its_reason() {
    let d = stand_in_daemon("no");
    dial_socket();
    let (port, _stop) = gateway(
        d,
        Some("forbidden: me@example.com is not this host's owner; turn on allow_tailnet_members"),
    );
    let sup = start(remote("no", &format!("ws://127.0.0.1:{port}")));
    let s = wait_for(&sup, |s| s.phase == Phase::NeedsAttention);
    let msg = s.message.unwrap();
    assert!(
        msg.contains("does not let this Mac in") && msg.contains("allow_tailnet_members"),
        "{msg}"
    );
}

#[test]
fn an_unknown_peer_needs_attention() {
    dial_socket();
    let sup = start(remote("who", "wss://nobody.tail1234.ts.net/v1/connect"));
    let s = wait_for(&sup, |s| s.phase == Phase::NeedsAttention);
    assert!(s.message.unwrap().contains("nobody"));
}

#[test]
fn a_bad_address_needs_attention() {
    let sup = start(remote("bad", "https://bastion"));
    let s = wait_for(&sup, |s| s.phase == Phase::NeedsAttention);
    assert!(s.message.unwrap().contains("tailnet address"));
}

#[test]
fn a_status_file_without_the_new_fields_still_reads() {
    let old = r#"{"name":"x","host":"x","phase":"connected","message":null,"socket":"/x","retry_at":null,"since":1,"remote_build":null,"remote_protocol":null,"upgrade_available":false,"os":null,"arch":null,"linger":null,"owner_pid":1}"#;
    let s: Status = serde_json::from_str(old).unwrap();
    assert_eq!(s.transport, Transport::Ssh);
    assert_eq!(s.via, None);
}

#[test]
fn check_says_how_the_host_answers() {
    let d = stand_in_daemon("chk");
    dial_socket();
    let (port, _stop) = gateway(d, None);
    let socket = thurm_config::tailnet_dial_socket_path();
    let c = thurm_remote::tailnet::check(
        &format!("ws://127.0.0.1:{port}"),
        &socket,
        Duration::from_secs(8),
    )
    .unwrap();
    assert_eq!(c.url, format!("ws://127.0.0.1:{port}/v1/connect"));
    assert_eq!(c.via, Via::Node);
    assert_eq!(c.protocol, thurm_proto::PROTOCOL_VERSION);
    let e =
        thurm_remote::tailnet::check("ws://nobody.ts.net:7297", &socket, Duration::from_secs(8))
            .unwrap_err()
            .to_string();
    assert!(e.contains("nobody"), "{e}");
}

#[test]
fn a_host_that_stops_letting_this_mac_in_needs_attention() {
    let d = stand_in_daemon("revoke");
    dial_socket();
    let (port, _stop, answer) = switchable_gateway(d, None);
    let sup = start(remote("revoke", &format!("ws://127.0.0.1:{port}")));
    wait_for(&sup, |s| s.phase == Phase::Connected);
    *answer.lock().unwrap() = Some((
        403,
        "forbidden: me@example.com is not this host's owner; turn on allow_tailnet_members",
    ));
    sup.kick(true);
    let s = wait_for(&sup, |s| s.phase == Phase::NeedsAttention);
    let msg = s.message.unwrap();
    assert!(msg.contains("allow_tailnet_members"), "{msg}");
    assert_eq!(s.via, None);
}

#[test]
fn a_host_with_no_ssh_target_connects_and_says_its_daemon() {
    let d = stand_in_daemon("nossh");
    dial_socket();
    let (port, _stop, answer) = switchable_gateway(d, None);
    let r = RemoteConfig {
        host: String::new(),
        ..remote("nossh", &format!("ws://127.0.0.1:{port}"))
    };
    let sup = start(r);
    let s = wait_for(&sup, |s| s.phase == Phase::Connected);
    assert_eq!(s.daemon_id.as_deref(), Some(fakes::FAKE_DAEMON_ID));
    assert_eq!(
        Status::read("nossh").and_then(|s| s.daemon_id).as_deref(),
        Some(fakes::FAKE_DAEMON_ID)
    );
    // A daemon that is down can't be started without ssh: it says why.
    *answer.lock().unwrap() = Some((503, "the Thurm daemon is not reachable"));
    sup.kick(true);
    let s = wait_for(&sup, |s| {
        s.message
            .as_deref()
            .is_some_and(|m| m.contains("nossh has no ssh target"))
    });
    assert_eq!(s.phase, Phase::Reconnecting);
}

#[test]
fn a_daemon_that_goes_down_is_started_over_ssh() {
    let d = stand_in_daemon("down");
    dial_socket();
    let (port, _stop, answer) = switchable_gateway(d, None);
    let sup = start(remote("down", &format!("ws://127.0.0.1:{port}")));
    wait_for(&sup, |s| s.phase == Phase::Connected);
    // The host listener answers, its daemon doesn't.
    *answer.lock().unwrap() = Some((503, "the Thurm daemon is not reachable"));
    sup.kick(true);
    // The stand-in's ssh host doesn't exist: starting it is tried, and says why it failed.
    let s = wait_for(&sup, |s| {
        s.message
            .as_deref()
            .is_some_and(|m| m.contains("starting it over ssh failed"))
    });
    assert_eq!(s.phase, Phase::Reconnecting);
}

#[test]
fn a_connection_says_which_settings_it_was_made_with() {
    let a = stand_in_daemon("moves-a");
    let b = stand_in_daemon("moves-b");
    dial_socket();
    let (port_a, _stop_a) = gateway(a, None);
    let (port_b, _stop_b) = gateway(b, None);
    let sup = start(remote(
        "moves",
        &format!("ws://127.0.0.1:{port_a}/v1/connect"),
    ));
    let s = wait_for(&sup, |s| s.phase == Phase::Connected);
    assert_eq!((s.settings, sup.settings()), (0, 0));
    // Settings that keep the destination: the same settings.
    let mut same = remote("moves", &format!("ws://127.0.0.1:{port_a}/v1/connect"));
    same.forward_links = false;
    sup.update(same).unwrap();
    assert_eq!(sup.settings(), 0);
    // Another address: new settings, and a connection made with them says so.
    sup.update(remote(
        "moves",
        &format!("ws://127.0.0.1:{port_b}/v1/connect"),
    ))
    .unwrap();
    assert_eq!(sup.settings(), 1);
    let s = wait_for(&sup, |s| s.phase == Phase::Connected && s.settings == 1);
    assert_eq!(s.settings, 1);
}

#[test]
fn connect_tailnet_reuses_initial_ws() {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    let d = stand_in_daemon("ws-reuse");
    dial_socket();

    let rt = fakes::rt();
    let ln = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = ln.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_bg = accepts.clone();
    let (stop_tx, mut stop) = tokio::sync::watch::channel(false);
    rt.spawn(async move {
        loop {
            let (tcp, _) = tokio::select! {
                a = ln.accept() => match a { Ok(a) => a, Err(_) => break },
                _ = stop.changed() => break,
            };
            let daemon = d.clone();
            let accepts_bg = accepts_bg.clone();
            let mut stop = stop.clone();
            tokio::spawn(async move {
                let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                    return;
                };
                accepts_bg.fetch_add(1, Ordering::SeqCst);
                let Ok(unix) = tokio::net::UnixStream::connect(&daemon).await else {
                    return;
                };
                let (mut sink, mut stream) = ws.split();
                let (mut rd, mut wr) = unix.into_split();
                let down = async {
                    let mut buf = vec![0u8; 64 * 1024];
                    while let Ok(n) = rd.read(&mut buf).await {
                        if n == 0
                            || sink
                                .send(Message::Binary(buf[..n].to_vec().into()))
                                .await
                                .is_err()
                        {
                            break;
                        }
                    }
                };
                let up = async {
                    while let Some(Ok(msg)) = stream.next().await {
                        if let Message::Binary(b) = msg
                            && wr.write_all(&b).await.is_err()
                        {
                            break;
                        }
                    }
                };
                tokio::select! {
                    _ = down => {}
                    _ = up => {}
                    _ = stop.changed() => {}
                }
            });
        }
    });

    let sup = start(remote(
        "ws-reuse",
        &format!("ws://127.0.0.1:{port}/v1/connect"),
    ));
    wait_for(&sup, |s| s.phase == Phase::Connected);
    assert_eq!(accepts.load(Ordering::SeqCst), 1);

    let local = thurm_config::remote_socket_path("ws-reuse");
    let c = thurm_client::Client::connect(
        thurm_client::ConnectOptions {
            socket: local.clone(),
            spawn_daemon: None,
            client_name: "reuse-client",
            ui: true,
        },
        |_| {},
        || {},
    )
    .unwrap();
    assert!(matches!(
        c.request(thurm_proto::Request::Ping),
        Ok(thurm_proto::Response::Ok)
    ));
    // First client reused the initial WS; total gateway accepts must still be 1.
    assert_eq!(accepts.load(Ordering::SeqCst), 1);

    // Second client opens a fresh WS.
    let (v, _) = ping(&local, Duration::from_secs(10)).unwrap();
    assert_eq!(v, thurm_proto::PROTOCOL_VERSION);
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
    drop(c);
    drop(sup);
    let _ = stop_tx.send(true);
}
