//! End-to-end integration tests for [`thurm_remote::iroh::IrohRelay`] and
//! [`thurm_remote::tunnel::Supervisor`] over real offline loopback Iroh QUIC endpoints.

use std::collections::HashSet;
use std::io::Read as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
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
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "thiroh-{name}-{}-{seq}",
        std::process::id(),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    dir
}

/// Spawns a stand-in daemon loop over `accept` answering `Hello`, `DaemonId`, `Ping`, and
/// `StreamOpen` (as first message on a fresh stream). Rejects a second `Hello` on the same
/// stream so any accidental reuse of a probed stream fails immediately.
fn spawn_fake_daemon(
    accept: IrohAcceptStream,
    stop: Arc<AtomicBool>,
    served: Arc<AtomicUsize>,
    daemon_id: &'static str,
    conn_log: Arc<Mutex<Vec<(String, usize)>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            match accept.accept_timeout(Duration::from_millis(100)) {
                Ok(mut stream) => {
                    let conn_id = stream
                        .connection_id()
                        .expect("accepted stream must carry live QUIC connection_id");
                    let served = Arc::clone(&served);
                    let conn_log = Arc::clone(&conn_log);
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut saw_hello = false;
                        let mut saw_any = false;
                        while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
                            let is_first = !saw_any;
                            saw_any = true;
                            let result = match env.request {
                                Request::Hello { client, .. } => {
                                    if saw_hello {
                                        Err("duplicate Hello on reused stream".into())
                                    } else {
                                        saw_hello = true;
                                        conn_log.lock().unwrap().push((client, conn_id));
                                        Ok(Response::Hello {
                                            version: PROTOCOL_VERSION,
                                            daemon_pid: std::process::id(),
                                            build: thurm_proto::BUILD.into(),
                                            restored: false,
                                            capabilities: thurm_proto::CAPABILITIES
                                                .iter()
                                                .map(|c| (*c).to_owned())
                                                .collect(),
                                        })
                                    }
                                }
                                Request::StreamOpen { .. } => {
                                    if is_first {
                                        served.fetch_add(1, Ordering::AcqRel);
                                        Ok(Response::Ok)
                                    } else {
                                        Err("StreamOpen must be first message on a fresh stream"
                                            .into())
                                    }
                                }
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
    let conn_log = Arc::new(Mutex::new(Vec::new()));
    let daemon_thread = spawn_fake_daemon(
        accept,
        Arc::clone(&stop_daemon),
        Arc::clone(&served),
        "daemon-iroh-test-1",
        Arc::clone(&conn_log),
    );

    let client = IrohClient::start_with_config(IrohClientConfig {
        secret_key: client_sk,
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .expect("start loopback iroh client");

    // 1. Standalone probe_target (Hello + DaemonId + Ping).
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

    // 2b. The VERY FIRST local connection sends StreamOpen as its first frame (never Hello!).
    //     If Supervisor handed a pre-probed stream to the first local client, fake daemon would
    //     reject StreamOpen with "StreamOpen must be first message on a fresh stream".
    {
        let mut first = UnixStream::connect(&sock).expect("connect first local client");
        first.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        first.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        codec::write_message(
            &mut first,
            &Envelope {
                id: 1,
                request: Request::StreamOpen {
                    ticket: "test-ticket".into(),
                },
            },
        )
        .unwrap();
        let resp: ServerMessage = codec::read_message(&mut first).unwrap().unwrap();
        assert!(
            matches!(
                resp,
                ServerMessage::Response {
                    id: 1,
                    result: Ok(Response::Ok)
                }
            ),
            "first local connection must open a fresh QUIC stream (not a probed one): {resp:?}"
        );
    }

    let (v, b) = ping(&sock, Duration::from_secs(5)).expect("ping over iroh relay");
    assert_eq!(v, PROTOCOL_VERSION);
    assert_eq!(b, thurm_proto::BUILD);

    // 3. Six concurrent local UnixStream clients multiplex cleanly over ONE pooled QUIC connection.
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
    assert!(served.load(Ordering::Acquire) >= 8);
    {
        let log = conn_log.lock().unwrap();
        let worker_conn_ids: Vec<usize> = log
            .iter()
            .filter(|(name, _)| name == "test-concurrent")
            .map(|(_, id)| *id)
            .collect();
        assert_eq!(
            worker_conn_ids.len(),
            6,
            "expected 6 concurrent worker Hello exchanges, got {worker_conn_ids:?}"
        );
        let unique: HashSet<usize> = worker_conn_ids.iter().copied().collect();
        assert_eq!(
            unique.len(),
            1,
            "all 6 concurrent workers must share one underlying QUIC connection_id, got {worker_conn_ids:?}"
        );
    }

    // 4. Keep one stream open, then revoke the peer on the server:
    //    - revoke_peer returning 1 proves all streams reused a single pooled QUIC connection.
    //    - held.read must return actual EOF (Ok(0)), never a read timeout!
    let mut held = UnixStream::connect(&sock).expect("connect held stream");
    held.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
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

    assert_eq!(
        server.revoke_peer(&client_id),
        1,
        "all multiplexed streams must reuse one pooled QUIC connection"
    );
    let mut buf = [0u8; 16];
    let read_res = held.read(&mut buf);
    assert!(
        matches!(read_res, Ok(0)),
        "revoking peer must deliver EOF (not read timeout): {read_res:?}"
    );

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

    // 5. Dropping supervisor shuts down the relay promptly and delivers EOF on active local streams.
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

    let drop_start = Instant::now();
    drop(sup);
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "dropping supervisor took too long: {:?}",
        drop_start.elapsed()
    );
    let read_res = open_on_drop.read(&mut buf);
    assert!(
        matches!(read_res, Ok(0)),
        "dropping supervisor must deliver EOF (not timeout) on active relayed stream: {read_res:?}"
    );

    stop_daemon.store(true, Ordering::Release);
    client.shutdown();
    server.shutdown();
    daemon_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn probe_target_fails_when_daemon_rejects_ping_or_exceeds_deadline() {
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
    let client = IrohClient::start_with_config(IrohClientConfig {
        secret_key: client_sk,
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .expect("start loopback iroh client");

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let mode = Arc::new(AtomicUsize::new(0)); // 0 = reject Ping, 1 = stall after Hello
    let mode_bg = Arc::clone(&mode);
    let daemon = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match accept.accept_timeout(Duration::from_millis(50)) {
                Ok(mut stream) => {
                    let m = mode_bg.load(Ordering::Acquire);
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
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
                                Request::DaemonId => Ok(Response::Text("daemon-ping-fail".into())),
                                Request::Ping => {
                                    if m == 0 {
                                        Err("ping denied in test".into())
                                    } else {
                                        // Trickle unrelated events slower than the probe timeout to
                                        // verify the original deadline is enforced across the loop.
                                        for _ in 0..20 {
                                            std::thread::sleep(Duration::from_millis(80));
                                            if codec::write_message(
                                                &mut stream,
                                                &ServerMessage::Response {
                                                    id: 999,
                                                    result: Ok(Response::Ok),
                                                },
                                            )
                                            .is_err()
                                            {
                                                break;
                                            }
                                        }
                                        return;
                                    }
                                }
                                _ => Err("unsupported".into()),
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
    });

    // 1. Daemon answers Hello + DaemonId cleanly, then rejects Ping -> probe_target MUST fail.
    let err = probe_target(&client, &target, Duration::from_secs(5))
        .expect_err("probe_target must fail when Ping is rejected");
    assert!(err.contains("rejected Ping") || err.contains("ping denied"), "{err}");

    // 2. Daemon trickles frames during Ping -> probe_target MUST enforce the original deadline.
    mode.store(1, Ordering::Release);
    let started = Instant::now();
    let err = probe_target(&client, &target, Duration::from_millis(400))
        .expect_err("probe_target must time out on trickling Ping peer");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "probe_target exceeded deadline on trickling peer: {:?} ({err})",
        started.elapsed()
    );

    stop.store(true, Ordering::Release);
    client.shutdown();
    server.shutdown();
    daemon.join().unwrap();
}

#[test]
fn supervisor_cancels_in_flight_iroh_connect_promptly_and_rejects_mixed_transports() {
    let dir = temp_dir("cancel");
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
    let client = IrohClient::start_with_config(IrohClientConfig {
        secret_key: client_sk,
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .expect("start loopback iroh client");

    // 1. Accept streams on the server but NEVER answer Hello, so Supervisor's connect_iroh
    //    blocks inside the Hello read loop; dropping Supervisor must cancel promptly (< 2s)
    //    rather than waiting out the 15s CONNECT_TIMEOUT.
    let stop_blackhole = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_blackhole);
    let accepted = Arc::new(AtomicBool::new(false));
    let accepted_bg = Arc::clone(&accepted);
    let blackhole = std::thread::spawn(move || {
        let mut held = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match accept.accept_timeout(Duration::from_millis(50)) {
                Ok(s) => {
                    accepted_bg.store(true, Ordering::Release);
                    held.push(s);
                }
                Err(e) if e.is_timeout() => continue,
                Err(_) => break,
            }
        }
    });

    let remote = RemoteConfig {
        name: "stalled".into(),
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
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while !accepted.load(Ordering::Acquire) && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(accepted.load(Ordering::Acquire), "server never saw probe stream");

    let drop_start = Instant::now();
    drop(sup);
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "dropping supervisor during in-flight Iroh connect took {:?}",
        drop_start.elapsed()
    );

    // 2. Mixed Iroh + Tailnet config must fail closed with Phase::Attention.
    let mixed = RemoteConfig {
        name: "mixed".into(),
        host: String::new(),
        tailnet: Some("wss://box.tail1234.ts.net/v1/connect".into()),
        iroh: Some(IrohRemoteTarget {
            endpoint_id: server.endpoint_id().to_string(),
            relay_url: None,
        }),
        ..Default::default()
    };
    let sup_mixed = Supervisor::start_with_iroh(
        mixed,
        Some(dir.clone()),
        false,
        client.clone(),
        target,
        |_| {},
    );
    let st = wait_for(&sup_mixed, |s| s.phase == Phase::NeedsAttention);
    assert!(
        st.message
            .as_deref()
            .is_some_and(|m| m.contains("cannot combine tailnet and iroh")),
        "{st:?}"
    );
    drop(sup_mixed);

    stop_blackhole.store(true, Ordering::Release);
    client.shutdown();
    server.shutdown();
    blackhole.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn iroh_supervisor_accepts_newer_compatible_protocol_peer() {
    let dir = temp_dir("newer-proto");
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
    let client = IrohClient::start_with_config(IrohClientConfig {
        secret_key: client_sk,
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .expect("start loopback iroh client");

    let newer_version = PROTOCOL_VERSION + 1;
    let probes = Arc::new(AtomicUsize::new(0));
    let probes_bg = Arc::clone(&probes);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let daemon = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match accept.accept_timeout(Duration::from_millis(50)) {
                Ok(mut stream) => {
                    let probes = Arc::clone(&probes_bg);
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
                            let result = match env.request {
                                Request::Hello { .. } => Ok(Response::Hello {
                                    version: newer_version,
                                    daemon_pid: std::process::id(),
                                    build: "9.9.9-newer".into(),
                                    restored: false,
                                    capabilities: thurm_proto::CAPABILITIES
                                        .iter()
                                        .map(|c| (*c).to_owned())
                                        .collect(),
                                }),
                                Request::DaemonId => Ok(Response::Text("daemon-newer".into())),
                                Request::Ping => {
                                    probes.fetch_add(1, Ordering::AcqRel);
                                    Ok(Response::Ok)
                                }
                                _ => Err("unsupported".into()),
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
    });

    let remote = RemoteConfig {
        name: "newer".into(),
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
        target,
        |_| {},
    );
    let st = wait_for(&sup, |s| s.phase == Phase::Connected);
    assert_eq!(st.remote_protocol, Some(newer_version));
    assert_eq!(st.remote_build.as_deref(), Some("9.9.9-newer"));

    // A wake probe against the newer compatible peer must keep the relay Connected.
    let before = probes.load(Ordering::Acquire);
    sup.kick(true);
    let deadline = Instant::now() + Duration::from_secs(5);
    while probes.load(Ordering::Acquire) <= before && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(probes.load(Ordering::Acquire) > before, "wake probe did not run");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        sup.status().phase,
        Phase::Connected,
        "wake probe must not drop a newer hello_compatible peer"
    );

    drop(sup);
    stop.store(true, Ordering::Release);
    client.shutdown();
    server.shutdown();
    daemon.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn iroh_wake_probe_survives_full_quic_stream_capacity() {
    let dir = temp_dir("stream-cap");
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
    let client = IrohClient::start_with_config(IrohClientConfig {
        secret_key: client_sk,
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .expect("start loopback iroh client");

    let stop = Arc::new(AtomicBool::new(false));
    let served = Arc::new(AtomicUsize::new(0));
    let conn_log = Arc::new(Mutex::new(Vec::new()));
    let daemon = spawn_fake_daemon(
        accept,
        Arc::clone(&stop),
        Arc::clone(&served),
        "daemon-cap",
        Arc::clone(&conn_log),
    );

    let remote = RemoteConfig {
        name: "cap".into(),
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
    wait_for(&sup, |s| s.phase == Phase::Connected);

    // Saturate the pooled QUIC connection's bidirectional stream credit (noq-proto's default 100
    // concurrent bidi streams, with batched MAX_STREAMS replenishment after the initial probe).
    let mut held_streams = Vec::with_capacity(100);
    let mut hit_capacity = false;
    for _ in 0..110 {
        let mut s = match client.open_stream(&target, Duration::from_millis(250)) {
            Ok(s) => s,
            Err(thurm_iroh::IrohError::Timeout) => {
                hit_capacity = true;
                break;
            }
            Err(e) => panic!("unexpected open_stream error while filling capacity: {e}"),
        };
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        codec::write_message(
            &mut s,
            &Envelope {
                id: 1,
                request: Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "sat".into(),
                    ui: false,
                    capabilities: Vec::new(),
                },
            },
        )
        .unwrap();
        let _: ServerMessage = codec::read_message(&mut s).unwrap().unwrap();
        held_streams.push(s);
    }
    assert!(
        hit_capacity && held_streams.len() >= 90,
        "expected pooled QUIC connection to saturate around 100 streams (opened {}, hit_capacity={hit_capacity})",
        held_streams.len()
    );

    // Trigger a wake probe while all 100 QUIC streams on the data connection are occupied.
    let before = served.load(Ordering::Acquire);
    sup.kick(true);
    let deadline = Instant::now() + Duration::from_secs(5);
    while served.load(Ordering::Acquire) <= before && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        served.load(Ordering::Acquire) > before,
        "wake probe must complete even when pooled QUIC connection is at 100-stream capacity"
    );
    assert_eq!(
        sup.status().phase,
        Phase::Connected,
        "relay must stay Connected when stream capacity is full"
    );

    // Every previously opened stream must still be alive and answer Ping.
    for (i, s) in held_streams.iter_mut().take(5).enumerate() {
        codec::write_message(
            s,
            &Envelope {
                id: 2 + i as u64,
                request: Request::Ping,
            },
        )
        .unwrap();
        let pong: ServerMessage = codec::read_message(s).unwrap().unwrap();
        assert!(
            matches!(
                pong,
                ServerMessage::Response {
                    result: Ok(Response::Ok),
                    ..
                }
            ),
            "existing stream must survive wake probe at full capacity: {pong:?}"
        );
    }

    drop(held_streams);
    drop(sup);
    stop.store(true, Ordering::Release);
    client.shutdown();
    server.shutdown();
    daemon.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn iroh_wake_probe_preserves_pooled_streams_when_capped_server_rejects_fallback() {
    let dir = temp_dir("capped-fallback");
    let server_sk = thurm_iroh::generate_secret_key();
    let client_sk = thurm_iroh::generate_secret_key();
    let client_id = PeerId::from_inner(client_sk.public());

    // Cap per-peer tracked connections to 1 so any ephemeral fallback probe connection is
    // rejected in `after_handshake` with `CLOSE_TOO_MANY_CONNS` while the pooled connection stays
    // open.
    let (server, accept) = IrohServerHandle::start_with_limits(
        IrohServerConfig {
            secret_key: server_sk,
            relay_url: None,
            discovery: false,
            disable_relay: true,
            initial_peers: vec![PeerMeta {
                id: client_id,
                name: Some("mac-capped".into()),
                source: PeerSource::Config,
            }],
        },
        1,
        64,
    )
    .expect("start capped loopback iroh server");
    let target = IrohTarget::from_endpoint_addr(&server.addr()).expect("target");
    let client = IrohClient::start_with_config(IrohClientConfig {
        secret_key: client_sk,
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .expect("start loopback iroh client");

    let stop = Arc::new(AtomicBool::new(false));
    let served = Arc::new(AtomicUsize::new(0));
    let conn_log = Arc::new(Mutex::new(Vec::new()));
    let daemon = spawn_fake_daemon(
        accept,
        Arc::clone(&stop),
        Arc::clone(&served),
        "daemon-capped",
        Arc::clone(&conn_log),
    );

    let remote = RemoteConfig {
        name: "capped".into(),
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
    wait_for(&sup, |s| s.phase == Phase::Connected);

    // Saturate the single pooled QUIC connection's bidi stream credit.
    let mut held_streams = Vec::with_capacity(100);
    let mut hit_capacity = false;
    for _ in 0..110 {
        let mut s = match client.open_stream(&target, Duration::from_millis(250)) {
            Ok(s) => s,
            Err(thurm_iroh::IrohError::Timeout) => {
                hit_capacity = true;
                break;
            }
            Err(e) => panic!("unexpected open_stream error while filling capacity: {e}"),
        };
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        codec::write_message(
            &mut s,
            &Envelope {
                id: 1,
                request: Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "sat-capped".into(),
                    ui: false,
                    capabilities: Vec::new(),
                },
            },
        )
        .unwrap();
        let _: ServerMessage = codec::read_message(&mut s).unwrap().unwrap();
        held_streams.push(s);
    }
    assert!(
        hit_capacity && held_streams.len() >= 90,
        "expected pooled QUIC connection to saturate around 100 streams (opened {}, hit_capacity={hit_capacity})",
        held_streams.len()
    );

    // Trigger a wake probe while saturated against the 1-connection-per-peer capped server.
    // The fallback connection is rejected with CLOSE_TOO_MANY_CONNS; the supervisor must classify
    // it as CapacityExhausted and keep the pooled connection and its active streams intact.
    sup.kick(true);
    std::thread::sleep(Duration::from_millis(750));
    assert_eq!(
        sup.status().phase,
        Phase::Connected,
        "capped fallback rejection must not tear down a healthy saturated pooled connection"
    );

    for (i, s) in held_streams.iter_mut().take(5).enumerate() {
        codec::write_message(
            s,
            &Envelope {
                id: 2 + i as u64,
                request: Request::Ping,
            },
        )
        .unwrap();
        let pong: ServerMessage = codec::read_message(s).unwrap().unwrap();
        assert!(
            matches!(
                pong,
                ServerMessage::Response {
                    result: Ok(Response::Ok),
                    ..
                }
            ),
            "existing pooled stream must still answer Ping after capped fallback probe: {pong:?}"
        );
    }

    drop(held_streams);
    drop(sup);
    stop.store(true, Ordering::Release);
    client.shutdown();
    server.shutdown();
    daemon.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn iroh_supervisor_drop_cancels_stalled_post_connect_health_probe() {
    let dir = temp_dir("stall-probe");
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
    let client = IrohClient::start_with_config(IrohClientConfig {
        secret_key: client_sk,
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .expect("start loopback iroh client");

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let stall_ping = Arc::new(AtomicBool::new(false));
    let stall_bg = Arc::clone(&stall_ping);
    let ping_stalled = Arc::new(AtomicBool::new(false));
    let ping_stalled_bg = Arc::clone(&ping_stalled);

    let daemon = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match accept.accept_timeout(Duration::from_millis(50)) {
                Ok(mut stream) => {
                    let stall_ping = Arc::clone(&stall_bg);
                    let ping_stalled = Arc::clone(&ping_stalled_bg);
                    let stop_inner = Arc::clone(&stop_bg);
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
                                Request::DaemonId => Ok(Response::Text("daemon-stall".into())),
                                Request::Ping => {
                                    if stall_ping.load(Ordering::Acquire) {
                                        ping_stalled.store(true, Ordering::Release);
                                        while !stop_inner.load(Ordering::Acquire) {
                                            std::thread::sleep(Duration::from_millis(50));
                                        }
                                        return;
                                    }
                                    Ok(Response::Ok)
                                }
                                _ => Err("unsupported".into()),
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
    });

    let remote = RemoteConfig {
        name: "stall".into(),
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
        target,
        |_| {},
    );
    wait_for(&sup, |s| s.phase == Phase::Connected);

    // Stall Ping on the post-connect health probe, then drop Supervisor.
    stall_ping.store(true, Ordering::Release);
    sup.kick(true);
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while !ping_stalled.load(Ordering::Acquire) && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        ping_stalled.load(Ordering::Acquire),
        "fake daemon never saw post-connect health probe Ping"
    );

    let drop_start = Instant::now();
    drop(sup);
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "dropping Supervisor during stalled post-connect health probe took {:?}",
        drop_start.elapsed()
    );

    stop.store(true, Ordering::Release);
    client.shutdown();
    server.shutdown();
    daemon.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn iroh_supervisor_recovers_unlinked_local_socket_without_disconnecting_peer() {
    let dir = temp_dir("rebind-sock");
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
    let client = IrohClient::start_with_config(IrohClientConfig {
        secret_key: client_sk,
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .expect("start loopback iroh client");

    let stop = Arc::new(AtomicBool::new(false));
    let served = Arc::new(AtomicUsize::new(0));
    let conn_log = Arc::new(Mutex::new(Vec::new()));
    let daemon = spawn_fake_daemon(
        accept,
        Arc::clone(&stop),
        Arc::clone(&served),
        "daemon-rebind",
        Arc::clone(&conn_log),
    );

    let remote = RemoteConfig {
        name: "rebind".into(),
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
        target,
        |_| {},
    );
    wait_for(&sup, |s| s.phase == Phase::Connected);
    let sock = dir.join("rebind.sock");
    hello_and_ping_unix(&sock);
    let initial_conn_id = conn_log
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(name, _)| name == "test-concurrent")
        .map(|(_, id)| *id)
        .expect("initial connection id");

    // Unlink the local socket path while the remote peer is healthy, then kick the supervisor.
    std::fs::remove_file(&sock).expect("unlink local socket");
    sup.kick(true);

    let deadline = Instant::now() + Duration::from_secs(5);
    while (!sock.exists() || sup.status().phase != Phase::Connected) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "local socket was not recreated after unlink");
    wait_for(&sup, |s| s.phase == Phase::Connected);

    // New local clients can connect through the recreated socket on the SAME pooled QUIC connection.
    hello_and_ping_unix(&sock);
    let recreated_conn_id = conn_log
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(name, _)| name == "test-concurrent")
        .map(|(_, id)| *id)
        .expect("recreated connection id");
    assert_eq!(
        recreated_conn_id, initial_conn_id,
        "recreating missing local socket must reuse the healthy pooled QUIC connection"
    );

    drop(sup);
    stop.store(true, Ordering::Release);
    client.shutdown();
    server.shutdown();
    daemon.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
