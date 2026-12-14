use std::collections::HashSet;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, UdpSocket};
use std::os::unix::net::UnixStream;
use std::str::FromStr;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use crossbeam_channel::{RecvTimeoutError, TryRecvError};
use thurm_client::stream::StreamOpener;
use thurm_iroh::{
    EndpointAddr, IrohClient, IrohClientConfig, IrohError, IrohServerConfig, IrohServerHandle,
    IrohTarget, PeerId, PeerMeta, PeerSource, encode_secret_key_hex, generate_secret_key,
    parse_secret_key_base64, parse_secret_key_hex, secret_key_from_bytes,
};

fn assert_rejected_dial(res: Result<UnixStream, IrohError>) {
    match res {
        Err(err) => assert!(
            !matches!(err, IrohError::Timeout),
            "expected explicit rejection error, not timeout: {err:?}"
        ),
        Ok(mut s) => {
            // If `open_bi` raced ahead of the server's `CONNECTION_CLOSE` frame, probing must
            // observe immediate closure/reset — NEVER a read timeout (which would mean the
            // connection silently remained open).
            s.set_read_timeout(Some(Duration::from_secs(2)))
                .expect("set_read_timeout on probe stream");
            let _ = s.write_all(b"probe");
            let mut buf = [0u8; 16];
            let read_res = s.read(&mut buf);
            assert!(
                matches!(read_res, Ok(0))
                    || matches!(
                        read_res,
                        Err(ref e)
                            if !matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
                    ),
                "rejected stream must close without timing out or yielding data: {read_res:?}"
            );
        }
    }
}

fn loopback_server(peers: Vec<PeerMeta>) -> (IrohServerHandle, thurm_iroh::IrohAcceptStream) {
    let cfg = IrohServerConfig {
        secret_key: generate_secret_key(),
        relay_url: None,
        discovery: false,
        disable_relay: true,
        initial_peers: peers,
    };
    IrohServerHandle::start(cfg).expect("start loopback iroh server")
}

fn loopback_client(secret_key: thurm_iroh::SecretKey) -> IrohClient {
    IrohClient::start_with_config(IrohClientConfig {
        secret_key,
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .expect("start loopback iroh client")
}

fn loopback_target(server: &IrohServerHandle) -> IrohTarget {
    IrohTarget::from_endpoint_addr(&server.addr()).expect("target from server addr")
}

#[test]
fn loopback_connect_and_bidirectional_transfer() {
    let client_key = generate_secret_key();
    let client_id = PeerId::from_inner(client_key.public());

    let (server, accept) = loopback_server(vec![PeerMeta {
        id: client_id,
        name: Some("iphone-test".into()),
        source: PeerSource::Paired,
    }]);
    let client = loopback_client(client_key);
    let target = loopback_target(&server);

    let srv_thread = thread::spawn(move || {
        let mut stream = accept
            .accept_timeout(Duration::from_secs(5))
            .expect("accept authorized stream");
        assert_eq!(stream.peer_id(), client_id);
        assert_eq!(stream.peer_name(), Some("iphone-test"));
        assert!(!stream.is_connection_closed());

        let mut buf = [0u8; 11];
        stream.read_exact(&mut buf).expect("server read");
        assert_eq!(&buf, b"hello-iroh!");
        stream.write_all(b"pong-iroh!").expect("server write");
        stream.flush().expect("server flush");
    });

    let mut cli_stream = client
        .open_stream(&target, Duration::from_secs(5))
        .expect("client open_stream");
    cli_stream.write_all(b"hello-iroh!").expect("client write");
    cli_stream.flush().expect("client flush");

    let mut reply = [0u8; 10];
    cli_stream.read_exact(&mut reply).expect("client read");
    assert_eq!(&reply, b"pong-iroh!");

    srv_thread.join().expect("server thread");
    client.shutdown();
    server.shutdown();
}

#[test]
fn concurrent_multiplexed_streams_via_stream_opener() {
    let client_key = generate_secret_key();
    let client_id = PeerId::from_inner(client_key.public());

    let (server, accept) = loopback_server(vec![PeerMeta {
        id: client_id,
        name: Some("laptop".into()),
        source: PeerSource::Config,
    }]);
    let client = loopback_client(client_key);
    let opener: Arc<dyn StreamOpener> = client.opener(loopback_target(&server));

    const STREAM_COUNT: usize = 6;
    let srv_thread = thread::spawn(move || {
        let mut workers = Vec::new();
        let mut conn_ids = HashSet::new();
        for _ in 0..STREAM_COUNT {
            let mut s = accept
                .accept_timeout(Duration::from_secs(5))
                .expect("accept multiplexed stream");
            conn_ids.insert(s.connection_id().expect("live connection id"));
            workers.push(thread::spawn(move || {
                let mut msg = [0u8; 16];
                s.read_exact(&mut msg).expect("srv read");
                s.write_all(&msg).expect("srv echo");
            }));
        }
        for w in workers {
            w.join().expect("srv worker");
        }
        assert_eq!(
            conn_ids.len(),
            1,
            "all concurrent streams to the same peer must multiplex onto one QUIC connection: {conn_ids:?}"
        );
    });

    let mut cli_threads = Vec::new();
    for i in 0..STREAM_COUNT {
        let opener = Arc::clone(&opener);
        cli_threads.push(thread::spawn(move || {
            let mut s = opener
                .open_raw(Duration::from_secs(5))
                .expect("open_raw stream");
            let payload = format!("stream-msg-{i:05}");
            assert_eq!(payload.len(), 16);
            s.write_all(payload.as_bytes()).expect("cli write");
            let mut echoed = [0u8; 16];
            s.read_exact(&mut echoed).expect("cli read");
            assert_eq!(echoed.as_slice(), payload.as_bytes());
        }));
    }

    for t in cli_threads {
        t.join().expect("cli thread");
    }
    srv_thread.join().expect("srv thread");
    client.shutdown();
    server.shutdown();
}

#[test]
fn unauthorized_peer_is_rejected_before_accept() {
    let rogue_key = generate_secret_key();
    let (server, accept) = loopback_server(vec![]);
    let rogue = loopback_client(rogue_key);
    let target = loopback_target(&server);

    // EndpointHooks::after_handshake rejects the rogue peer before accept() ever yields it.
    assert_rejected_dial(rogue.open_stream(&target, Duration::from_secs(3)));

    assert!(
        accept.accept_timeout(Duration::from_millis(250)).is_err(),
        "unauthorized peer must never reach IrohAcceptStream"
    );

    rogue.shutdown();
    server.shutdown();
}

#[test]
fn revoke_peer_and_revoke_named_drop_active_streams_and_block_reconnect() {
    // Part A: revoke_peer wakes blocked read immediately with EOF and blocks reconnect.
    let key_a = generate_secret_key();
    let id_a = PeerId::from_inner(key_a.public());
    let key_b = generate_secret_key();
    let id_b = PeerId::from_inner(key_b.public());

    let (server, accept) = loopback_server(vec![
        PeerMeta {
            id: id_a,
            name: Some("phone-a".into()),
            source: PeerSource::Paired,
        },
        PeerMeta {
            id: id_b,
            name: Some("phone-b".into()),
            source: PeerSource::Paired,
        },
    ]);
    let client_a = loopback_client(key_a);
    let client_b = loopback_client(key_b);
    let target = loopback_target(&server);

    // Open active stream for peer A.
    let mut cli_a = client_a
        .open_stream(&target, Duration::from_secs(5))
        .expect("open A");
    cli_a.write_all(b"hi-a").expect("write A");
    let mut srv_a = accept
        .accept_timeout(Duration::from_secs(5))
        .expect("accept A");
    let mut init_a = [0u8; 4];
    srv_a.read_exact(&mut init_a).expect("read init A");
    assert_eq!(&init_a, b"hi-a");

    // Block reader thread on srv_a with a bounded read timeout, then revoke peer A.
    srv_a
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set_read_timeout A");
    let reader_a = thread::spawn(move || {
        let mut buf = [0u8; 32];
        let start = Instant::now();
        let n = srv_a.read(&mut buf).expect("blocked read returns EOF");
        (n, start.elapsed(), srv_a.is_connection_closed())
    });
    thread::sleep(Duration::from_millis(50));
    let closed_count = server.revoke_peer(&id_a);
    assert!(closed_count >= 1, "expected >=1 active connection closed");

    let (n, elapsed, conn_closed) = reader_a.join().expect("reader A");
    assert_eq!(n, 0, "revoked stream must wake with EOF");
    assert!(
        elapsed < Duration::from_secs(2),
        "revocation took too long: {elapsed:?}"
    );
    assert!(conn_closed);

    // Reconnect attempt from revoked peer A after clearing its pooled connection must fail
    // explicitly and never appear on accept.
    client_a.disconnect_peer(&server.endpoint_id());
    thread::sleep(Duration::from_millis(50));
    assert_rejected_dial(client_a.open_stream(&target, Duration::from_secs(3)));
    assert!(
        accept.accept_timeout(Duration::from_millis(250)).is_err(),
        "revoked peer A must not be accepted again"
    );

    // Part B: peer B is still allowed; then revoke_named("phone-b") drops B's active stream.
    let mut cli_b = client_b
        .open_stream(&target, Duration::from_secs(5))
        .expect("open B");
    cli_b.write_all(b"hi-b").expect("write B");
    let mut srv_b = accept
        .accept_timeout(Duration::from_secs(5))
        .expect("accept B");
    let mut init_b = [0u8; 4];
    srv_b.read_exact(&mut init_b).expect("read init B");
    assert_eq!(&init_b, b"hi-b");

    srv_b
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set_read_timeout B");
    let reader_b = thread::spawn(move || {
        let mut buf = [0u8; 32];
        let n = srv_b.read(&mut buf).expect("blocked read B EOF");
        (n, srv_b.is_connection_closed())
    });
    thread::sleep(Duration::from_millis(50));
    let revoked = server.revoke_named("phone-b");
    assert_eq!(revoked, vec![id_b]);

    let (n_b, closed_b) = reader_b.join().expect("reader B");
    assert_eq!(n_b, 0);
    assert!(closed_b);

    client_a.shutdown();
    client_b.shutdown();
    server.shutdown();
}

#[test]
fn iroh_stream_try_clone_timeouts_and_shutdown() {
    let client_key = generate_secret_key();
    let client_id = PeerId::from_inner(client_key.public());

    let (server, accept) = loopback_server(vec![PeerMeta {
        id: client_id,
        name: None,
        source: PeerSource::Config,
    }]);
    let client = loopback_client(client_key);
    let target = loopback_target(&server);

    let mut cli = client
        .open_stream(&target, Duration::from_secs(5))
        .expect("open");
    cli.write_all(b"x").expect("kick stream");

    let mut srv = accept
        .accept_timeout(Duration::from_secs(5))
        .expect("accept");
    let mut first = [0u8; 1];
    srv.read_exact(&mut first).expect("read kick");

    // Read timeout fires when peer is silent.
    srv.set_read_timeout(Some(Duration::from_millis(80)))
        .expect("set_read_timeout");
    srv.set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set_write_timeout");
    let mut buf = [0u8; 8];
    let err = srv.read(&mut buf).unwrap_err();
    assert!(
        matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        "unexpected timeout error: {err:?}"
    );
    srv.set_read_timeout(None).expect("clear read timeout");

    // try_clone supports concurrent reader + writer handles.
    let mut srv_writer = srv.try_clone().expect("try_clone");
    assert_eq!(srv_writer.peer_id(), client_id);
    srv_writer.write_all(b"from-clone").expect("clone write");
    let mut got = [0u8; 10];
    cli.read_exact(&mut got).expect("cli read");
    assert_eq!(&got, b"from-clone");

    // shutdown(Shutdown::Both) closes the bridged stream cleanly.
    srv_writer.shutdown(Shutdown::Both).expect("shutdown");
    let mut eof_buf = [0u8; 8];
    assert_eq!(cli.read(&mut eof_buf).expect("cli EOF"), 0);

    client.shutdown();
    server.shutdown();
}

#[test]
fn server_shutdown_and_client_disconnect_peer() {
    let client_key = generate_secret_key();
    let client_id = PeerId::from_inner(client_key.public());

    let (server, accept) = loopback_server(vec![PeerMeta {
        id: client_id,
        name: Some("dev".into()),
        source: PeerSource::Config,
    }]);
    let client = loopback_client(client_key);
    let target = loopback_target(&server);

    // First stream succeeds.
    let mut s1 = client
        .open_stream(&target, Duration::from_secs(5))
        .expect("open 1");
    s1.write_all(b"1").unwrap();
    let mut a1 = accept.accept_timeout(Duration::from_secs(5)).unwrap();
    let mut b1 = [0u8; 1];
    a1.read_exact(&mut b1).unwrap();
    assert_eq!(&b1, b"1");

    // disconnect_peer closes the original pooled connection; next open_stream reconnects cleanly.
    a1.set_read_timeout(Some(Duration::from_secs(3)))
        .expect("set_read_timeout a1");
    let orig_conn_id = a1.connection_id().expect("a1 conn id");
    client.disconnect_peer(&server.endpoint_id());

    let mut eof_buf = [0u8; 8];
    assert_eq!(
        a1.read(&mut eof_buf).expect("a1 wakes with EOF on disconnect_peer"),
        0
    );
    assert!(
        a1.is_connection_closed(),
        "disconnect_peer must close the original QUIC connection"
    );

    let mut s2 = client
        .open_stream(&target, Duration::from_secs(5))
        .expect("open 2 after disconnect_peer");
    s2.write_all(b"2").unwrap();
    let mut a2 = accept.accept_timeout(Duration::from_secs(5)).unwrap();
    assert_ne!(
        a2.connection_id(),
        Some(orig_conn_id),
        "reconnected stream should run on a new QUIC connection"
    );
    let mut b2 = [0u8; 1];
    a2.read_exact(&mut b2).unwrap();
    assert_eq!(&b2, b"2");

    // Server shutdown terminates accept() cleanly with None and is idempotent.
    server.shutdown();
    server.shutdown();
    assert_eq!(
        accept.accept_timeout(Duration::from_secs(2)).unwrap_err(),
        RecvTimeoutError::Disconnected
    );
    assert!(accept.accept().is_none());

    client.shutdown();
    client.shutdown();
}

#[test]
fn peer_id_target_and_secret_key_validation_edge_cases() {
    // Valid key roundtrips through hex, base64, and PeerId string forms.
    let sk = generate_secret_key();
    let hex_sk = encode_secret_key_hex(&sk);
    assert_eq!(hex_sk.len(), 64);
    assert_eq!(parse_secret_key_hex(&hex_sk).unwrap().to_bytes(), sk.to_bytes());

    let b64_sk = base64::engine::general_purpose::STANDARD.encode(sk.to_bytes());
    assert_eq!(
        parse_secret_key_base64(&b64_sk).unwrap().to_bytes(),
        sk.to_bytes()
    );
    assert_eq!(
        secret_key_from_bytes(sk.to_bytes()).unwrap().to_bytes(),
        sk.to_bytes()
    );

    // Zero secret keys and invalid encodings are rejected without leaking material.
    assert!(secret_key_from_bytes([0u8; 32]).is_err());
    assert!(parse_secret_key_hex(&"0".repeat(64)).is_err());
    assert!(parse_secret_key_hex("short").is_err());
    assert!(parse_secret_key_hex(&"z".repeat(64)).is_err());
    assert!(parse_secret_key_base64("not!base64").is_err());
    let zero_b64 = base64::engine::general_purpose::STANDARD.encode([0u8; 32]);
    assert!(parse_secret_key_base64(&zero_b64).is_err());

    // PeerId parsing and bytes validation.
    let id = PeerId::from_inner(sk.public());
    let id_str = id.to_string();
    assert_eq!(PeerId::from_str(&id_str).unwrap(), id);
    assert_eq!(PeerId::from_bytes(id.as_bytes()).unwrap(), id);
    assert!(PeerId::from_bytes(&[0u8; 32]).is_err());
    assert!(PeerId::from_str(&id_str.to_ascii_uppercase()).is_err());
    assert!(PeerId::from_str("not-a-peer-id").is_err());

    // IrohTarget relay URL validation.
    let target = IrohTarget::new(id, Some("https://relay.example.com")).unwrap();
    assert_eq!(target.endpoint_id(), id);
    assert_eq!(target.relay_url(), Some("https://relay.example.com"));
    assert!(IrohTarget::new(id, None).is_ok());
    assert!(IrohTarget::new(id, Some("http://relay.example.com")).is_err());
    assert!(IrohTarget::new(id, Some("https://user@relay.example.com")).is_err());
    assert!(IrohTarget::new(id, Some("https://relay.example.com?x=1")).is_err());
    assert!(IrohTarget::new(id, Some("https://relay.example.com#frag")).is_err());
}

#[test]
fn allow_peer_and_set_peers_update_live_connections() {
    let client_key = generate_secret_key();
    let client_id = PeerId::from_inner(client_key.public());

    let (server, accept) = loopback_server(vec![]);
    let client = loopback_client(client_key);
    let target = loopback_target(&server);

    // Dynamically allow the peer and verify connection succeeds.
    server.allow_peer(PeerMeta {
        id: client_id,
        name: Some("tablet".into()),
        source: PeerSource::Paired,
    });

    let mut cli = client
        .open_stream(&target, Duration::from_secs(5))
        .expect("open after allow_peer");
    cli.write_all(b"ping").unwrap();
    let mut srv = accept.accept_timeout(Duration::from_secs(5)).unwrap();
    let mut buf = [0u8; 4];
    srv.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ping");
    assert_eq!(srv.peer_name(), Some("tablet"));

    // Replacing allowlist without client_id immediately closes active stream.
    srv.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set_read_timeout srv");
    let reader = thread::spawn(move || {
        let mut out = [0u8; 16];
        srv.read(&mut out).expect("EOF on set_peers removal")
    });
    thread::sleep(Duration::from_millis(50));
    server.set_peers(vec![]);
    assert_eq!(reader.join().unwrap(), 0);

    client.shutdown();
    server.shutdown();
}

#[test]
fn queued_stream_is_discarded_when_peer_is_revoked_before_accept() {
    let client_key = generate_secret_key();
    let client_id = PeerId::from_inner(client_key.public());
    let (server, accept) = loopback_server(vec![PeerMeta {
        id: client_id,
        name: Some("queued-peer".into()),
        source: PeerSource::Paired,
    }]);
    let client = loopback_client(client_key);
    let target = loopback_target(&server);

    // Open a stream and write bytes so the server accepts the QUIC stream into the accept channel,
    // without consuming it from `IrohAcceptStream` yet.
    let mut cli = client
        .open_stream(&target, Duration::from_secs(5))
        .expect("open queued stream");
    cli.write_all(b"queued").expect("write queued");
    thread::sleep(Duration::from_millis(100));

    // Revoke the peer BEFORE the daemon calls accept().
    let closed = server.revoke_peer(&client_id);
    assert!(closed >= 1);

    // Both try_accept() and accept_timeout() must discard the revoked queued stream.
    assert!(matches!(accept.try_accept(), Err(TryRecvError::Empty)));
    assert_eq!(
        accept.accept_timeout(Duration::from_millis(200)).unwrap_err(),
        RecvTimeoutError::Timeout
    );

    client.shutdown();
    server.shutdown();
}

#[test]
fn drop_client_and_server_inside_tokio_runtime_does_not_panic() {
    // Multi-threaded Tokio runtime: dropping on both block_on and a spawned worker task must not panic.
    let (server_mt, _accept_mt) = loopback_server(vec![]);
    let client_mt = loopback_client(generate_secret_key());
    let mt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    mt.block_on(async move {
        tokio::spawn(async move {
            drop(client_mt);
            drop(server_mt);
        })
        .await
        .expect("drop on multi-thread worker must not panic");
    });

    // Current-thread Tokio runtime: dropping directly inside block_on must not panic.
    let (server_ct, _accept_ct) = loopback_server(vec![]);
    let client_ct = loopback_client(generate_secret_key());
    let ct = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    ct.block_on(async move {
        drop(client_ct);
        drop(server_ct);
    });
}

#[test]
fn client_shutdown_does_not_wait_for_inflight_dial() {
    let client = loopback_client(generate_secret_key());
    // Reserve an unused loopback UDP port (nothing listens on it after drop).
    let dead_addr = {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.local_addr().unwrap()
    };
    let unreachable_peer = PeerId::from_inner(generate_secret_key().public());
    let unreachable_target = IrohTarget::new(unreachable_peer, None)
        .unwrap()
        .with_direct_addrs([dead_addr]);

    let cli_clone = client.clone();
    let dial_thread = thread::spawn(move || {
        let start = Instant::now();
        let res = cli_clone.open_stream(&unreachable_target, Duration::from_secs(30));
        (res, start.elapsed())
    });

    // Let the dial enter `slot.lock().await` and start `endpoint.connect(...)`.
    thread::sleep(Duration::from_millis(100));

    let shutdown_start = Instant::now();
    client.shutdown();
    let shutdown_elapsed = shutdown_start.elapsed();
    assert!(
        shutdown_elapsed < Duration::from_secs(3),
        "client.shutdown() stalled on an in-flight dial: {shutdown_elapsed:?}"
    );

    let (dial_res, dial_elapsed) = dial_thread.join().expect("dial thread");
    assert!(
        matches!(dial_res, Err(IrohError::Closed | IrohError::Connect(_))),
        "expected cancelled/closed dial error, got {dial_res:?}"
    );
    assert!(
        dial_elapsed < Duration::from_secs(3),
        "in-flight dial was not cancelled promptly on shutdown: {dial_elapsed:?}"
    );
}

#[test]
fn from_endpoint_addr_preserves_multiple_relay_hints_and_matches_iroh_relay_parser() {
    let sk = generate_secret_key();
    let id = PeerId::from_inner(sk.public());
    let r1: iroh::RelayUrl = "https://relay1.example.com/".parse().unwrap();
    let r2: iroh::RelayUrl = "https://relay2.example.com:8443/prefix/".parse().unwrap();
    let addr = EndpointAddr::new(sk.public())
        .with_relay_url(r1.clone())
        .with_relay_url(r2.clone());

    let target = IrohTarget::from_endpoint_addr(&addr).expect("preserve all relay hints");
    assert_eq!(target.endpoint_id(), id);
    assert_eq!(target.relay_urls().len(), 2);
    assert!(target.relay_urls().contains(&r1.to_string()));
    assert!(target.relay_urls().contains(&r2.to_string()));
    assert_eq!(target.relay_url(), target.relay_urls().first().map(String::as_str));

    let roundtripped = target.to_endpoint_addr();
    let rt_relays: HashSet<iroh::RelayUrl> = roundtripped.relay_urls().cloned().collect();
    assert_eq!(rt_relays.len(), 2);
    assert!(rt_relays.contains(&r1));
    assert!(rt_relays.contains(&r2));

    // Config-time validator and dial-time `iroh::RelayUrl::from_str` agree on valid and invalid hosts.
    for valid in [
        "https://relay.example.com",
        "https://relay.example.com.",
        "https://relay.example.com:8443/prefix",
        "https://192.0.2.1:8443",
        "https://[2001:db8::1]:443",
    ] {
        let normalized = thurm_config::validate_iroh_relay_url(valid)
            .unwrap_or_else(|e| panic!("expected config valid for {valid}: {e}"));
        assert!(
            normalized.parse::<iroh::RelayUrl>().is_ok(),
            "iroh::RelayUrl rejected config-valid URL {normalized:?}"
        );
        assert!(IrohTarget::new(id, Some(valid)).is_ok());
    }

    for invalid in [
        "https://999.999.999.999",
        "https://1.2.3.4.5",
        "https://foo.123",
        "https://0x10",
        "https://0177.0.0.1",
        "https://127.0.0.1.",
        "https://xn--",
        "https://xn--invalid---.example.com",
    ] {
        assert!(
            thurm_config::validate_iroh_relay_url(invalid).is_err(),
            "expected config validator to reject {invalid:?}"
        );
        assert!(
            IrohTarget::new(id, Some(invalid)).is_err(),
            "expected IrohTarget::new to reject {invalid:?}"
        );
    }
}

#[test]
fn detach_peer_keeps_existing_stream_alive_while_next_dial_reconnects() {
    let client_key = generate_secret_key();
    let client_id = PeerId::from_inner(client_key.public());
    let (server, accept) = loopback_server(vec![PeerMeta {
        id: client_id,
        name: Some("detach-peer".into()),
        source: PeerSource::Paired,
    }]);
    let client = loopback_client(client_key);
    let target = loopback_target(&server);

    let mut cli1 = client
        .open_stream(&target, Duration::from_secs(5))
        .expect("open stream 1");
    cli1.write_all(b"one").unwrap();
    let mut srv1 = accept.accept_timeout(Duration::from_secs(5)).unwrap();
    let mut buf = [0u8; 3];
    srv1.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"one");

    // Detach removes the pool slot without closing the active QUIC connection.
    client.detach_peer(&target.endpoint_id());

    // Stream 1 must remain fully functional after detach_peer.
    cli1.write_all(b"two").unwrap();
    srv1.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"two");
    srv1.write_all(b"ack").unwrap();
    cli1.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ack");

    // A subsequent dial must open cleanly on a fresh pooled connection while stream 1 stays live.
    let mut cli2 = client
        .open_stream(&target, Duration::from_secs(5))
        .expect("open stream 2 after detach");
    cli2.write_all(b"new").unwrap();
    let mut srv2 = accept.accept_timeout(Duration::from_secs(5)).unwrap();
    srv2.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"new");

    // Stream 1 still works concurrently with the new connection.
    cli1.write_all(b"end").unwrap();
    srv1.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"end");

    drop(cli1);
    drop(cli2);
    drop(srv1);
    drop(srv2);
    client.shutdown();
    server.shutdown();
}

#[test]
fn old_stream_opener_after_detach_cannot_repopulate_slot_for_new_relay_target() {
    let client_key = generate_secret_key();
    let client_id = PeerId::from_inner(client_key.public());
    let (server, accept) = loopback_server(vec![PeerMeta {
        id: client_id,
        name: Some("route-refresh".into()),
        source: PeerSource::Paired,
    }]);
    let client = loopback_client(client_key);

    let direct_addrs: Vec<_> = server.addr().ip_addrs().copied().collect();
    let target_old = IrohTarget::new(server.endpoint_id(), Some("https://relay-a.example.com"))
        .unwrap()
        .with_direct_addrs(direct_addrs.iter().copied());
    let target_new = IrohTarget::new(server.endpoint_id(), Some("https://relay-b.example.com"))
        .unwrap()
        .with_direct_addrs(direct_addrs);

    let old_opener = client.opener(target_old.clone());

    // 1. Primary stream opens on the old relay target.
    let mut cli1 = client
        .open_stream(&target_old, Duration::from_secs(5))
        .expect("open primary on old target");
    cli1.write_all(b"p01").unwrap();
    let mut srv1 = accept.accept_timeout(Duration::from_secs(5)).unwrap();
    let mut buf = [0u8; 3];
    srv1.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"p01");
    let conn_id_1 = srv1.connection_id().expect("conn_id_1");

    // 2. Relay edit calls detach_peer (leaving existing stream alive).
    client.detach_peer(&server.endpoint_id());

    // 3. Before the replacement primary connects on target_new, the old session's StreamOpener
    //    opens a secondary stream (e.g., port forward / transfer) with target_old.
    let mut cli_old_sec = old_opener
        .open_raw(Duration::from_secs(5))
        .expect("open secondary on old target after detach");
    cli_old_sec.write_all(b"sec").unwrap();
    let mut srv_old_sec = accept.accept_timeout(Duration::from_secs(5)).unwrap();
    srv_old_sec.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"sec");
    let conn_id_old_sec = srv_old_sec.connection_id().expect("conn_id_old_sec");
    assert_ne!(
        conn_id_old_sec, conn_id_1,
        "secondary open after detach dials its own connection for target_old"
    );

    // 4. Now the replacement primary connects with target_new (different relay hint).
    //    It MUST dial a brand-new connection and NOT reuse target_old's repopulated pool slot!
    let mut cli_new = client
        .open_stream(&target_new, Duration::from_secs(5))
        .expect("open primary on new target");
    cli_new.write_all(b"new").unwrap();
    let mut srv_new = accept.accept_timeout(Duration::from_secs(5)).unwrap();
    srv_new.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"new");
    let conn_id_new = srv_new.connection_id().expect("conn_id_new");
    assert_ne!(
        conn_id_new, conn_id_1,
        "new relay target must not reuse pre-detach connection"
    );
    assert_ne!(
        conn_id_new, conn_id_old_sec,
        "old StreamOpener repopulating target_old must NOT supply the connection for target_new"
    );

    // 5. Original stream on conn_id_1 still works uninterrupted.
    cli1.write_all(b"ok!").unwrap();
    srv1.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ok!");

    drop(cli1);
    drop(cli_old_sec);
    drop(cli_new);
    drop(srv1);
    drop(srv_old_sec);
    drop(srv_new);
    client.shutdown();
    server.shutdown();
}

fn negotiated_kx(conn: &iroh::endpoint::Connection) -> Option<rustls::NamedGroup> {
    conn.handshake_data()
        .and_then(|d| d.downcast::<noq::crypto::rustls::HandshakeData>().ok())
        .and_then(|d| d.negotiated_key_exchange_group)
}

fn kx_provider(
    kx_groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
) -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::CryptoProvider {
        kx_groups,
        ..rustls::crypto::aws_lc_rs::default_provider()
    })
}

fn assert_server_handshakes_with_kx(
    provider: Arc<rustls::crypto::CryptoProvider>,
    expected_kx: rustls::NamedGroup,
) {
    let client_key = generate_secret_key();
    let client_id = PeerId::from_inner(client_key.public());
    let (server, accept) = loopback_server(vec![PeerMeta {
        id: client_id,
        name: Some("kx-client".into()),
        source: PeerSource::Paired,
    }]);
    let server_addr = server.addr();

    let srv_thread = thread::spawn(move || {
        let mut stream = accept
            .accept_timeout(Duration::from_secs(5))
            .expect("server accepts stream with restricted client kx");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set write timeout");
        assert_eq!(stream.peer_id(), client_id);
        let mut buf = [0u8; 8];
        stream.read_exact(&mut buf).expect("server read");
        assert_eq!(&buf, b"kx-hello");
        stream.write_all(b"kx-reply").expect("server write");
        stream.flush().expect("server flush");
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build test tokio runtime");
    rt.block_on(async move {
        let raw_client = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .secret_key(client_key)
            .crypto_provider(provider)
            .bind()
            .await
            .expect("bind raw client endpoint");

        let conn = raw_client
            .connect(server_addr, thurm_iroh::ALPN)
            .await
            .expect("raw client connects to IrohServerHandle");
        assert_eq!(
            negotiated_kx(&conn),
            Some(expected_kx),
            "IrohServerHandle negotiated unexpected TLS key exchange group"
        );
        let (mut send, mut recv) = conn.open_bi().await.expect("open_bi");
        send.write_all(b"kx-hello").await.expect("client write");
        send.finish().expect("client finish");
        let mut reply = [0u8; 8];
        tokio::time::timeout(Duration::from_secs(5), recv.read_exact(&mut reply))
            .await
            .expect("client read timeout")
            .expect("client read");
        assert_eq!(&reply, b"kx-reply");
        raw_client.close().await;
    });

    srv_thread.join().expect("server thread");
    server.shutdown();
}

fn assert_client_handshakes_with_kx(
    provider: Arc<rustls::crypto::CryptoProvider>,
    expected_kx: rustls::NamedGroup,
) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("build test tokio runtime");

    let (raw_server, server_addr) = rt.block_on(async move {
        let ep = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .secret_key(generate_secret_key())
            .alpns(vec![thurm_iroh::ALPN.to_vec()])
            .crypto_provider(provider)
            .bind()
            .await
            .expect("bind raw server endpoint");
        let addr = ep.addr();
        (ep, addr)
    });

    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let srv_ep = raw_server.clone();
    let srv_task = rt.spawn(async move {
        let incoming = srv_ep.accept().await.expect("incoming connection");
        let conn = incoming.await.expect("complete handshake with IrohClient");
        assert_eq!(
            negotiated_kx(&conn),
            Some(expected_kx),
            "IrohClient negotiated unexpected TLS key exchange group"
        );
        let (mut send, mut recv) = conn.accept_bi().await.expect("accept_bi");
        let mut buf = [0u8; 8];
        tokio::time::timeout(Duration::from_secs(5), recv.read_exact(&mut buf))
            .await
            .expect("raw server read timeout")
            .expect("raw server read");
        assert_eq!(&buf, b"kx-hello");
        send.write_all(b"kx-reply").await.expect("raw server write");
        send.finish().expect("raw server finish");
        let _ = done_rx.await;
    });

    let client = loopback_client(generate_secret_key());
    let target = IrohTarget::from_endpoint_addr(&server_addr).expect("target from raw server");
    let mut cli_stream = client
        .open_stream(&target, Duration::from_secs(5))
        .expect("IrohClient connects to restricted server");
    cli_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    cli_stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");
    cli_stream.write_all(b"kx-hello").expect("client write");
    cli_stream.flush().expect("client flush");
    let mut reply = [0u8; 8];
    cli_stream.read_exact(&mut reply).expect("client read");
    assert_eq!(&reply, b"kx-reply");
    drop(cli_stream);

    let _ = done_tx.send(());
    client.shutdown();
    rt.block_on(async move {
        srv_task.await.expect("raw server task");
        raw_server.close().await;
    });
}

#[test]
fn post_quantum_x25519_mlkem768_preferred_and_interop_with_classical_x25519() {
    assert_eq!(
        iroh::tls::default_provider()
            .kx_groups
            .first()
            .map(|g| g.name()),
        Some(rustls::NamedGroup::X25519MLKEM768),
        "iroh default TLS provider must prefer X25519MLKEM768"
    );

    let default_provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let pq_only = kx_provider(vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768]);
    let classical_only = kx_provider(vec![rustls::crypto::aws_lc_rs::kx_group::X25519]);
    let classical_first_dual = kx_provider(vec![
        rustls::crypto::aws_lc_rs::kx_group::X25519,
        rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768,
    ]);

    // When both hybrid PQ and classical groups are available, both IrohServerHandle and
    // IrohClient negotiate X25519MLKEM768. Even against a server listing classical X25519 first,
    // IrohClient's client preference negotiates X25519MLKEM768.
    assert_server_handshakes_with_kx(
        Arc::clone(&default_provider),
        rustls::NamedGroup::X25519MLKEM768,
    );
    assert_client_handshakes_with_kx(default_provider, rustls::NamedGroup::X25519MLKEM768);
    assert_client_handshakes_with_kx(classical_first_dual, rustls::NamedGroup::X25519MLKEM768);

    // Single-group peers verify strict PQ negotiation and classical X25519 fallback interop.
    assert_server_handshakes_with_kx(Arc::clone(&pq_only), rustls::NamedGroup::X25519MLKEM768);
    assert_client_handshakes_with_kx(pq_only, rustls::NamedGroup::X25519MLKEM768);
    assert_server_handshakes_with_kx(Arc::clone(&classical_only), rustls::NamedGroup::X25519);
    assert_client_handshakes_with_kx(classical_only, rustls::NamedGroup::X25519);
}

#[test]
fn open_stream_detailed_tokens_detach_and_exclude_preserve_replacements_and_siblings() {
    let client_key = generate_secret_key();
    let client_id = PeerId::from_inner(client_key.public());
    let (server, accept) = loopback_server(vec![PeerMeta {
        id: client_id,
        name: Some("reuse-test".into()),
        source: PeerSource::Paired,
    }]);
    let client = loopback_client(client_key);
    let target = loopback_target(&server);
    let server_id = server.endpoint_id();

    assert!(!client.is_closed());

    let srv_thread = thread::spawn(move || {
        // Streams 1..=6 are short ping/pong; stream 3 stays open across stream 4 to prove
        // `detach_connection` does not close live sibling streams.
        let echo_once = |s: &mut thurm_iroh::IrohStream| {
            let mut b = [0u8; 4];
            s.read_exact(&mut b).expect("read ping");
            s.write_all(b"pong").expect("write pong");
            s.flush().expect("flush pong");
        };

        let mut s1 = accept.accept_timeout(Duration::from_secs(5)).expect("accept s1");
        echo_once(&mut s1);
        drop(s1);

        let mut s2 = accept.accept_timeout(Duration::from_secs(5)).expect("accept s2");
        echo_once(&mut s2);
        drop(s2);

        // s3 stays alive while s4 is opened on a fresh QUIC connection after detach_connection.
        let mut s3 = accept.accept_timeout(Duration::from_secs(5)).expect("accept s3");
        echo_once(&mut s3);

        let mut s4 = accept.accept_timeout(Duration::from_secs(5)).expect("accept s4");
        assert_ne!(s4.connection_id(), s3.connection_id());
        echo_once(&mut s4);
        drop(s4);

        // Second exchange on s3 proves sibling stream survived detach_connection.
        echo_once(&mut s3);
        drop(s3);

        // s5 excludes s4's connection token under the slot lock -> fresh connection.
        let mut s5 = accept.accept_timeout(Duration::from_secs(5)).expect("accept s5");
        let s5_conn = s5.connection_id();
        echo_once(&mut s5);
        drop(s5);

        // s6 excludes an obsolete token -> preserves and reuses s5's connection.
        let mut s6 = accept.accept_timeout(Duration::from_secs(5)).expect("accept s6");
        assert_eq!(s6.connection_id(), s5_conn);
        echo_once(&mut s6);
        drop(s6);
    });

    let mut reply = [0u8; 4];

    // 1. First dial creates a fresh QUIC connection.
    let mut first = client
        .open_stream_detailed_with_cancel(&target, Duration::from_secs(5), std::future::pending())
        .expect("open first stream");
    assert!(!first.reused_connection);
    first.stream.write_all(b"one1").unwrap();
    first.stream.flush().unwrap();
    first.stream.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"pong");
    drop(first.stream);

    // 2. Second dial reuses the pooled QUIC connection with the same token.
    let mut second = client
        .open_stream_detailed_with_cancel(&target, Duration::from_secs(5), std::future::pending())
        .expect("open second stream");
    assert!(second.reused_connection);
    assert_eq!(second.connection_token, first.connection_token);
    second.stream.write_all(b"two2").unwrap();
    second.stream.flush().unwrap();
    second.stream.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"pong");
    drop(second.stream);

    // 3. Evicting the matching token forces the next dial to open a fresh connection with a
    // distinct monotonic token.
    assert!(client.disconnect_connection(&server_id, first.connection_token));
    let mut third = client
        .open_stream_detailed_with_cancel(&target, Duration::from_secs(5), std::future::pending())
        .expect("open third stream after eviction");
    assert!(!third.reused_connection);
    assert_ne!(third.connection_token, first.connection_token);
    third.stream.write_all(b"thr3").unwrap();
    third.stream.flush().unwrap();
    third.stream.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"pong");

    // 4. An obsolete token can never evict or detach the replacement connection.
    assert!(!client.disconnect_connection(&server_id, first.connection_token));
    assert!(!client.detach_connection(&server_id, first.connection_token));

    // 5. Detaching third's token forces a fresh connection for fourth WITHOUT closing third's
    // active sibling stream.
    assert!(client.detach_connection(&server_id, third.connection_token));
    let mut fourth = client
        .open_stream_detailed_with_cancel(&target, Duration::from_secs(5), std::future::pending())
        .expect("open fourth stream after detach");
    assert!(!fourth.reused_connection);
    assert_ne!(fourth.connection_token, third.connection_token);
    fourth.stream.write_all(b"fou4").unwrap();
    fourth.stream.flush().unwrap();
    fourth.stream.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"pong");
    drop(fourth.stream);

    // Sibling stream `third` still works after detach_connection.
    third.stream.write_all(b"sib3").unwrap();
    third.stream.flush().unwrap();
    third.stream.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"pong");
    drop(third.stream);

    // 6. Excluding fourth's token under the slot lock forces a fresh connection (fifth).
    let mut fifth = client
        .open_stream_detailed_excluding_with_cancel(
            &target,
            Duration::from_secs(5),
            Some(fourth.connection_token),
            std::future::pending(),
        )
        .expect("open fifth stream excluding fourth");
    assert!(!fifth.reused_connection);
    assert_ne!(fifth.connection_token, fourth.connection_token);
    fifth.stream.write_all(b"fiv5").unwrap();
    fifth.stream.flush().unwrap();
    fifth.stream.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"pong");
    drop(fifth.stream);

    // 7. Excluding an obsolete token preserves and reuses the newer replacement (fifth).
    let mut sixth = client
        .open_stream_detailed_excluding_with_cancel(
            &target,
            Duration::from_secs(5),
            Some(first.connection_token),
            std::future::pending(),
        )
        .expect("open sixth stream with stale exclude");
    assert!(sixth.reused_connection);
    assert_eq!(sixth.connection_token, fifth.connection_token);
    sixth.stream.write_all(b"six6").unwrap();
    sixth.stream.flush().unwrap();
    sixth.stream.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"pong");
    drop(sixth.stream);

    srv_thread.join().expect("server thread");
    client.shutdown();
    assert!(client.is_closed());
    server.shutdown();
}
