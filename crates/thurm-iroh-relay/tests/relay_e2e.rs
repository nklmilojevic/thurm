use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use iroh_base::{EndpointId, RelayUrl, SecretKey};
use iroh_dns::dns::DnsResolver;
use iroh_relay::client::{ClientBuilder, ConnectError};
use iroh_relay::protos::handshake;
use iroh_relay::protos::relay::{ClientToRelayMsg, Datagrams, RelayToClientMsg};
use iroh_relay::tls::{CaTlsConfig, default_provider};
use n0_future::{SinkExt as _, StreamExt as _};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;
use thurm_iroh_relay::{ResolvedConfig, TlsMode, spawn_server, spawn_server_with_reconcile_interval};

#[tokio::test]
async fn self_hosted_relay_probe_allowlist_and_packet_forwarding() {
    let peer_a_sk = SecretKey::from_bytes(&[0x11; 32]);
    let peer_b_sk = SecretKey::from_bytes(&[0x22; 32]);
    let denied_sk = SecretKey::from_bytes(&[0x33; 32]);

    let peer_a: EndpointId = peer_a_sk.public();
    let peer_b: EndpointId = peer_b_sk.public();

    let cfg = ResolvedConfig {
        dev: true,
        behind_tls_proxy: false,
        http_bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        https_bind: None,
        quic_bind: None,
        quic_addr_discovery: false,
        tls_mode: TlsMode::None,
        cert: None,
        key: None,
        hostnames: Vec::new(),
        acme_contact: None,
        acme_cache_dir: None,
        acme_staging: false,
        allow_peers: HashSet::from([peer_a, peer_b]),
        allow_peers_file: None,
        access_token_env: None,
        allow_all: false,
        client_rx_bytes_per_sec: None,
        client_rx_burst_bytes: None,
        relay_urls: Vec::new(),
    };

    let relay = spawn_server(&cfg).await.expect("spawn self-hosted relay");
    let http_addr = relay.http_addr().expect("http_addr");
    let relay_url_str = format!("http://{http_addr}");
    let relay_url: RelayUrl = relay_url_str.parse().unwrap();

    // 1. Verify /generate_204 echoes X-Iroh-Challenge in X-Iroh-Response (bypass env proxies).
    let probe_url = format!("{relay_url_str}/generate_204");
    let challenge = "thurm_probe_1234";
    let (status, response_hdr) = tokio::task::spawn_blocking(move || {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .new_agent();
        let resp = agent
            .get(&probe_url)
            .header("X-Iroh-Challenge", challenge)
            .call()
            .expect("probe /generate_204");
        let status = resp.status().as_u16();
        let hdr = resp
            .headers()
            .get("X-Iroh-Response")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        (status, hdr)
    })
    .await
    .unwrap();
    assert_eq!(status, 204);
    assert_eq!(
        response_hdr.as_deref(),
        Some("response thurm_probe_1234"),
        "relay must echo X-Iroh-Challenge"
    );

    // 2. Two allowlisted peers connect through the relay and forward a real datagram.
    let dns = DnsResolver::new();
    let tls_client = CaTlsConfig::default()
        .client_config(default_provider())
        .unwrap();
    let mut client_a = ClientBuilder::new(relay_url.clone(), peer_a_sk, dns.clone())
        .tls_client_config(tls_client.clone())
        .connect()
        .await
        .expect("allowlisted peer A must connect");
    let mut client_b = ClientBuilder::new(relay_url.clone(), peer_b_sk, dns.clone())
        .tls_client_config(tls_client.clone())
        .connect()
        .await
        .expect("allowlisted peer B must connect");

    client_a
        .send(ClientToRelayMsg::Datagrams {
            dst_endpoint_id: peer_b,
            datagrams: Datagrams::from(&b"hello-private-relay"[..]),
        })
        .await
        .expect("send packet through self-hosted relay");

    let received = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(item) = client_b.next().await {
            if let Ok(RelayToClientMsg::Datagrams {
                remote_endpoint_id,
                datagrams,
            }) = item
            {
                return Some((remote_endpoint_id, datagrams));
            }
        }
        None
    })
    .await
    .expect("timed out waiting for relayed packet")
    .expect("expected relayed packet");
    assert_eq!(received.0, peer_a);
    assert_eq!(received.1.contents.as_ref(), b"hello-private-relay");

    // 3. An unallowlisted peer must be explicitly denied by ThurmAccessControl.
    let denied_res = ClientBuilder::new(relay_url, denied_sk, dns)
        .tls_client_config(tls_client)
        .connect()
        .await;
    assert!(
        matches!(
            denied_res,
            Err(ConnectError::Handshake {
                source: handshake::Error::ServerDeniedAuth { ref reason, .. },
                ..
            }) if reason == "endpoint not allowlisted"
        ),
        "expected ServerDeniedAuth('endpoint not allowlisted'), got {denied_res:?}"
    );

    client_a.close().await.ok();
    client_b.close().await.ok();
    relay.shutdown().await.expect("shutdown relay");
}

#[tokio::test]
async fn allowlist_file_revocation_disconnects_active_peer_without_new_handshake() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-relay-live-revoke-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let static_sk = SecretKey::from_bytes(&[0x41; 32]);
    let file_only_sk = SecretKey::from_bytes(&[0x42; 32]);
    let static_ep = static_sk.public();
    let file_only_ep = file_only_sk.public();

    let peers_path = dir.join("peers.txt");
    let peers_tmp = dir.join("peers.tmp");
    std::fs::write(&peers_path, format!("{file_only_ep}\n")).unwrap();

    let cfg = ResolvedConfig {
        dev: true,
        behind_tls_proxy: false,
        http_bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        https_bind: None,
        quic_bind: None,
        quic_addr_discovery: false,
        tls_mode: TlsMode::None,
        cert: None,
        key: None,
        hostnames: Vec::new(),
        acme_contact: None,
        acme_cache_dir: None,
        acme_staging: false,
        allow_peers: HashSet::from([static_ep]),
        allow_peers_file: Some(peers_path.clone()),
        access_token_env: None,
        allow_all: false,
        client_rx_bytes_per_sec: None,
        client_rx_burst_bytes: None,
        relay_urls: Vec::new(),
    };

    let relay = spawn_server_with_reconcile_interval(&cfg, Duration::from_millis(100))
        .await
        .expect("spawn relay");
    let relay_url: RelayUrl = format!("http://{}", relay.http_addr().unwrap())
        .parse()
        .unwrap();
    let dns = DnsResolver::new();
    let tls_client = CaTlsConfig::default()
        .client_config(default_provider())
        .unwrap();

    let mut static_client = ClientBuilder::new(relay_url.clone(), static_sk, dns.clone())
        .tls_client_config(tls_client.clone())
        .connect()
        .await
        .expect("static peer connects");
    let mut file_client = ClientBuilder::new(relay_url, file_only_sk, dns)
        .tls_client_config(tls_client)
        .connect()
        .await
        .expect("file-only peer connects");

    // Atomically replace allow_peers_file removing file_only_ep (no new handshake issued!).
    std::fs::write(&peers_tmp, "# empty\n").unwrap();
    std::fs::rename(&peers_tmp, &peers_path).unwrap();

    // Background reconciler must actively close file_client's live relay connection.
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match file_client.next().await {
                None | Some(Err(_)) => return true,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await
    .expect("file-only peer was not disconnected after allow_peers_file revocation");
    assert!(closed);

    // Static peer remains connected and unaffected.
    static_client
        .send(ClientToRelayMsg::Ping([1u8; 8]))
        .await
        .expect("static peer must remain connected");

    static_client.close().await.ok();
    relay.shutdown().await.expect("shutdown relay");
    let _ = std::fs::remove_dir_all(&dir);
}

fn probe_tls_relay_ws(
    https_addr: SocketAddr,
    cert_der: &CertificateDer<'static>,
    provider: rustls::crypto::CryptoProvider,
) -> (u16, Option<String>, Option<rustls::NamedGroup>) {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der.clone()).unwrap();
    let tls_cfg = Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let tcp = std::net::TcpStream::connect(https_addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let server_name = rustls::pki_types::ServerName::try_from("localhost".to_owned()).unwrap();
    let tls_conn = rustls::ClientConnection::new(tls_cfg, server_name).unwrap();
    let mut tls = rustls::StreamOwned::new(tls_conn, tcp);
    let req = format!(
        "GET /relay HTTP/1.1\r\n\
         Host: localhost:{}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Protocol: iroh-relay-v3, iroh-relay-v2, iroh-relay-v1\r\n\r\n",
        https_addr.port()
    );
    std::io::Write::write_all(&mut tls, req.as_bytes()).unwrap();
    std::io::Write::flush(&mut tls).unwrap();
    let mut reader = std::io::BufReader::new(tls);
    let mut status_line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut status_line).unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut proto = None;
    let mut line = String::new();
    loop {
        line.clear();
        std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("sec-websocket-protocol")
        {
            proto = Some(v.trim().to_owned());
        }
    }
    let mut ws_frame = [0u8; 19];
    std::io::Read::read_exact(&mut reader, &mut ws_frame)
        .expect("read initial Iroh ServerChallenge WebSocket frame");
    assert_eq!(ws_frame[0], 0x82, "expected FIN binary WS frame");
    assert_eq!(
        ws_frame[1], 0x11,
        "expected unmasked 17-byte ServerChallenge payload"
    );
    assert_eq!(ws_frame[2], 0x00, "expected FrameType::ServerChallenge tag");
    let negotiated_kx = reader
        .get_ref()
        .conn
        .negotiated_key_exchange_group()
        .map(|g| g.name());
    (status, proto, negotiated_kx)
}

#[tokio::test]
async fn built_in_tls_listener_serves_https_ping_and_http_generate_204() {
    assert_eq!(
        default_provider().kx_groups.first().map(|g| g.name()),
        Some(rustls::NamedGroup::X25519MLKEM768),
        "iroh-relay default TLS provider must prefer X25519MLKEM768"
    );

    let dir = std::env::temp_dir().join(format!("thurm-relay-tls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, certified.cert.pem()).unwrap();
    std::fs::write(&key_path, certified.signing_key.serialize_pem()).unwrap();

    let cfg = ResolvedConfig {
        dev: false,
        behind_tls_proxy: false,
        http_bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        https_bind: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        quic_bind: None,
        quic_addr_discovery: false,
        tls_mode: TlsMode::Manual,
        cert: Some(cert_path.clone()),
        key: Some(key_path),
        hostnames: vec!["localhost".to_owned()],
        acme_contact: None,
        acme_cache_dir: None,
        acme_staging: false,
        allow_peers: HashSet::new(),
        allow_peers_file: None,
        access_token_env: None,
        allow_all: true,
        client_rx_bytes_per_sec: None,
        client_rx_burst_bytes: None,
        relay_urls: Vec::new(),
    };

    let relay = spawn_server(&cfg).await.expect("spawn TLS relay");
    let https_addr = relay.https_addr().expect("https_addr");
    let https_base = format!("https://localhost:{}", https_addr.port());
    let cert_der = CertificateDer::from_pem_file(&cert_path).unwrap();

    // Verify built-in HTTPS listener returns 404 for /generate_204, 200 for /ping, and 101 with
    // a negotiated `iroh-relay-v*` subprotocol on /relay for both post-quantum and classical-only
    // TLS clients.
    let (gen204_status, ping_status, pq_probe, classical_probe) =
        tokio::task::spawn_blocking(move || {
        let ureq_cert = ureq::tls::Certificate::from_der(cert_der.as_ref()).to_owned();
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(5)))
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::Rustls)
                    .unversioned_rustls_crypto_provider(Arc::new(
                        rustls::crypto::aws_lc_rs::default_provider(),
                    ))
                    .root_certs(ureq::tls::RootCerts::new_with_certs(&[ureq_cert]))
                    .build(),
            )
            .build()
            .new_agent();

        let r204 = agent
            .get(&format!("{https_base}/generate_204"))
            .header("X-Iroh-Challenge", "tls_probe")
            .call()
            .expect("GET /generate_204 over HTTPS");
        let rping = agent
            .get(&format!("{https_base}/ping"))
            .call()
            .expect("GET /ping over HTTPS");
        // Open direct TLS sockets to `/relay` (matching `thurm iroh relay-check`'s fallback)
        // and verify `101 Switching Protocols`, negotiated `iroh-relay-v*` subprotocol, the
        // immediate 19-byte RFC 6455 binary `ServerChallenge` frame, and negotiated key exchange
        // for both post-quantum default and classical X25519-only clients.
        let pq_probe = probe_tls_relay_ws(
            https_addr,
            &cert_der,
            rustls::crypto::aws_lc_rs::default_provider(),
        );
        let classical_probe = probe_tls_relay_ws(
            https_addr,
            &cert_der,
            rustls::crypto::CryptoProvider {
                kx_groups: vec![rustls::crypto::aws_lc_rs::kx_group::X25519],
                ..rustls::crypto::aws_lc_rs::default_provider()
            },
        );
        (
            r204.status().as_u16(),
            rping.status().as_u16(),
            pq_probe,
            classical_probe,
        )
    })
    .await
    .unwrap();

    assert_eq!(gen204_status, 404);
    assert_eq!(ping_status, 200);

    let (pq_status, pq_proto, pq_kx) = pq_probe;
    assert_eq!(pq_status, 101);
    assert!(
        matches!(
            pq_proto.as_deref(),
            Some("iroh-relay-v3" | "iroh-relay-v2" | "iroh-relay-v1")
        ),
        "expected negotiated iroh-relay-v* subprotocol, got {pq_proto:?}"
    );
    assert_eq!(
        pq_kx,
        Some(rustls::NamedGroup::X25519MLKEM768),
        "built-in HTTPS relay listener must negotiate X25519MLKEM768 with default clients"
    );

    let (classical_status, classical_proto, classical_kx) = classical_probe;
    assert_eq!(classical_status, 101);
    assert!(
        matches!(
            classical_proto.as_deref(),
            Some("iroh-relay-v3" | "iroh-relay-v2" | "iroh-relay-v1")
        ),
        "expected negotiated iroh-relay-v* subprotocol for classical client, got {classical_proto:?}"
    );
    assert_eq!(
        classical_kx,
        Some(rustls::NamedGroup::X25519),
        "built-in HTTPS relay listener must interoperate with classical X25519-only clients"
    );

    relay.shutdown().await.expect("shutdown TLS relay");
    let _ = std::fs::remove_dir_all(&dir);
}
