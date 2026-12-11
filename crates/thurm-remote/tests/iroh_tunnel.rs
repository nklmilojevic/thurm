//! End-to-end integration tests for [`thurm_remote::iroh::IrohRelay`] and
//! [`thurm_remote::tunnel::Supervisor`] over real offline loopback Iroh QUIC endpoints.

use std::io::Read as _;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use thurm_config::{IrohRemoteTarget, RemoteConfig};
use thurm_iroh::{
    IrohAcceptStream, IrohClient, IrohClientConfig, IrohServerConfig, IrohServerHandle, IrohTarget,
    PeerId, PeerMeta, PeerSource,
};
use thurm_proto::{Envelope, PROTOCOL_VERSION, Request, Response, ServerMessage, codec};
use thurm_remote::iroh::probe_target;
use thurm_remote::tunnel::{Phase, Status, Supervisor, Transport, ping};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "thiroh-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Spawns a stand-in daemon loop over `accept` answering `Hello`, `DaemonId`, and `Ping`.
fn spawn_fake_daemon(
    accept: IrohAcceptStream,
    stop: Arc<AtomicBool>,
    served: Arc<AtomicUsize>,
    daemon_id: &'static str,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            match accept.accept_timeout(Duration::from_millis(100)) {
                Ok(mut stream) => {
                    let served = Arc::clone(&served);
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
                            let result = match env.request {
                                Request::Hello { .. } => Ok(Response::Hello {
                                    version: PROTOCOL_VERSION,
                                    daemon_pid: std::process::id(),
                                    build: thurm_proto::BUILD.into(),
                                    restored: false,
                                    capabilities: thurm_proto::CAPABILITIES
                                        .iter()
                                        .map(|c| (*c).to_owned())
                                        .collect(),
                                }),
                                Request::DaemonId => Ok(Response::Text(daemon_id.into())),
                                Request::Ping => {
                                    served.fetch_add(1, Ordering::AcqRel);
                                    Ok(Response::Ok)
                                }
                                _ => Err("unsupported in test".into()),
                            };
                            if codec::write_message(
                                &mut stream,
                                &ServerMessage::Response { id: env.id, result },
                            )
                            .is_err()
                            {
                                break;
                            }
                        }
                    });
                }
                Err(e) if e.is_timeout() => continue,
                Err(_) => break,
            }
        }
    })
}

fn wait_for(sup: &Supervisor, want: impl Fn(&Status) -> bool) -> Status {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let s = sup.status();
        if want(&s) {
            return s;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for supervisor status; last: {s:?}"
        );
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn hello_and_ping_unix(sock: &std::path::Path) {
    let mut s = UnixStream::connect(sock).expect("connect local relay socket");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    codec::write_message(
        &mut s,
        &Envelope {
            id: 1,
            request: Request::Hello {
                version: PROTOCOL_VERSION,
                client: "test-concurrent".into(),
                ui: false,
                capabilities: Vec::new(),
            },
        },
    )
    .unwrap();
    let msg: ServerMessage = codec::read_message(&mut s).unwrap().unwrap();
    assert!(matches!(
        msg,
        ServerMessage::Response {
            id: 1,
            result: Ok(Response::Hello { .. })
        }
    ));
    codec::write_message(
        &mut s,
        &Envelope {
            id: 2,
            request: Request::Ping,
        },
    )
    .unwrap();
    let pong: ServerMessage = codec::read_message(&mut s).unwrap().unwrap();
    assert!(matches!(
        pong,
        ServerMessage::Response {
            id: 2,
            result: Ok(Response::Ok)
        }
    ));
}

#[test]
fn iroh_supervisor_multiplexes_concurrent_streams_recovers_from_drop_and_shuts_down() {
    let dir = temp_dir("sup");
    let server_sk = thurm_iroh::generate_secret_key();
    let client_sk = thurm_iroh::generate_secret_key();
    let client_id = PeerId::from_inner(client_sk.public());

    let (server, accept) = IrohServerHandle::start(IrohServerConfig {
        secret_key: server_sk,
        relay_url: None,
        discovery: false,
        disable_relay: true,
        initial_peers: vec![PeerMeta {
            id: client_id,
            name: Some("mac-test".into()),
            source: PeerSource::Config,
        }],
    })
    .expect("start loopback iroh server");
    let target = IrohTarget::from_endpoint_addr(&server.addr()).expect("target");

    let stop_daemon = Arc::new(AtomicBool::new(false));
    let served = Arc::new(AtomicUsize::new(0));
    let daemon_thread = spawn_fake_daemon(
        accept,
        Arc::clone(&stop_daemon),
        Arc::clone(&served),
        "daemon-iroh-test-1",
    );

    let client = IrohClient::start_with_config(IrohClientConfig {
        secret_key: client_sk,
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .expect("start loopback iroh client");

    // 1. Standalone probe_target (Hello + Ping).
    let checked = probe_target(&client, &target, Duration::from_secs(5)).expect("probe_target");
    assert_eq!(checked.endpoint_id, server.endpoint_id().to_string());
    assert_eq!(checked.protocol, PROTOCOL_VERSION);
    assert_eq!(checked.build, thurm_proto::BUILD);
    assert_eq!(checked.daemon_id.as_deref(), Some("daemon-iroh-test-1"));

    // 2. Supervisor serving <name>.sock over Iroh.
    let remote = RemoteConfig {
        name: "box1".into(),
        host: String::new(),
        iroh: Some(IrohRemoteTarget {
            endpoint_id: server.endpoint_id().to_string(),
            relay_url: None,
        }),
        ..Default::default()
    };
    let sup = Supervisor::start_with_iroh(
        remote,
        Some(dir.clone()),
        false,
        client.clone(),
        target.clone(),
        |_| {},
    );
    let st = wait_for(&sup, |s| s.phase == Phase::Connected);
    assert_eq!(st.transport, Transport::Iroh);
    assert_eq!(st.tunnel_pid, None);
    assert_eq!(st.remote_build.as_deref(), Some(thurm_proto::BUILD));
    assert_eq!(st.daemon_id.as_deref(), Some("daemon-iroh-test-1"));

    let sock = dir.join("box1.sock");
    let (v, b) = ping(&sock, Duration::from_secs(5)).expect("ping over iroh relay");
    assert_eq!(v, PROTOCOL_VERSION);
    assert_eq!(b, thurm_proto::BUILD);

    // 3. Six concurrent local UnixStream clients multiplex cleanly over the pooled QUIC connection.
    let mut threads = Vec::new();
    for _ in 0..6 {
        let sock = sock.clone();
        threads.push(std::thread::spawn(move || {
            hello_and_ping_unix(&sock);
        }));
    }
    for t in threads {
        t.join().expect("concurrent client thread");
    }
    assert!(served.load(Ordering::Acquire) >= 7);

    // 4. Keep one stream open, then revoke the peer on the server and wake/reset the supervisor:
    //    the supervisor detects peer drop, enters Reconnecting, then recovers once peer is re-allowed.
    let mut held = UnixStream::connect(&sock).expect("connect held stream");
    held.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    codec::write_message(
        &mut held,
        &Envelope {
            id: 1,
            request: Request::Hello {
                version: PROTOCOL_VERSION,
                client: "held".into(),
                ui: false,
                capabilities: Vec::new(),
            },
        },
    )
    .unwrap();
    let _: ServerMessage = codec::read_message(&mut held).unwrap().unwrap();

    assert!(server.revoke_peer(&client_id) >= 1);
    let mut buf = [0u8; 16];
    let n = held.read(&mut buf).unwrap_or(0);
    assert_eq!(n, 0, "revoking peer must close active relayed stream");

    sup.reset();
    wait_for(&sup, |s| s.phase == Phase::Reconnecting);

    // Re-allow the peer and wake supervisor: it must reconnect cleanly!
    server.allow_peer(PeerMeta {
        id: client_id,
        name: Some("mac-test".into()),
        source: PeerSource::Config,
    });
    sup.kick(false);
    wait_for(&sup, |s| s.phase == Phase::Connected);
    hello_and_ping_unix(&sock);

    // 5. Dropping supervisor shuts down the relay cleanly and closes active local streams.
    let mut open_on_drop = UnixStream::connect(&sock).expect("connect before drop");
    open_on_drop
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    codec::write_message(
        &mut open_on_drop,
        &Envelope {
            id: 1,
            request: Request::Hello {
                version: PROTOCOL_VERSION,
                client: "drop-check".into(),
                ui: false,
                capabilities: Vec::new(),
            },
        },
    )
    .unwrap();
    let _: ServerMessage = codec::read_message(&mut open_on_drop).unwrap().unwrap();

    drop(sup);
    let n = open_on_drop.read(&mut buf).unwrap_or(0);
    assert_eq!(n, 0, "dropping supervisor must close relayed local streams");

    stop_daemon.store(true, Ordering::Release);
    client.shutdown();
    server.shutdown();
    daemon_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
