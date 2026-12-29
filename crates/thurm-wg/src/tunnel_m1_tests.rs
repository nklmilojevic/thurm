use super::*;
use crate::config::{
    DEFAULT_MTU, IpCidr, SecretKey, WgConfig, WgEndpoint, WgListenConfig, WgListenPeerConfig,
    WgPeerConfig, WgPeerIdentity,
};
use std::future::Future;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::Arc;
use std::task::{Context, Poll as TaskPoll, Waker as TaskWaker};
use std::time::{Duration, Instant};

fn make_ipv6_pair(mtu: u16) -> (WgTunnel, WgTunnel) {
    let key_a = SecretKey::generate();
    let pub_a = key_a.public_key();
    let key_b = SecretKey::generate();
    let pub_b = key_b.public_key();

    let cfg_b = WgConfig {
        private_key: key_b,
        addresses: vec!["fd00:66::1/64".parse::<IpCidr>().unwrap()],
        mtu,
        dns: vec![],
        peer: WgPeerConfig {
            public_key: pub_a,
            preshared_key: None,
            endpoint: WgEndpoint::Ip("127.0.0.1:1".parse().unwrap()),
            allowed_ips: vec!["fd00:66::2/128".parse::<IpCidr>().unwrap()],
            persistent_keepalive: None,
        },
    };
    let peer_b = WgTunnel::connect(cfg_b).expect("connect v6 peer B");
    let b_udp = peer_b.local_udp_addr();

    let cfg_a = WgConfig {
        private_key: key_a,
        addresses: vec!["fd00:66::2/64".parse::<IpCidr>().unwrap()],
        mtu,
        dns: vec![],
        peer: WgPeerConfig {
            public_key: pub_b,
            preshared_key: None,
            endpoint: WgEndpoint::Ip(b_udp),
            allowed_ips: vec!["fd00:66::1/128".parse::<IpCidr>().unwrap()],
            persistent_keepalive: None,
        },
    };
    let peer_a = WgTunnel::connect(cfg_a).expect("connect v6 peer A");
    (peer_a, peer_b)
}

fn pick_unused_loopback_addr() -> SocketAddr {
    let sock = StdUdpSocket::bind("127.0.0.1:0").expect("ephemeral bind");
    sock.local_addr().expect("local_addr")
}

fn build_ipv4_udp_packet(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = 8 + payload.len();
    let total_len = 20 + udp_len;
    let mut pkt = vec![0u8; total_len];
    pkt[0] = 0x45;
    pkt[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    pkt[8] = 64; // TTL
    pkt[9] = 17; // UDP
    pkt[12..16].copy_from_slice(&src_ip.octets());
    pkt[16..20].copy_from_slice(&dst_ip.octets());
    // IPv4 header checksum
    let mut ip_sum: u32 = 0;
    for chunk in pkt[..20].as_chunks::<2>().0 {
        ip_sum += u32::from(u16::from_be_bytes(*chunk));
    }
    while (ip_sum >> 16) != 0 {
        ip_sum = (ip_sum & 0xffff) + (ip_sum >> 16);
    }
    let ip_cksum = !(ip_sum as u16);
    pkt[10..12].copy_from_slice(&ip_cksum.to_be_bytes());

    // UDP header
    pkt[20..22].copy_from_slice(&src_port.to_be_bytes());
    pkt[22..24].copy_from_slice(&dst_port.to_be_bytes());
    pkt[24..26].copy_from_slice(&(udp_len as u16).to_be_bytes());
    pkt[28..].copy_from_slice(payload);

    // UDP pseudo-header + header + payload checksum
    let mut udp_sum: u32 = 0;
    for chunk in pkt[12..20].as_chunks::<2>().0 {
        udp_sum += u32::from(u16::from_be_bytes(*chunk));
    }
    udp_sum += 17u32;
    udp_sum += udp_len as u32;
    let mut idx = 20;
    while idx + 1 < pkt.len() {
        udp_sum += u32::from(u16::from_be_bytes([pkt[idx], pkt[idx + 1]]));
        idx += 2;
    }
    if idx < pkt.len() {
        udp_sum += u32::from(pkt[idx]) << 8;
    }
    while (udp_sum >> 16) != 0 {
        udp_sum = (udp_sum & 0xffff) + (udp_sum >> 16);
    }
    let udp_cksum = match !(udp_sum as u16) {
        0 => 0xffff,
        c => c,
    };
    pkt[26..28].copy_from_slice(&udp_cksum.to_be_bytes());
    pkt
}

#[tokio::test]
async fn udp_socket_pool_cap_drop_cleanup_and_tcp_isolation() {
    let (peer_a, peer_b) = testing::make_peer_pair(DEFAULT_MTU);

    let mut udp_sockets = Vec::with_capacity(MAX_UDP_SOCKETS);
    for _ in 0..MAX_UDP_SOCKETS {
        udp_sockets.push(peer_a.bind_udp().expect("within MAX_UDP_SOCKETS"));
    }

    // 65th UDP socket must fail with TooManySockets.
    let err = peer_a.bind_udp().expect_err("must enforce MAX_UDP_SOCKETS");
    assert!(matches!(err, WgError::TooManySockets), "got {err:?}");

    // TCP pool is independent of MAX_UDP_SOCKETS: TCP listen + connect must still work!
    let listener = peer_b
        .bind_listener(7001)
        .expect("TCP listener while UDP full");
    let mut client = peer_a
        .connect_tcp("10.66.66.1:7001".parse().unwrap(), Duration::from_secs(5))
        .await
        .expect("TCP dial while UDP full");
    let mut accepted = listener
        .accept_async()
        .await
        .expect("TCP accept while UDP full");
    tokio::io::AsyncWriteExt::write_all(&mut client, b"ping")
        .await
        .unwrap();
    let mut buf = [0u8; 4];
    tokio::io::AsyncReadExt::read_exact(&mut accepted, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf, b"ping");

    // Dropping one WgUdpSocket frees its slot promptly.
    udp_sockets.pop();
    let mut rebound = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match peer_a.bind_udp() {
            Ok(sock) => {
                rebound = Some(sock);
                break;
            }
            Err(WgError::TooManySockets) => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(e) => panic!("unexpected bind_udp error after drop: {e:?}"),
        }
    }
    assert!(
        rebound.is_some(),
        "dropped WgUdpSocket slot was not reclaimed"
    );
}

#[tokio::test]
async fn udp_oversized_datagram_rejected_and_queue_bounds_enforced() {
    let (peer_a, _peer_b) = testing::make_peer_pair(1280);
    let sock_v4 = peer_a
        .connect_udp("10.66.66.1:9000".parse().unwrap())
        .expect("connect_udp v4");

    // IPv4 max UDP payload = 1280 - 28 = 1252.
    let too_big_v4 = vec![0x42u8; 1253];
    let err = sock_v4.send(&too_big_v4).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    let exact_v4 = vec![0x42u8; 1252];
    assert_eq!(sock_v4.send(&exact_v4).await.unwrap(), 1252);

    // IPv6 max UDP payload = 1280 - 48 = 1232.
    let (v6_a, _v6_b) = make_ipv6_pair(1280);
    let sock_v6 = v6_a
        .connect_udp("[fd00:66::1]:9000".parse().unwrap())
        .expect("connect_udp v6");
    let too_big_v6 = vec![0x43u8; 1233];
    let err_v6 = sock_v6.send(&too_big_v6).await.unwrap_err();
    assert_eq!(err_v6.kind(), ErrorKind::InvalidInput);
    assert_eq!(sock_v6.send(&vec![0x43u8; 1232]).await.unwrap(), 1232);

    // Deterministic TX queue bound (UDP_QUEUE_PACKETS = 64) backpressure check without driver drain.
    let poll = mio::Poll::new().unwrap();
    let waker = Arc::new(mio::Waker::new(poll.registry(), WAKE_TOKEN).unwrap());
    let shared = Arc::new(UdpShared::new());
    let alive = Arc::new(AtomicBool::new(true));
    let routing = Arc::new(DriverConfig {
        addresses: vec!["10.66.66.2/24".parse().unwrap()],
        mtu: 1280,
        allowed_ips: vec!["10.66.66.1/32".parse().unwrap()],
    });
    let udp = WgUdpSocket {
        shared: Arc::clone(&shared),
        routing,
        waker,
        tunnel_alive: alive,
        local_port: 50000,
        local_addr: "10.66.66.2:50000".parse().unwrap(),
        connected_peer: Some("10.66.66.1:9000".parse().unwrap()),
    };

    let noop = TaskWaker::noop();
    let mut cx = Context::from_waker(noop);
    for _ in 0..UDP_QUEUE_PACKETS {
        let mut fut = std::pin::pin!(udp.send(b"x"));
        assert!(matches!(fut.as_mut().poll(&mut cx), TaskPoll::Ready(Ok(1))));
    }
    let mut overflow = std::pin::pin!(udp.send(b"overflow"));
    assert!(matches!(overflow.as_mut().poll(&mut cx), TaskPoll::Pending));
    assert!(shared.state.lock().send_waker.is_some());
}

#[tokio::test]
async fn udp_ipv4_ipv6_bidirectional_and_connected_filtering_and_allowed_ips() {
    let (peer_a, peer_b) = testing::make_peer_pair(DEFAULT_MTU);
    let b1 = peer_b.bind_udp().expect("bind b1");
    let b2 = peer_b.bind_udp().expect("bind b2");
    let b1_port = b1.local_addr().unwrap().port();
    let _b2_port = b2.local_addr().unwrap().port();

    // Disallowed targets fail closed.
    for bad in [
        "8.8.8.8:53",
        "[fd00:66::1]:53",
        "0.0.0.0:53",
        "224.0.0.1:53",
        "255.255.255.255:53",
        "[::ffff:255.255.255.255]:53",
    ] {
        let err = peer_a
            .connect_udp(bad.parse().unwrap())
            .err()
            .unwrap_or_else(|| panic!("must reject {bad}"));
        assert!(
            matches!(err, WgError::AddressNotAllowed(_)),
            "{bad}: {err:?}"
        );
    }
    assert!(matches!(
        peer_a.connect_udp("10.66.66.1:0".parse().unwrap()),
        Err(WgError::Config(_))
    ));

    let mut a_sock = peer_a.bind_udp().expect("bind a_sock");
    let send_err = a_sock.send(b"nope").await.unwrap_err();
    assert_eq!(send_err.kind(), ErrorKind::NotConnected);

    a_sock
        .connect(SocketAddr::new("10.66.66.1".parse().unwrap(), b1_port))
        .expect("connect to b1");
    assert_eq!(
        a_sock.peer_addr(),
        Some(SocketAddr::new("10.66.66.1".parse().unwrap(), b1_port))
    );
    let a_addr = a_sock.local_addr().unwrap();

    // Bidirectional send/recv_from + send_to.
    a_sock.send(b"hello-from-a").await.unwrap();
    let mut rx = [0u8; 64];
    let (n, from_a) = tokio::time::timeout(Duration::from_secs(5), b1.recv_from(&mut rx))
        .await
        .expect("b1 recv timeout")
        .unwrap();
    assert_eq!(&rx[..n], b"hello-from-a");
    assert_eq!(from_a, a_addr);

    // b2 (unrelated peer port) sends noise to a_sock; b1 sends real reply.
    // Connected `a_sock.recv()` must discard b2's datagram and deliver b1's!
    b2.send_to(b"wrong-peer", from_a).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    b1.send_to(b"right-peer", from_a).await.unwrap();

    let n = tokio::time::timeout(Duration::from_secs(5), a_sock.recv(&mut rx))
        .await
        .expect("a_sock recv timeout")
        .unwrap();
    assert_eq!(&rx[..n], b"right-peer");

    // IPv6 bidirectional UDP.
    let (v6_a, v6_b) = make_ipv6_pair(DEFAULT_MTU);
    let v6_srv = v6_b.bind_udp().expect("v6 bind");
    let v6_srv_port = v6_srv.local_addr().unwrap().port();
    let v6_cli = v6_a
        .connect_udp(SocketAddr::new("fd00:66::1".parse().unwrap(), v6_srv_port))
        .expect("v6 connect_udp");
    v6_cli.send(b"v6-ping").await.unwrap();
    let (n, v6_from) = tokio::time::timeout(Duration::from_secs(5), v6_srv.recv_from(&mut rx))
        .await
        .expect("v6 recv_from timeout")
        .unwrap();
    assert_eq!(&rx[..n], b"v6-ping");
    assert_eq!(v6_from.ip(), "fd00:66::2".parse::<IpAddr>().unwrap());

    v6_srv.send_to(b"v6-pong", v6_from).await.unwrap();
    let n = tokio::time::timeout(Duration::from_secs(5), v6_cli.recv(&mut rx))
        .await
        .expect("v6 recv timeout")
        .unwrap();
    assert_eq!(&rx[..n], b"v6-pong");
}

#[tokio::test]
async fn listener_multi_connection_accept_async_rebind_and_drop_preserves_streams() {
    let (peer_a, peer_b) = testing::make_peer_pair(DEFAULT_MTU);
    let listener = peer_b.bind_listener(5555).expect("bind listener");
    assert_eq!(listener.local_port(), 5555);

    // Duplicate port must fail with AddrInUse.
    let dup_err = peer_b
        .bind_listener(5555)
        .expect_err("duplicate port must fail");
    assert!(
        matches!(dup_err, WgError::Io(ref e) if e.kind() == ErrorKind::AddrInUse),
        "expected AddrInUse, got {dup_err:?}"
    );

    // Concurrent multi-connection burst exceeding LISTENER_BACKLOG (8).
    let total_conns = LISTENER_BACKLOG + 4;
    let listener = Arc::new(listener);
    let listener_task = {
        let listener = Arc::clone(&listener);
        tokio::spawn(async move {
            let mut accepted = Vec::with_capacity(total_conns);
            for _ in 0..total_conns {
                let mut stream =
                    tokio::time::timeout(Duration::from_secs(5), listener.accept_async())
                        .await
                        .expect("accept_async timeout")
                        .expect("accept_async ok");
                let mut b = [0u8; 4];
                tokio::io::AsyncReadExt::read_exact(&mut stream, &mut b)
                    .await
                    .unwrap();
                tokio::io::AsyncWriteExt::write_all(&mut stream, &b)
                    .await
                    .unwrap();
                accepted.push(stream);
            }
            accepted
        })
    };

    let peer_a = Arc::new(peer_a);
    let mut dial_set = tokio::task::JoinSet::new();
    for i in 0..total_conns {
        let peer_a = Arc::clone(&peer_a);
        dial_set.spawn(async move {
            let mut s = peer_a
                .connect_tcp("10.66.66.1:5555".parse().unwrap(), Duration::from_secs(5))
                .await
                .expect("connect_tcp");
            let tag = format!("c{i:03}");
            tokio::io::AsyncWriteExt::write_all(&mut s, tag.as_bytes())
                .await
                .unwrap();
            let mut reply = [0u8; 4];
            tokio::io::AsyncReadExt::read_exact(&mut s, &mut reply)
                .await
                .unwrap();
            assert_eq!(&reply, tag.as_bytes());
            s
        });
    }
    let mut client_streams = Vec::with_capacity(total_conns);
    while let Some(res) = dial_set.join_next().await {
        client_streams.push(res.expect("dial task"));
    }
    let server_streams = listener_task.await.unwrap();

    // Verify dropping WgListener keeps already-accepted streams alive AND allows immediate rebind.
    let mut srv_kept = server_streams.into_iter().next().unwrap();
    let mut cli_kept = client_streams.into_iter().next().unwrap();
    drop(listener);

    let rebound = peer_b
        .bind_listener(5555)
        .expect("immediate re-bind after WgListener drop must not race with AddrInUse");
    assert_eq!(rebound.local_port(), 5555);

    tokio::io::AsyncWriteExt::write_all(&mut cli_kept, b"still-alive")
        .await
        .unwrap();
    let mut buf = [0u8; 11];
    tokio::io::AsyncReadExt::read_exact(&mut srv_kept, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf, b"still-alive");

    // New listener on 5555 also accepts new connections.
    let mut cli_new = peer_a
        .connect_tcp("10.66.66.1:5555".parse().unwrap(), Duration::from_secs(5))
        .await
        .expect("dial rebound listener");
    let mut srv_new = tokio::time::timeout(Duration::from_secs(5), rebound.accept_async())
        .await
        .unwrap()
        .unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut cli_new, b"new")
        .await
        .unwrap();
    let mut small = [0u8; 3];
    tokio::io::AsyncReadExt::read_exact(&mut srv_new, &mut small)
        .await
        .unwrap();
    assert_eq!(&small, b"new");
}

#[tokio::test]
async fn server_listen_multi_peer_auth_identity_spoof_drop_and_rate_limit_recovery() {
    let srv_key = SecretKey::generate();
    let srv_pub = srv_key.public_key();
    let alice_key = SecretKey::generate();
    let alice_pub = alice_key.public_key();
    let bob_key = SecretKey::generate();
    let bob_pub = bob_key.public_key();
    let eve_key = SecretKey::generate();
    let eve_pub = eve_key.public_key();
    let psk_bob = SecretKey::generate();

    let srv_cfg = WgListenConfig {
        private_key: srv_key,
        addresses: vec!["10.77.0.1/24".parse().unwrap()],
        listen_addr: pick_unused_loopback_addr(),
        mtu: DEFAULT_MTU,
        peers: vec![
            WgListenPeerConfig {
                name: Some("alice".into()),
                public_key: alice_pub,
                preshared_key: None,
                allowed_ips: vec!["10.77.0.2/32".parse().unwrap()],
            },
            WgListenPeerConfig {
                name: Some("bob".into()),
                public_key: bob_pub,
                preshared_key: Some(psk_bob.clone()),
                allowed_ips: vec!["10.77.0.3/32".parse().unwrap()],
            },
            WgListenPeerConfig {
                name: Some("eve".into()),
                public_key: eve_pub,
                preshared_key: None,
                allowed_ips: vec!["10.77.0.4/32".parse().unwrap()],
            },
        ],
    };

    let server = WgServer::listen(srv_cfg).expect("WgServer::listen");
    let srv_udp_addr = server.local_udp_addr();
    let tcp_listener = server.bind_listener(7297).expect("server bind_listener");
    let udp_srv = server.bind_udp().expect("server bind_udp");
    let udp_srv_port = udp_srv.local_addr().unwrap().port();

    let alice_tunnel = WgTunnel::connect(WgConfig {
        private_key: alice_key,
        addresses: vec!["10.77.0.2/24".parse().unwrap()],
        mtu: DEFAULT_MTU,
        dns: vec![],
        peer: WgPeerConfig {
            public_key: srv_pub,
            preshared_key: None,
            endpoint: WgEndpoint::Ip(srv_udp_addr),
            allowed_ips: vec!["10.77.0.0/24".parse().unwrap()],
            persistent_keepalive: None,
        },
    })
    .expect("connect alice");

    let bob_tunnel = WgTunnel::connect(WgConfig {
        private_key: bob_key,
        addresses: vec!["10.77.0.3/24".parse().unwrap()],
        mtu: DEFAULT_MTU,
        dns: vec![],
        peer: WgPeerConfig {
            public_key: srv_pub,
            preshared_key: Some(psk_bob),
            endpoint: WgEndpoint::Ip(srv_udp_addr),
            allowed_ips: vec!["10.77.0.0/24".parse().unwrap()],
            persistent_keepalive: None,
        },
    })
    .expect("connect bob");

    // 1. Both allowlisted peers connect and carry exact WgPeerIdentity.
    let mut alice_stream = alice_tunnel
        .connect_tcp("10.77.0.1:7297".parse().unwrap(), Duration::from_secs(5))
        .await
        .expect("alice dial");
    let mut srv_alice = tokio::time::timeout(Duration::from_secs(5), tcp_listener.accept_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        srv_alice.peer_wg_identity(),
        Some(&WgPeerIdentity {
            public_key: alice_pub,
            name: Some("alice".into())
        })
    );
    let srv_alice_clone = srv_alice.try_clone().unwrap();
    assert_eq!(
        srv_alice_clone.peer_wg_identity(),
        srv_alice.peer_wg_identity()
    );

    let mut bob_stream = bob_tunnel
        .connect_tcp("10.77.0.1:7297".parse().unwrap(), Duration::from_secs(5))
        .await
        .expect("bob dial");
    let mut srv_bob = tokio::time::timeout(Duration::from_secs(5), tcp_listener.accept_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        srv_bob.peer_wg_identity(),
        Some(&WgPeerIdentity {
            public_key: bob_pub,
            name: Some("bob".into())
        })
    );

    tokio::io::AsyncWriteExt::write_all(&mut alice_stream, b"hi-alice")
        .await
        .unwrap();
    let mut buf = [0u8; 8];
    tokio::io::AsyncReadExt::read_exact(&mut srv_alice, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf, b"hi-alice");

    tokio::io::AsyncWriteExt::write_all(&mut bob_stream, b"hi-bob")
        .await
        .unwrap();
    let mut buf6 = [0u8; 6];
    tokio::io::AsyncReadExt::read_exact(&mut srv_bob, &mut buf6)
        .await
        .unwrap();
    assert_eq!(&buf6, b"hi-bob");

    // 2. Unknown peer public key HandshakeInit is dropped fail-closed.
    let unknown_tunnel = WgTunnel::connect(WgConfig {
        private_key: SecretKey::generate(),
        addresses: vec!["10.77.0.99/24".parse().unwrap()],
        mtu: DEFAULT_MTU,
        dns: vec![],
        peer: WgPeerConfig {
            public_key: srv_pub,
            preshared_key: None,
            endpoint: WgEndpoint::Ip(srv_udp_addr),
            allowed_ips: vec!["10.77.0.0/24".parse().unwrap()],
            persistent_keepalive: None,
        },
    })
    .expect("connect unknown");
    let err = unknown_tunnel
        .connect_tcp(
            "10.77.0.1:7297".parse().unwrap(),
            Duration::from_millis(250),
        )
        .await
        .err()
        .expect("unknown peer must fail closed");
    assert!(matches!(err, WgError::ConnectTimeout), "got {err:?}");

    // 3. Cross-peer IP spoofing inside tunnel: Eve (10.77.0.4) sends an encrypted packet claiming
    //    source IP 10.77.0.3 (Bob's IP) -> server must drop it fail-closed!
    let mut eve_tunn = Tunn::new(
        boringtun::x25519::StaticSecret::from(*eve_key.as_bytes()),
        boringtun::x25519::PublicKey::from(*srv_pub.as_bytes()),
        None,
        None,
        99,
        None,
    );
    let eve_sock = StdUdpSocket::bind("127.0.0.1:0").unwrap();
    eve_sock
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut out = [0u8; 2200];
    if let TunnResult::WriteToNetwork(init) = eve_tunn.format_handshake_initiation(&mut out, false)
    {
        eve_sock.send_to(init, srv_udp_addr).unwrap();
    }
    let mut resp = [0u8; 2200];
    let (n, _) = eve_sock.recv_from(&mut resp).unwrap();
    match eve_tunn.decapsulate(None, &resp[..n], &mut out) {
        TunnResult::WriteToNetwork(keepalive) => {
            eve_sock.send_to(keepalive, srv_udp_addr).unwrap();
        }
        other => panic!("expected eve handshake keepalive, got {other:?}"),
    }
    // Spoofed inner IPv4 packet claiming Bob's IP 10.77.0.3:
    let spoofed = build_ipv4_udp_packet(
        Ipv4Addr::new(10, 77, 0, 3),
        Ipv4Addr::new(10, 77, 0, 1),
        40000,
        udp_srv_port,
        b"spoofed",
    );
    if let TunnResult::WriteToNetwork(enc) = eve_tunn.encapsulate(&spoofed, &mut out) {
        eve_sock.send_to(enc, srv_udp_addr).unwrap();
    }
    let mut rx_buf = [0u8; 128];
    assert!(
        tokio::time::timeout(Duration::from_millis(150), udp_srv.recv_from(&mut rx_buf))
            .await
            .is_err(),
        "spoofed cross-peer IP packet must never reach server smoltcp socket"
    );
    // Legitimate packet from Eve's own 10.77.0.4 succeeds:
    let legit = build_ipv4_udp_packet(
        Ipv4Addr::new(10, 77, 0, 4),
        Ipv4Addr::new(10, 77, 0, 1),
        40001,
        udp_srv_port,
        b"legit-eve",
    );
    if let TunnResult::WriteToNetwork(enc) = eve_tunn.encapsulate(&legit, &mut out) {
        eve_sock.send_to(enc, srv_udp_addr).unwrap();
    }
    let (n, from_eve) =
        tokio::time::timeout(Duration::from_secs(2), udp_srv.recv_from(&mut rx_buf))
            .await
            .expect("legit eve packet timeout")
            .unwrap();
    assert_eq!(&rx_buf[..n], b"legit-eve");
    assert_eq!(from_eve, "10.77.0.4:40001".parse::<SocketAddr>().unwrap());

    // 4. Flood server past HANDSHAKE_RATE_LIMIT (20): verify COOKIE_REPLY (type 3) is emitted,
    //    Bob's endpoint is NOT hijacked, and UnderLoad resets after ~1s so new handshakes work.
    let flood_sock = StdUdpSocket::bind("127.0.0.1:0").unwrap();
    flood_sock
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    // Flooder is intentionally not an allowlisted peer; RateLimiter checks mac1 before peer lookup.
    let flood_key = SecretKey::generate();
    let mut flood_tunn = Tunn::new(
        boringtun::x25519::StaticSecret::from(*flood_key.as_bytes()),
        boringtun::x25519::PublicKey::from(*srv_pub.as_bytes()),
        None,
        None,
        77,
        None,
    );
    for _ in 0..30 {
        if let TunnResult::WriteToNetwork(pkt) =
            flood_tunn.format_handshake_initiation(&mut out, true)
        {
            flood_sock.send_to(pkt, srv_udp_addr).unwrap();
        }
    }
    let mut saw_cookie = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match flood_sock.recv_from(&mut resp) {
            Ok((n, _)) if n == 64 && u32::from_le_bytes(resp[..4].try_into().unwrap()) == 3 => {
                saw_cookie = true;
                break;
            }
            Ok(_) => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
            Err(e) => panic!("unexpected flood_sock err: {e:?}"),
        }
    }
    assert!(
        saw_cookie,
        "expected server RateLimiter to emit COOKIE_REPLY under load"
    );

    // Bob's established stream is NOT hijacked by COOKIE_REPLY traffic.
    tokio::io::AsyncWriteExt::write_all(&mut bob_stream, b"still-bob")
        .await
        .unwrap();
    let mut b9 = [0u8; 9];
    tokio::io::AsyncReadExt::read_exact(&mut srv_bob, &mut b9)
        .await
        .unwrap();
    assert_eq!(&b9, b"still-bob");

    // Wait > 1s for RateLimiter::reset_count() on the driver timer tick, then verify a fresh
    // Eve handshake (without mac2) succeeds normally (UnderLoad does not latch permanently).
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let mut eve_tunn_fresh = Tunn::new(
        boringtun::x25519::StaticSecret::from(*eve_key.as_bytes()),
        boringtun::x25519::PublicKey::from(*srv_pub.as_bytes()),
        None,
        None,
        101,
        None,
    );
    if let TunnResult::WriteToNetwork(init) =
        eve_tunn_fresh.format_handshake_initiation(&mut out, false)
    {
        eve_sock.send_to(init, srv_udp_addr).unwrap();
    }
    let (n, _) = eve_sock.recv_from(&mut resp).unwrap();
    assert_eq!(
        u32::from_le_bytes(resp[..4].try_into().unwrap()),
        2,
        "expected HandshakeResponse (not stuck UnderLoad COOKIE_REPLY)"
    );
    assert!(matches!(
        eve_tunn_fresh.decapsulate(None, &resp[..n], &mut out),
        TunnResult::WriteToNetwork(_)
    ));
}

#[tokio::test]
async fn server_listen_rate_limiter_resets_per_second_not_every_timer_tick() {
    let srv_key = SecretKey::generate();
    let srv_pub = srv_key.public_key();
    let alice_key = SecretKey::generate();
    let alice_pub = alice_key.public_key();

    let server = WgServer::listen(WgListenConfig {
        private_key: srv_key,
        addresses: vec!["10.99.0.1/24".parse().unwrap()],
        listen_addr: pick_unused_loopback_addr(),
        mtu: DEFAULT_MTU,
        peers: vec![WgListenPeerConfig {
            name: Some("alice".into()),
            public_key: alice_pub,
            preshared_key: None,
            allowed_ips: vec!["10.99.0.2/32".parse().unwrap()],
        }],
    })
    .expect("WgServer::listen");
    let srv_udp_addr = server.local_udp_addr();

    let sock = StdUdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();

    let flood_key = SecretKey::generate();
    let mut flood_tunn = Tunn::new(
        boringtun::x25519::StaticSecret::from(*flood_key.as_bytes()),
        boringtun::x25519::PublicKey::from(*srv_pub.as_bytes()),
        None,
        None,
        78,
        None,
    );
    let mut alice_tunn = Tunn::new(
        boringtun::x25519::StaticSecret::from(*alice_key.as_bytes()),
        boringtun::x25519::PublicKey::from(*srv_pub.as_bytes()),
        None,
        None,
        79,
        None,
    );

    let mut out = [0u8; 2048];
    let mut resp = [0u8; 2048];

    // Batch 1: 15 unlisted + 1 allowlisted = 16 handshakes (below HANDSHAKE_RATE_LIMIT = 20).
    // Waiting for alice's HandshakeResponse guarantees the driver processed all 16 packets.
    for _ in 0..15 {
        if let TunnResult::WriteToNetwork(pkt) =
            flood_tunn.format_handshake_initiation(&mut out, true)
        {
            sock.send_to(pkt, srv_udp_addr).unwrap();
        }
    }
    if let TunnResult::WriteToNetwork(pkt) = alice_tunn.format_handshake_initiation(&mut out, false)
    {
        sock.send_to(pkt, srv_udp_addr).unwrap();
    }
    let (_, _) = sock.recv_from(&mut resp).expect("alice handshake response");
    assert_eq!(
        u32::from_le_bytes(resp[..4].try_into().unwrap()),
        WG_MSG_HANDSHAKE_RESP,
        "16 handshakes must still be below HANDSHAKE_RATE_LIMIT"
    );

    // Cross the 250ms TIMER_TICK_INTERVAL while remaining well under 1s.
    tokio::time::sleep(Duration::from_millis(350)).await;

    // Batch 2: 10 more handshakes push the 1s total to 26 > HANDSHAKE_RATE_LIMIT (20).
    // If reset_count() ran on the 250ms timer tick, this batch would only count 10 and pass.
    for _ in 0..10 {
        if let TunnResult::WriteToNetwork(pkt) =
            flood_tunn.format_handshake_initiation(&mut out, true)
        {
            sock.send_to(pkt, srv_udp_addr).unwrap();
        }
    }
    let mut saw_cookie = false;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        match sock.recv_from(&mut resp) {
            Ok((n, _))
                if n == 64
                    && u32::from_le_bytes(resp[..4].try_into().unwrap()) == WG_MSG_COOKIE_REPLY =>
            {
                saw_cookie = true;
                break;
            }
            Ok(_) => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
            Err(e) => panic!("unexpected sock recv err: {e:?}"),
        }
    }
    assert!(
        saw_cookie,
        "expected COOKIE_REPLY across >300ms (<1s) window without 250ms rate-limiter reset"
    );
}

#[tokio::test]
async fn tunnel_rebind_rotates_outer_udp_and_preserves_active_streams() {
    let srv_key = SecretKey::generate();
    let srv_pub = srv_key.public_key();
    let cli_key = SecretKey::generate();
    let cli_pub = cli_key.public_key();

    let server = WgServer::listen(WgListenConfig {
        private_key: srv_key,
        addresses: vec!["10.88.0.1/24".parse().unwrap()],
        listen_addr: pick_unused_loopback_addr(),
        mtu: DEFAULT_MTU,
        peers: vec![WgListenPeerConfig {
            name: Some("roamer".into()),
            public_key: cli_pub,
            preshared_key: None,
            allowed_ips: vec!["10.88.0.2/32".parse().unwrap()],
        }],
    })
    .expect("server listen");

    let srv_port = server.local_udp_addr().port();
    let listener = server.bind_listener(8080).expect("bind_listener");
    let srv_udp = server.bind_udp().expect("server bind_udp");
    let srv_udp_port = srv_udp.local_addr().unwrap().port();

    let client = Arc::new(
        WgTunnel::connect(WgConfig {
            private_key: cli_key,
            addresses: vec!["10.88.0.2/24".parse().unwrap()],
            mtu: DEFAULT_MTU,
            dns: vec![],
            peer: WgPeerConfig {
                public_key: srv_pub,
                preshared_key: None,
                // Use Host endpoint to exercise off-driver hostname resolution in rebind().
                endpoint: WgEndpoint::Host {
                    host: "127.0.0.1".into(),
                    port: srv_port,
                },
                allowed_ips: vec!["10.88.0.1/32".parse().unwrap()],
                persistent_keepalive: None,
            },
        })
        .expect("connect client"),
    );

    let mut tcp_cli = client
        .connect_tcp("10.88.0.1:8080".parse().unwrap(), Duration::from_secs(5))
        .await
        .expect("dial tcp");
    let mut tcp_srv = tokio::time::timeout(Duration::from_secs(5), listener.accept_async())
        .await
        .unwrap()
        .unwrap();

    let udp_cli = client
        .connect_udp(SocketAddr::new("10.88.0.1".parse().unwrap(), srv_udp_port))
        .expect("connect_udp");

    tokio::io::AsyncWriteExt::write_all(&mut tcp_cli, b"before-rebind")
        .await
        .unwrap();
    let mut buf13 = [0u8; 13];
    tokio::io::AsyncReadExt::read_exact(&mut tcp_srv, &mut buf13)
        .await
        .unwrap();
    assert_eq!(&buf13, b"before-rebind");

    udp_cli.send(b"u-before").await.unwrap();
    let mut ubuf = [0u8; 64];
    let (n, cli_udp_in_addr) =
        tokio::time::timeout(Duration::from_secs(5), srv_udp.recv_from(&mut ubuf))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(&ubuf[..n], b"u-before");

    let old_outer = client.local_udp_addr();
    let client_for_rebind = Arc::clone(&client);
    tokio::task::spawn_blocking(move || client_for_rebind.rebind())
        .await
        .unwrap()
        .expect("rebind");
    let new_outer = client.local_udp_addr();
    assert_ne!(
        old_outer, new_outer,
        "rebind must bind a fresh outer UDP port"
    );

    // Existing TCP stream and UDP socket continue working in both directions seamlessly.
    tokio::io::AsyncWriteExt::write_all(&mut tcp_srv, b"after-rebind!")
        .await
        .unwrap();
    tokio::io::AsyncReadExt::read_exact(&mut tcp_cli, &mut buf13)
        .await
        .unwrap();
    assert_eq!(&buf13, b"after-rebind!");

    srv_udp
        .send_to(b"u-after-srv", cli_udp_in_addr)
        .await
        .unwrap();
    let n = tokio::time::timeout(Duration::from_secs(5), udp_cli.recv(&mut ubuf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&ubuf[..n], b"u-after-srv");

    udp_cli.send(b"u-after-cli").await.unwrap();
    let (n, _) = tokio::time::timeout(Duration::from_secs(5), srv_udp.recv_from(&mut ubuf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&ubuf[..n], b"u-after-cli");
}
