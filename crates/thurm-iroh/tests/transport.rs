use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::str::FromStr;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use thurm_client::stream::StreamOpener;
use thurm_iroh::{
    IrohClient, IrohClientConfig, IrohServerConfig, IrohServerHandle, IrohTarget, PeerId, PeerMeta,
    PeerSource, encode_secret_key_hex, generate_secret_key, parse_secret_key_base64,
    parse_secret_key_hex, secret_key_from_bytes,
};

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
        for _ in 0..STREAM_COUNT {
            let mut s = accept
                .accept_timeout(Duration::from_secs(5))
                .expect("accept multiplexed stream");
            workers.push(thread::spawn(move || {
                let mut msg = [0u8; 16];
                s.read_exact(&mut msg).expect("srv read");
                s.write_all(&msg).expect("srv echo");
            }));
        }
        for w in workers {
            w.join().expect("srv worker");
        }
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
    let res = rogue.open_stream(&target, Duration::from_secs(3));
    if let Ok(mut s) = res {
        // Even if open_bi raced ahead of the close frame, writing/reading must fail with EOF/error
        // and the server accept queue must remain empty.
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.write_all(b"probe");
        let mut buf = [0u8; 16];
        let read_res = s.read(&mut buf);
        assert!(
            matches!(read_res, Ok(0) | Err(_)),
            "rogue stream must not receive application data: {read_res:?}"
        );
    }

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

    // Block reader thread on srv_a, then revoke peer A.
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

    // Reconnect attempt from revoked peer A must fail and never appear on accept.
    client_a.disconnect_peer(&id_a);
    let _ = client_a.open_stream(&target, Duration::from_secs(2));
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

    // disconnect_peer clears the pooled connection; next open_stream reconnects cleanly.
    client.disconnect_peer(&server.endpoint_id());
    thread::sleep(Duration::from_millis(50));

    let mut s2 = client
        .open_stream(&target, Duration::from_secs(5))
        .expect("open 2 after disconnect_peer");
    s2.write_all(b"2").unwrap();
    let mut a2 = accept.accept_timeout(Duration::from_secs(5)).unwrap();
    let mut b2 = [0u8; 1];
    a2.read_exact(&mut b2).unwrap();
    assert_eq!(&b2, b"2");

    // Server shutdown terminates accept() cleanly and is idempotent.
    server.shutdown();
    server.shutdown();
    assert!(accept.accept_timeout(Duration::from_secs(2)).is_none_or_err());

    client.shutdown();
    client.shutdown();
}

trait AcceptOutcomeExt {
    fn is_none_or_err(&self) -> bool;
}

impl AcceptOutcomeExt for Result<thurm_iroh::IrohStream, crossbeam_channel::RecvTimeoutError> {
    fn is_none_or_err(&self) -> bool {
        self.is_err()
    }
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
