use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use iroh_base::{EndpointId, RelayUrl, SecretKey};
use iroh_dns::dns::DnsResolver;
use iroh_relay::client::ClientBuilder;
use iroh_relay::protos::relay::{ClientToRelayMsg, Datagrams, RelayToClientMsg};
use iroh_relay::tls::{CaTlsConfig, default_provider};
use n0_future::{SinkExt as _, StreamExt as _};
use thurm_iroh_relay::{ResolvedConfig, TlsMode, spawn_server};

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

    // 1. Verify /generate_204 echoes X-Iroh-Challenge in X-Iroh-Response.
    let probe_url = format!("{relay_url_str}/generate_204");
    let challenge = "thurm_probe_1234";
    let (status, response_hdr) = tokio::task::spawn_blocking(move || {
        let agent = ureq::Agent::config_builder()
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

    // 3. An unallowlisted peer must be denied by ThurmAccessControl during relay handshake.
    let denied_res = ClientBuilder::new(relay_url, denied_sk, dns)
        .tls_client_config(tls_client)
        .connect()
        .await;
    assert!(
        denied_res.is_err(),
        "unallowlisted peer must be rejected by self-hosted relay"
    );

    client_a.close().await.ok();
    client_b.close().await.ok();
    relay.shutdown().await.expect("shutdown relay");
}
