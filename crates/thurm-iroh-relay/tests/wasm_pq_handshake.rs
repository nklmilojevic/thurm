use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use iroh::Endpoint;
use iroh_base::{RelayUrl, SecretKey};
use iroh_relay::tls::CaTlsConfig;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;
use thurm_iroh_relay::{ResolvedConfig, TlsMode, spawn_server};

const ALPN: &[u8] = b"thurm/1";
const HELLO: &[u8] = b"wasm-pq-hello";
const REPLY: &[u8] = b"wasm-pq-reply";

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn negotiated_kx(conn: &iroh::endpoint::Connection) -> Option<rustls::NamedGroup> {
    conn.handshake_data()
        .and_then(|d| d.downcast::<noq::crypto::rustls::HandshakeData>().ok())
        .and_then(|d| d.negotiated_key_exchange_group)
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

const BUN_HANDSHAKE_SCRIPT: &str = r#"
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const wasmJs = process.env.WASM_JS;
const wasmBin = process.env.WASM_BIN;
const seedHex = process.env.SEED_HEX;
const serverId = process.env.SERVER_ID;
const relayUrl = process.env.RELAY_URL;

if (!wasmJs || !wasmBin || !seedHex || !serverId || !relayUrl) {
  console.error("missing required env vars");
  process.exit(1);
}

const timer = setTimeout(() => {
  console.error("timed out waiting for WASM PQ handshake");
  process.exit(2);
}, 15_000);

try {
  const seed = new Uint8Array(32);
  for (let i = 0; i < 32; i++) {
    seed[i] = Number.parseInt(seedHex.slice(i * 2, i * 2 + 2), 16);
  }

  const mod = await import(pathToFileURL(wasmJs).href);
  await mod.default({ module_or_path: readFileSync(wasmBin) });

  let resolveReply;
  let rejectReply;
  const replyPromise = new Promise((resolve, reject) => {
    resolveReply = resolve;
    rejectReply = reject;
  });

  const expectedReply = "wasm-pq-reply";
  let received = "";
  const decoder = new TextDecoder();

  const client = await mod.IrohWebClient.connect(
    seed,
    serverId,
    relayUrl,
    (chunk) => {
      received += decoder.decode(chunk, { stream: true });
      if (received.length >= expectedReply.length) {
        resolveReply(received);
      }
    },
    (kind, detail) => {
      rejectReply(new Error(`closed before reply: ${kind}: ${detail}`));
    },
  );

  try {
    client.send(new TextEncoder().encode("wasm-pq-hello"));
    const got = await replyPromise;
    if (got !== expectedReply) {
      throw new Error(`unexpected reply payload: ${JSON.stringify(got)}`);
    }
  } finally {
    await client.shutdown();
    client.free();
  }

  clearTimeout(timer);
  process.exit(0);
} catch (err) {
  console.error("WASM PQ handshake failed:", err);
  clearTimeout(timer);
  process.exit(1);
}
"#;

#[tokio::test]
async fn browser_wasm_negotiates_x25519_mlkem768_over_https_relay() {
    let pkg_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/pkg-iroh");
    let js_path = pkg_dir.join("thurm_web_iroh.js");
    let wasm_path = pkg_dir.join("thurm_web_iroh_bg.wasm");
    if !js_path.exists() || !wasm_path.exists() {
        if std::env::var_os("THURM_REQUIRE_WEB_IROH_WASM").is_some() {
            panic!(
                "missing built thurm-web-iroh WASM artifact in {} (expected {} and {}); run scripts/build-web.sh first",
                pkg_dir.display(),
                js_path.display(),
                wasm_path.display(),
            );
        }
        return;
    }

    let temp_dir = TempDirGuard::new("thurm-wasm-pq-handshake");
    let certified = rcgen::generate_simple_self_signed(vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
    ])
    .expect("generate cert");
    let cert_path = temp_dir.path().join("cert.pem");
    let key_path = temp_dir.path().join("key.pem");
    std::fs::write(&cert_path, certified.cert.pem()).expect("write cert.pem");
    std::fs::write(&key_path, certified.signing_key.serialize_pem()).expect("write key.pem");

    let server_sk = SecretKey::from_bytes(&[0x51; 32]);
    let server_ep_id = server_sk.public();
    let browser_seed = [0x62u8; 32];
    let browser_sk = SecretKey::from_bytes(&browser_seed);
    let browser_ep_id = browser_sk.public();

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
        allow_peers: HashSet::from([server_ep_id, browser_ep_id]),
        allow_peers_file: None,
        access_token_env: None,
        allow_all: false,
        client_rx_bytes_per_sec: None,
        client_rx_burst_bytes: None,
        relay_urls: Vec::new(),
    };

    let relay = spawn_server(&cfg).await.expect("spawn local HTTPS relay");
    let https_addr = relay.https_addr().expect("relay https_addr");
    let relay_url_str = format!("https://127.0.0.1:{}", https_addr.port());
    let relay_url: RelayUrl = relay_url_str.parse().expect("parse relay URL");

    let cert_der = CertificateDer::from_pem_file(&cert_path).expect("parse cert DER");
    let pq_only_provider = Arc::new(rustls::crypto::CryptoProvider {
        kx_groups: vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768],
        ..rustls::crypto::aws_lc_rs::default_provider()
    });
    assert_eq!(
        pq_only_provider.kx_groups.len(),
        1,
        "server endpoint must restrict key exchange strictly to X25519MLKEM768"
    );

    let server_ep = Endpoint::builder(iroh::endpoint::presets::Minimal)
        .relay_mode(iroh::RelayMode::custom([relay_url]))
        .ca_tls_config(CaTlsConfig::custom_roots([cert_der]))
        .crypto_provider(pq_only_provider)
        .secret_key(server_sk)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .expect("bind PQ-only iroh server endpoint");

    tokio::time::timeout(Duration::from_secs(10), server_ep.online())
        .await
        .expect("timed out waiting for server endpoint to come online via local HTTPS relay");

    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let accept_ep = server_ep.clone();
    let server_task = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(15), async move {
            let incoming = accept_ep
                .accept()
                .await
                .expect("server endpoint closed before accepting browser WASM connection");
            let conn = incoming
                .await
                .expect("complete X25519MLKEM768 handshake with browser WASM");
            assert_eq!(
                conn.remote_id(),
                browser_ep_id,
                "unexpected remote EndpointId from browser WASM"
            );
            assert_eq!(
                negotiated_kx(&conn),
                Some(rustls::NamedGroup::X25519MLKEM768),
                "browser WASM must negotiate X25519MLKEM768"
            );

            let (mut send, mut recv) = conn.accept_bi().await.expect("accept_bi from browser WASM");
            let mut buf = [0u8; HELLO.len()];
            recv.read_exact(&mut buf)
                .await
                .expect("read wasm-pq-hello from browser WASM");
            assert_eq!(&buf, HELLO);

            send.write_all(REPLY)
                .await
                .expect("write wasm-pq-reply to browser WASM");
            send.finish().expect("finish server send stream");
            let _ = done_rx.await;
        })
        .await
        .expect("timed out on server accept/exchange task");
    });

    let js_path_abs = std::fs::canonicalize(&js_path).expect("canonicalize thurm_web_iroh.js");
    let wasm_path_abs =
        std::fs::canonicalize(&wasm_path).expect("canonicalize thurm_web_iroh_bg.wasm");
    let cert_path_env = cert_path.clone();
    let seed_hex = encode_hex(&browser_seed);
    let server_id_str = server_ep_id.to_string();
    let relay_url_env = relay_url_str.clone();

    let output = tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new("bun");
        for proxy_var in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            cmd.env_remove(proxy_var);
        }
        let mut child = cmd
            .arg("-e")
            .arg(BUN_HANDSHAKE_SCRIPT)
            .env("NODE_EXTRA_CA_CERTS", &cert_path_env)
            .env("WASM_JS", &js_path_abs)
            .env("WASM_BIN", &wasm_path_abs)
            .env("SEED_HEX", &seed_hex)
            .env("SERVER_ID", &server_id_str)
            .env("RELAY_URL", &relay_url_env)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bun for WASM PQ handshake test");

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match child.try_wait().expect("poll bun child") {
                Some(_) => return child.wait_with_output().expect("collect bun output"),
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let out = child.wait_with_output().expect("collect killed bun output");
                    panic!(
                        "bun WASM handshake timed out after 20s\nstdout:\n{}\nstderr:\n{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr),
                    );
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    })
    .await
    .expect("join bun runner task");

    let _ = done_tx.send(());

    if !output.status.success() {
        server_task.abort();
        server_ep.close().await;
        relay.shutdown().await.ok();
        panic!(
            "bun WASM PQ handshake exited with {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    server_task.await.expect("server accept task failed");
    server_ep.close().await;
    relay.shutdown().await.expect("shutdown local HTTPS relay");
}
