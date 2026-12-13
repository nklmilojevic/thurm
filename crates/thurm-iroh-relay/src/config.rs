//! CLI and TOML configuration for `thurm-iroh-relay`.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use iroh_base::{EndpointId, RelayUrl};
use iroh_relay::defaults::{DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT, DEFAULT_RELAY_QUIC_PORT};
use iroh_relay::server::{
    self as relay, AcmeConfig, CertConfig, ClientRateLimit, DEFAULT_CERT_RELOAD_INTERVAL, Limits,
    QuicConfig, RelayConfig, RelayUrls, ServerConfig, TlsConfig, reloading_resolver,
};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::access::{RELOAD_INTERVAL, ThurmAccessControl};

/// Default localhost dev bind port.
pub const DEV_HTTP_PORT: u16 = 3340;
/// Minimum per-client RX rate supported by `iroh-relay` (its token bucket refills every 100 ms, so
/// rates below 10 bytes/sec yield 0 bytes per refill and fail every client handshake).
pub const MIN_CLIENT_RX_BYTES_PER_SEC: u32 = 10;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "thurm-iroh-relay",
    version,
    about = "Self-hosted Iroh relay server for Thurm with peer-ID allowlisting and TLS/ACME"
)]
pub struct Cli {
    /// Path to a TOML configuration file.
    #[arg(short, long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Development mode: plain HTTP on loopback (default 127.0.0.1:3340) without TLS. Implies
    /// --allow-all on loopback only; refuses non-loopback binds unless explicitly authenticated
    /// or opted in with --allow-all.
    #[arg(long)]
    pub dev: bool,

    /// Serve plain HTTP behind an external TLS-terminating reverse proxy (Caddy/Nginx).
    #[arg(long)]
    pub behind_tls_proxy: bool,

    /// HTTP bind address (captive-portal probe when TLS is enabled, or full relay in dev/proxy mode).
    #[arg(long, value_name = "ADDR")]
    pub http_bind: Option<SocketAddr>,

    /// HTTPS bind address (defaults to <http_bind_ip>:443 when TLS is enabled).
    #[arg(long, value_name = "ADDR")]
    pub https_bind: Option<SocketAddr>,

    /// QUIC address discovery UDP bind address (defaults to <https_bind_ip>:7842 when enabled).
    #[arg(long, value_name = "ADDR")]
    pub quic_bind: Option<SocketAddr>,

    /// Enable QUIC address discovery (requires TLS).
    #[arg(long)]
    pub quic_addr_discovery: bool,

    /// TLS certificate mode.
    #[arg(long, value_enum)]
    pub tls_mode: Option<TlsMode>,

    /// Path to PEM certificate chain (for manual / reloading TLS modes).
    #[arg(long, value_name = "PATH")]
    pub cert: Option<PathBuf>,

    /// Path to PEM private key (for manual / reloading TLS modes).
    #[arg(long, value_name = "PATH")]
    pub key: Option<PathBuf>,

    /// Public hostname(s) for ACME TLS and v3 relay URL verification.
    #[arg(long = "hostname", value_name = "HOST")]
    pub hostnames: Vec<String>,

    /// Contact email for ACME (e.g. ops@example.com or mailto:ops@example.com).
    #[arg(long, value_name = "EMAIL")]
    pub acme_contact: Option<String>,

    /// Directory where ACME account & certificate cache are stored.
    #[arg(long, value_name = "DIR")]
    pub acme_cache_dir: Option<PathBuf>,

    /// Use Let's Encrypt staging directory instead of production.
    #[arg(long)]
    pub acme_staging: bool,

    /// Allowlisted 64-hex peer EndpointId (repeatable).
    #[arg(long = "allow-peer", value_name = "ENDPOINT_ID")]
    pub allow_peers: Vec<String>,

    /// Path to a live-reloaded file of allowed 64-hex peer EndpointIds (one per line).
    #[arg(long, value_name = "PATH")]
    pub allow_peers_file: Option<PathBuf>,

    /// Name of an environment variable containing a shared bearer access token (never pass secrets
    /// in argv). Note: stock Thurm hosts/clients use peer-ID allowlisting and do not send relay
    /// bearer tokens; enable this only when every client connecting to this relay sends the token.
    #[arg(long, value_name = "ENV_VAR")]
    pub access_token_env: Option<String>,

    /// Explicitly allow any EndpointId without authentication (not recommended on the public internet).
    #[arg(long)]
    pub allow_all: bool,

    /// Per-client incoming rate limit in bytes/sec (minimum 10).
    #[arg(long, value_name = "BYTES_PER_SEC")]
    pub client_rx_bytes_per_sec: Option<u32>,

    /// Per-client burst size in bytes (requires --client-rx-bytes-per-sec).
    #[arg(long, value_name = "BYTES")]
    pub client_rx_burst_bytes: Option<u32>,

    /// Public relay URL(s) advertised for protocol v3 signature binding (e.g. https://relay.example.com).
    #[arg(long = "relay-url", value_name = "URL")]
    pub relay_urls: Vec<String>,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsMode {
    Manual,
    Reloading,
    Acme,
    None,
}

/// On-disk TOML configuration for `thurm-iroh-relay`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub http_bind: Option<SocketAddr>,
    pub https_bind: Option<SocketAddr>,
    pub quic_bind: Option<SocketAddr>,
    #[serde(default)]
    pub quic_addr_discovery: bool,
    #[serde(default)]
    pub behind_tls_proxy: bool,
    pub tls_mode: Option<TlsMode>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    #[serde(default)]
    pub hostnames: Vec<String>,
    pub acme_contact: Option<String>,
    pub acme_cache_dir: Option<PathBuf>,
    #[serde(default)]
    pub acme_staging: bool,
    #[serde(default)]
    pub allow_peers: Vec<String>,
    pub allow_peers_file: Option<PathBuf>,
    pub access_token_env: Option<String>,
    #[serde(default)]
    pub allow_all: bool,
    pub client_rx_bytes_per_sec: Option<u32>,
    pub client_rx_burst_bytes: Option<u32>,
    #[serde(default)]
    pub relay_urls: Vec<String>,
}

/// Resolved runtime configuration ready to build [`ServerConfig`].
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub dev: bool,
    pub behind_tls_proxy: bool,
    pub http_bind: SocketAddr,
    pub https_bind: Option<SocketAddr>,
    pub quic_bind: Option<SocketAddr>,
    pub quic_addr_discovery: bool,
    pub tls_mode: TlsMode,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    pub hostnames: Vec<String>,
    pub acme_contact: Option<String>,
    pub acme_cache_dir: Option<PathBuf>,
    pub acme_staging: bool,
    pub allow_peers: HashSet<EndpointId>,
    pub allow_peers_file: Option<PathBuf>,
    pub access_token_env: Option<String>,
    pub allow_all: bool,
    pub client_rx_bytes_per_sec: Option<u32>,
    pub client_rx_burst_bytes: Option<u32>,
    pub relay_urls: Vec<RelayUrl>,
}

/// A running self-hosted relay together with its live allowlist reconciler task.
pub struct RunningRelay {
    server: Option<relay::Server>,
    access: Arc<ThurmAccessControl>,
    reconciler: Option<tokio::task::JoinHandle<()>>,
}

impl RunningRelay {
    pub fn http_addr(&self) -> Option<SocketAddr> {
        self.server.as_ref().and_then(relay::Server::http_addr)
    }

    pub fn https_addr(&self) -> Option<SocketAddr> {
        self.server.as_ref().and_then(relay::Server::https_addr)
    }

    pub fn quic_addr(&self) -> Option<SocketAddr> {
        self.server.as_ref().and_then(relay::Server::quic_addr)
    }

    /// Forces an immediate allowlist reload and active-client revocation pass.
    pub fn reconcile_now(&self) -> usize {
        match self.server.as_ref().and_then(relay::Server::relay_service) {
            Some(svc) => self.access.reconcile_connected(svc.clients()),
            None => 0,
        }
    }

    /// Awaits the underlying relay supervisor until it exits on its own.
    pub async fn join(&mut self) -> Result<(), String> {
        let Some(server) = self.server.as_mut() else {
            return Ok(());
        };
        let res = server.join().await;
        // Consume the server handle immediately so a subsequent `shutdown()` cannot poll the
        // completed supervisor task a second time and panic.
        self.server.take();
        if let Some(handle) = self.reconciler.take() {
            handle.abort();
        }
        match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(format!("relay supervisor failed: {e}")),
            Err(e) => Err(format!("relay supervisor task panicked or cancelled: {e}")),
        }
    }

    /// Gracefully shuts down the relay server and stops the allowlist reconciler.
    pub async fn shutdown(mut self) -> Result<(), String> {
        if let Some(handle) = self.reconciler.take() {
            handle.abort();
        }
        match self.server.take() {
            Some(server) => server
                .shutdown()
                .await
                .map_err(|e| format!("relay shutdown failed: {e}")),
            None => Ok(()),
        }
    }
}

impl Drop for RunningRelay {
    fn drop(&mut self) {
        if let Some(handle) = self.reconciler.take() {
            handle.abort();
        }
    }
}

impl FileConfig {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("read config {}: {e}", path.display()))?;
        toml::from_str(&raw).map_err(|e| format!("parse config {}: {e}", path.display()))
    }
}

impl ResolvedConfig {
    pub fn from_cli(cli: &Cli) -> Result<Self, String> {
        let file = match cli.config.as_deref() {
            Some(path) => FileConfig::load(path)?,
            None => FileConfig::default(),
        };
        Self::merge(cli, file)
    }

    pub fn merge(cli: &Cli, file: FileConfig) -> Result<Self, String> {
        let dev = cli.dev;
        let behind_tls_proxy = cli.behind_tls_proxy || file.behind_tls_proxy;
        let tls_mode = if dev || behind_tls_proxy {
            TlsMode::None
        } else {
            cli.tls_mode.or(file.tls_mode).unwrap_or(TlsMode::Acme)
        };

        let http_bind = cli.http_bind.or(file.http_bind).unwrap_or_else(|| {
            if dev || behind_tls_proxy {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEV_HTTP_PORT)
            } else {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_HTTP_PORT)
            }
        });

        let https_bind = if tls_mode == TlsMode::None {
            None
        } else {
            Some(
                cli.https_bind
                    .or(file.https_bind)
                    .unwrap_or_else(|| SocketAddr::new(http_bind.ip(), DEFAULT_HTTPS_PORT)),
            )
        };

        let quic_addr_discovery = cli.quic_addr_discovery || file.quic_addr_discovery;
        if quic_addr_discovery && tls_mode == TlsMode::None {
            return Err("quic_addr_discovery requires TLS (not compatible with --dev, --behind-tls-proxy, or --tls-mode none)".into());
        }
        let quic_bind = if quic_addr_discovery {
            let base_ip = https_bind.map(|a| a.ip()).unwrap_or(http_bind.ip());
            Some(
                cli.quic_bind
                    .or(file.quic_bind)
                    .unwrap_or_else(|| SocketAddr::new(base_ip, DEFAULT_RELAY_QUIC_PORT)),
            )
        } else {
            None
        };

        let hostnames = if !cli.hostnames.is_empty() {
            cli.hostnames.clone()
        } else {
            file.hostnames
        };

        let mut allow_peers = HashSet::new();
        for raw in file.allow_peers.iter().chain(cli.allow_peers.iter()) {
            let id = EndpointId::from_str(raw.trim())
                .map_err(|e| format!("invalid allow_peer {raw:?}: {e}"))?;
            allow_peers.insert(id);
        }

        let allow_peers_file = cli.allow_peers_file.clone().or(file.allow_peers_file);
        let access_token_env = cli.access_token_env.clone().or(file.access_token_env);
        let explicit_allow_all = cli.allow_all || file.allow_all;

        // Keep `--dev` safe by refusing to bind a non-loopback address unless the operator
        // explicitly configured `--behind-tls-proxy` or explicitly provided auth / `--allow-all`.
        if dev && !http_bind.ip().is_loopback() && !behind_tls_proxy {
            return Err(format!(
                "--dev is restricted to loopback addresses (got {http_bind}); use --behind-tls-proxy \
                 or configure TLS for non-loopback listeners"
            ));
        }
        let allow_all = explicit_allow_all || (dev && http_bind.ip().is_loopback());

        let raw_urls = if !cli.relay_urls.is_empty() {
            &cli.relay_urls
        } else {
            &file.relay_urls
        };
        let mut relay_urls = Vec::with_capacity(raw_urls.len());
        for raw in raw_urls {
            let parsed = RelayUrl::from_str(raw.trim())
                .map_err(|e| format!("invalid relay_url {raw:?}: {e}"))?;
            relay_urls.push(parsed);
        }
        if relay_urls.is_empty() && tls_mode != TlsMode::None {
            for host in &hostnames {
                if let Ok(parsed) = RelayUrl::from_str(&format!("https://{host}")) {
                    relay_urls.push(parsed);
                }
            }
        }

        let client_rx_bytes_per_sec = cli.client_rx_bytes_per_sec.or(file.client_rx_bytes_per_sec);
        let client_rx_burst_bytes = cli.client_rx_burst_bytes.or(file.client_rx_burst_bytes);
        if client_rx_bytes_per_sec.is_none() && client_rx_burst_bytes.is_some() {
            return Err(
                "client_rx_burst_bytes requires client_rx_bytes_per_sec to be set".into(),
            );
        }
        if let Some(bps) = client_rx_bytes_per_sec
            && bps < MIN_CLIENT_RX_BYTES_PER_SEC
        {
            return Err(format!(
                "client_rx_bytes_per_sec must be at least {MIN_CLIENT_RX_BYTES_PER_SEC}"
            ));
        }

        Ok(Self {
            dev,
            behind_tls_proxy,
            http_bind,
            https_bind,
            quic_bind,
            quic_addr_discovery,
            tls_mode,
            cert: cli.cert.clone().or(file.cert),
            key: cli.key.clone().or(file.key),
            hostnames,
            acme_contact: cli.acme_contact.clone().or(file.acme_contact),
            acme_cache_dir: cli.acme_cache_dir.clone().or(file.acme_cache_dir),
            acme_staging: cli.acme_staging || file.acme_staging,
            allow_peers,
            allow_peers_file,
            access_token_env,
            allow_all,
            client_rx_bytes_per_sec,
            client_rx_burst_bytes,
            relay_urls,
        })
    }

    pub async fn build_server_config(
        &self,
    ) -> Result<(ServerConfig, Arc<ThurmAccessControl>), String> {
        let access_token = match self.access_token_env.as_deref() {
            Some(env_name) => {
                let val = std::env::var(env_name).map_err(|_| {
                    format!("access_token_env {env_name:?} is not set in environment")
                })?;
                if val.is_empty() {
                    return Err(format!("access_token_env {env_name:?} is empty"));
                }
                Some(Zeroizing::new(val))
            }
            None => None,
        };

        let access = ThurmAccessControl::new(
            self.allow_peers.clone(),
            self.allow_peers_file.clone(),
            access_token,
            self.allow_all,
        )?;

        let tls = match self.tls_mode {
            TlsMode::None => {
                if !self.dev && !self.behind_tls_proxy {
                    return Err(
                        "tls_mode = none requires --dev or --behind-tls-proxy".into(),
                    );
                }
                None
            }
            TlsMode::Manual | TlsMode::Reloading | TlsMode::Acme => {
                let https_bind = self
                    .https_bind
                    .ok_or_else(|| "missing https_bind for TLS mode".to_owned())?;
                let cert_cfg = build_cert_config(self).await?;
                Some(TlsConfig::new(https_bind, cert_cfg))
            }
        };

        let mut limits = Limits::default();
        if let Some(bps) = self.client_rx_bytes_per_sec {
            let bps = NonZeroU32::new(bps)
                .filter(|bps| bps.get() >= MIN_CLIENT_RX_BYTES_PER_SEC)
                .ok_or_else(|| {
                    format!(
                        "client_rx_bytes_per_sec must be at least {MIN_CLIENT_RX_BYTES_PER_SEC}"
                    )
                })?;
            let mut rl = ClientRateLimit::new(bps);
            if let Some(burst) = self.client_rx_burst_bytes {
                rl.max_burst_bytes = Some(
                    NonZeroU32::new(burst)
                        .ok_or_else(|| "client_rx_burst_bytes must be > 0".to_owned())?,
                );
            }
            limits.client_rx = Some(rl);
        }

        let mut relay_cfg = RelayConfig::new(self.http_bind);
        relay_cfg.tls = tls;
        relay_cfg.limits = limits;
        relay_cfg.access = Arc::clone(&access) as Arc<dyn relay::DynAccessControl>;
        if !self.relay_urls.is_empty() {
            let urls = RelayUrls::new(self.relay_urls.clone())
                .map_err(|e| format!("invalid relay_urls: {e}"))?;
            relay_cfg.relay_urls = Some(urls);
        }

        let mut server_cfg = ServerConfig::default();
        server_cfg.relay = Some(relay_cfg);
        if let Some(quic_bind) = self.quic_bind {
            server_cfg.quic = Some(QuicConfig::new(quic_bind));
        }
        Ok((server_cfg, access))
    }
}

async fn build_cert_config(cfg: &ResolvedConfig) -> Result<CertConfig, String> {
    let builder =
        rustls::ServerConfig::builder_with_provider(iroh_relay::tls::default_provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("rustls protocol versions: {e}"))?
            .with_no_client_auth();

    match cfg.tls_mode {
        TlsMode::Manual => {
            let cert_path = cfg
                .cert
                .clone()
                .ok_or_else(|| "tls_mode=manual requires --cert / cert".to_owned())?;
            let key_path = cfg
                .key
                .clone()
                .ok_or_else(|| "tls_mode=manual requires --key / key".to_owned())?;
            let (certs, key) = tokio::task::spawn_blocking(move || {
                let certs = CertificateDer::pem_file_iter(&cert_path)
                    .map_err(|e| format!("open cert {}: {e}", cert_path.display()))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("parse cert {}: {e}", cert_path.display()))?;
                let key = PrivateKeyDer::from_pem_file(&key_path)
                    .map_err(|e| format!("read key {}: {e}", key_path.display()))?;
                Ok::<_, String>((certs, key))
            })
            .await
            .map_err(|e| format!("tls loader join: {e}"))??;
            let server_config = builder
                .with_single_cert(certs, key)
                .map_err(|e| format!("invalid TLS cert/key: {e}"))?;
            Ok(CertConfig::Manual { server_config })
        }
        TlsMode::Reloading => {
            let cert_path = cfg
                .cert
                .clone()
                .ok_or_else(|| "tls_mode=reloading requires --cert / cert".to_owned())?;
            let key_path = cfg
                .key
                .clone()
                .ok_or_else(|| "tls_mode=reloading requires --key / key".to_owned())?;
            let resolver = reloading_resolver(
                builder.crypto_provider(),
                cert_path,
                key_path,
                DEFAULT_CERT_RELOAD_INTERVAL,
            )
            .await
            .map_err(|e| format!("reloading TLS resolver: {e}"))?;
            let server_config = builder.with_cert_resolver(resolver);
            Ok(CertConfig::Manual { server_config })
        }
        TlsMode::Acme => {
            if cfg.hostnames.is_empty() {
                return Err("tls_mode=acme requires at least one --hostname / hostnames".into());
            }
            let contact = cfg
                .acme_contact
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "tls_mode=acme requires --acme-contact / acme_contact".to_owned())?;
            let contact_uri = if contact.starts_with("mailto:") {
                contact.to_owned()
            } else {
                format!("mailto:{contact}")
            };
            let mut acme = AcmeConfig::letsencrypt(!cfg.acme_staging)
                .domains(cfg.hostnames.clone())
                .contact(vec![contact_uri]);
            if let Some(ref cache_dir) = cfg.acme_cache_dir {
                acme = acme.cache_path(cache_dir.clone());
            }
            Ok(CertConfig::LetsEncrypt {
                acme_config: acme,
                server_config_builder: builder,
            })
        }
        TlsMode::None => unreachable!("TlsMode::None handled before build_cert_config"),
    }
}

/// Spawns the configured relay server along with a background allowlist reconciler that reloads
/// `allow_peers_file` independently of new handshakes and disconnects revoked file-only peers.
pub async fn spawn_server(cfg: &ResolvedConfig) -> Result<RunningRelay, String> {
    spawn_server_with_reconcile_interval(cfg, RELOAD_INTERVAL).await
}

/// Same as [`spawn_server`] with a custom periodic allowlist reconciliation interval.
pub async fn spawn_server_with_reconcile_interval(
    cfg: &ResolvedConfig,
    reconcile_interval: Duration,
) -> Result<RunningRelay, String> {
    let (server_cfg, access) = cfg.build_server_config().await?;
    let server = relay::Server::spawn(server_cfg)
        .await
        .map_err(|e| format!("spawn iroh relay server: {e}"))?;

    let reconciler = if access.has_allow_peers_file() {
        server.relay_service().cloned().map(|svc| {
            let ac = Arc::clone(&access);
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(reconcile_interval);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // First tick fires immediately; skip since startup just loaded the file.
                tick.tick().await;
                loop {
                    tick.tick().await;
                    let ac_bg = Arc::clone(&ac);
                    let svc_bg = svc.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        ac_bg.reconcile_connected(svc_bg.clients());
                    })
                    .await;
                }
            })
        })
    } else {
        None
    };

    Ok(RunningRelay {
        server: Some(server),
        access,
        reconciler,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_mode_defaults_to_loopback_3340() {
        let cli = Cli::try_parse_from(["thurm-iroh-relay", "--dev"]).unwrap();
        let resolved = ResolvedConfig::from_cli(&cli).unwrap();
        assert_eq!(
            resolved.http_bind,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEV_HTTP_PORT)
        );
        assert_eq!(resolved.tls_mode, TlsMode::None);
        assert!(resolved.https_bind.is_none());
        assert!(resolved.allow_all);
    }

    #[test]
    fn dev_mode_rejects_public_bind_from_toml_or_argv() {
        let cli = Cli::try_parse_from(["thurm-iroh-relay", "--dev"]).unwrap();
        let file = FileConfig {
            http_bind: Some("0.0.0.0:3340".parse().unwrap()),
            ..Default::default()
        };
        let err = ResolvedConfig::merge(&cli, file).unwrap_err();
        assert!(err.contains("loopback"), "{err}");

        let cli_argv =
            Cli::try_parse_from(["thurm-iroh-relay", "--dev", "--http-bind", "0.0.0.0:3340"])
                .unwrap();
        assert!(ResolvedConfig::from_cli(&cli_argv).is_err());

        // Explicit --behind-tls-proxy on wildcard container bind stays allowed.
        let cli_proxy = Cli::try_parse_from([
            "thurm-iroh-relay",
            "--behind-tls-proxy",
            "--http-bind",
            "0.0.0.0:3340",
            "--allow-all",
        ])
        .unwrap();
        assert!(ResolvedConfig::from_cli(&cli_proxy).is_ok());
    }

    #[test]
    fn behind_tls_proxy_rejects_quic_addr_discovery() {
        let cli = Cli::try_parse_from([
            "thurm-iroh-relay",
            "--behind-tls-proxy",
            "--quic-addr-discovery",
            "--allow-all",
        ])
        .unwrap();
        let err = ResolvedConfig::from_cli(&cli).unwrap_err();
        assert!(err.contains("requires TLS"), "{err}");
    }

    #[test]
    fn burst_without_rate_and_rates_below_10_are_rejected() {
        let cli = Cli::try_parse_from([
            "thurm-iroh-relay",
            "--dev",
            "--client-rx-burst-bytes",
            "65536",
        ])
        .unwrap();
        let err = ResolvedConfig::from_cli(&cli).unwrap_err();
        assert!(err.contains("client_rx_bytes_per_sec"), "{err}");

        let cli_9 = Cli::try_parse_from([
            "thurm-iroh-relay",
            "--dev",
            "--client-rx-bytes-per-sec",
            "9",
        ])
        .unwrap();
        let err_9 = ResolvedConfig::from_cli(&cli_9).unwrap_err();
        assert!(err_9.contains("at least 10"), "{err_9}");

        let cli_10 = Cli::try_parse_from([
            "thurm-iroh-relay",
            "--dev",
            "--client-rx-bytes-per-sec",
            "10",
        ])
        .unwrap();
        assert_eq!(
            ResolvedConfig::from_cli(&cli_10)
                .unwrap()
                .client_rx_bytes_per_sec,
            Some(10)
        );
    }
}
