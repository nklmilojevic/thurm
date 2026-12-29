//! `thurm iroh`: manage the daemon's peer-to-peer Iroh QUIC listener and paired peers.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Subcommand;
use thurm_client::{Client, ConnectOptions};
use thurm_proto::{IrohRevokeOutcome, IrohStatus, Request, Response};

type R = Result<ExitCode, Box<dyn std::error::Error>>;

const TIMEOUT: Duration = Duration::from_secs(15);
const RELAY_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const IROH_CHALLENGE_HEADER: &str = "X-Iroh-Challenge";
const IROH_RESPONSE_HEADER: &str = "X-Iroh-Response";
/// RFC 6455 §1.3 standard WebSocket key and its precomputed `Sec-WebSocket-Accept` digest so
/// `relay-check` verifies a genuine `/relay` WebSocket upgrade without extra crypto crates.
const WS_PROBE_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const WS_PROBE_EXPECTED_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
const IROH_RELAY_SUBPROTOCOLS: [&str; 3] = ["iroh-relay-v3", "iroh-relay-v2", "iroh-relay-v1"];
const IROH_RELAY_SUBPROTOCOLS_HEADER: &str = "iroh-relay-v3, iroh-relay-v2, iroh-relay-v1";

#[derive(Subcommand)]
pub enum IrohCmd {
    /// Show whether the daemon serves over Iroh, its EndpointId, relay URL, and allowlisted peers.
    Status,
    /// Print this daemon's Iroh EndpointId (or the local desktop client's with `--client`).
    Id {
        /// Print the local desktop client's EndpointId instead of the daemon's.
        #[arg(long)]
        client: bool,
    },
    /// Enable `[iroh.listen]` in `config.toml` and reload the daemon.
    Enable {
        /// Optional custom `https://` Iroh relay URL (omit to use n0 default relays).
        #[arg(long, value_name = "URL")]
        relay: Option<String>,
        /// Disable public Pkarr/DNS endpoint discovery.
        #[arg(long, conflicts_with = "discovery")]
        no_discovery: bool,
        /// Enable public Pkarr/DNS endpoint discovery.
        #[arg(long, conflicts_with = "no_discovery")]
        discovery: bool,
    },
    /// Disable `[iroh.listen]` in `config.toml` and reload the daemon.
    Disable,
    /// Authorize a paired peer by name and 64-character hex EndpointId.
    Authorize {
        name: String,
        endpoint_id: String,
    },
    /// Revoke a paired peer by name (disconnects active sessions and removes its pairing).
    Revoke { name: String },
    /// Probe an Iroh relay server (checks `/generate_204` with `X-Iroh-Challenge`, falling back to
    /// `/ping` on built-in HTTPS listeners where `/generate_204` is served on the HTTP listener).
    RelayCheck {
        /// Relay URL to probe (defaults to `iroh.listen.relay_url` in `config.toml`).
        #[arg(value_name = "URL")]
        url: Option<String>,
        /// Allow probing an `http://` URL (for local `thurm-iroh-relay --dev` testing only).
        #[arg(long)]
        allow_insecure_http: bool,
    },
}

/// Handles `thurm iroh` subcommands that operate on local files/config (`id --client`, `enable`,
/// `disable`, `relay-check`) without requiring an active daemon connection.
pub fn run_local(action: IrohCmd, json: bool) -> R {
    match action {
        IrohCmd::Id { client: true } => {
            let endpoint_id = thurm_remote::iroh::iroh_client_endpoint_id()?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "scope": "client",
                        "endpoint_id": endpoint_id,
                    }))?
                );
            } else {
                println!("{endpoint_id}");
            }
            Ok(ExitCode::SUCCESS)
        }
        IrohCmd::Enable {
            relay,
            no_discovery,
            discovery,
        } => {
            let relay_clean = relay
                .as_deref()
                .map(thurm_config::validate_iroh_relay_url)
                .transpose()?;
            let discovery_override = if no_discovery {
                Some(false)
            } else if discovery {
                Some(true)
            } else {
                None
            };
            persist_iroh_listen_enabled(relay_clean.as_deref(), discovery_override)?;
            let status = reload_and_fetch_status()?;
            finish_enable_disable(true, status, json)
        }
        IrohCmd::Disable => {
            persist_iroh_listen_disabled()?;
            let status = reload_and_fetch_status()?;
            finish_enable_disable(false, status, json)
        }
        IrohCmd::RelayCheck {
            url,
            allow_insecure_http,
        } => run_relay_check(url.as_deref(), allow_insecure_http, json),
        _ => unreachable!("run_local handles only local iroh subcommands"),
    }
}

/// Handles `thurm iroh` subcommands that talk to the daemon over its RPC socket.
pub fn run_connected(c: &Client, action: IrohCmd, json: bool) -> R {
    match action {
        IrohCmd::Status => {
            let Response::IrohStatus(status) =
                c.request_timeout(Request::IrohStatus, Some(TIMEOUT))?
            else {
                return Err("unexpected response".into());
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                print!("{}", describe_status(&status));
            }
            Ok(ExitCode::SUCCESS)
        }
        IrohCmd::Id { client: false } => {
            let Response::IrohStatus(status) =
                c.request_timeout(Request::IrohStatus, Some(TIMEOUT))?
            else {
                return Err("unexpected response".into());
            };
            let Some(endpoint_id) = status.endpoint_id else {
                if let Some(err) = status.error {
                    return Err(format!("iroh listener is not running: {err}").into());
                }
                return Err(
                    "iroh listener is not running (run `thurm iroh enable` first, or pass `--client` for this machine's client ID)"
                        .into(),
                );
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "scope": "daemon",
                        "endpoint_id": endpoint_id,
                    }))?
                );
            } else {
                println!("{endpoint_id}");
            }
            Ok(ExitCode::SUCCESS)
        }
        IrohCmd::Authorize { name, endpoint_id } => {
            let (name, endpoint_id) = validate_authorize_args(&name, &endpoint_id)?;
            let Response::IrohStatus(status) = c.request_timeout(
                Request::IrohAuthorizePeer { name, endpoint_id },
                Some(TIMEOUT),
            )?
            else {
                return Err("unexpected response".into());
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                print!("{}", describe_status(&status));
            }
            Ok(ExitCode::SUCCESS)
        }
        IrohCmd::Revoke { name } => {
            let name = validate_revoke_name(&name)?;
            let Response::IrohRevokeOutcome(outcome) = c.request_timeout(
                Request::IrohRevokePeer { name: name.clone() },
                Some(TIMEOUT),
            )?
            else {
                return Err("unexpected response".into());
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&format_revoke_json(&name, &outcome))?
                );
            } else {
                print!("{}", format_revoke_text(&name, &outcome));
            }
            Ok(ExitCode::SUCCESS)
        }
        IrohCmd::Id { client: true }
        | IrohCmd::Enable { .. }
        | IrohCmd::Disable
        | IrohCmd::RelayCheck { .. } => {
            unreachable!("local iroh subcommands handled in run_local")
        }
    }
}

fn validate_authorize_args(name: &str, endpoint_id: &str) -> Result<(String, String), String> {
    let trimmed_name = name.trim();
    thurm_remote::pairing::validate_device_name(trimmed_name)?;
    let canonical_id = thurm_config::validate_iroh_endpoint_id(endpoint_id)?;
    Ok((trimmed_name.to_owned(), canonical_id))
}

fn validate_revoke_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("peer name cannot be empty".into());
    }
    Ok(trimmed.to_owned())
}

fn persist_iroh_listen_enabled(
    relay_url: Option<&str>,
    discovery: Option<bool>,
) -> Result<(), String> {
    if let Some(url) = relay_url {
        thurm_config::validate_iroh_relay_url(url)?;
    }
    let mut owned: Vec<(&str, String)> = vec![("iroh.listen.enabled", "true".to_owned())];
    if let Some(d) = discovery {
        owned.push((
            "iroh.listen.discovery",
            if d { "true" } else { "false" }.to_owned(),
        ));
    }
    if let Some(url) = relay_url {
        owned.push((
            "iroh.listen.relay_url",
            toml_edit::Value::from(url).to_string(),
        ));
    }
    let refs: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    thurm_config::write_settings(&refs)
}

fn persist_iroh_listen_disabled() -> Result<(), String> {
    thurm_config::write_settings(&[("iroh.listen.enabled", "false")])
}

fn format_revoke_json(name: &str, outcome: &IrohRevokeOutcome) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "removed_paired": outcome.removed_paired,
        "revoked": outcome.still_statically_allowed.is_empty(),
        "revoked_endpoint_ids": outcome.revoked_endpoint_ids,
        "still_statically_allowed": outcome.still_statically_allowed,
        "status": outcome.status,
    })
}

fn format_revoke_text(name: &str, outcome: &IrohRevokeOutcome) -> String {
    let mut out = String::new();
    if outcome.still_statically_allowed.is_empty() {
        out.push_str(&format!("Revoked peer {name}.\n"));
    } else if outcome.revoked_endpoint_ids.is_empty() {
        out.push_str(&format!(
            "Removed pairing {name}, but access was NOT revoked.\n"
        ));
        out.push_str(&format!(
            "warning: endpoint(s) remain statically allowlisted in [[iroh.listen.peers]]: {}\n",
            outcome.still_statically_allowed.join(", ")
        ));
        out.push_str(
            "Edit config.toml to remove those [[iroh.listen.peers]] entries and reload the daemon to disconnect and revoke access.\n",
        );
    } else {
        out.push_str(&format!(
            "Removed pairing {name} and revoked access for {}.\n",
            outcome.revoked_endpoint_ids.join(", ")
        ));
        out.push_str(&format!(
            "warning: endpoint(s) remain statically allowlisted in [[iroh.listen.peers]]: {}\n",
            outcome.still_statically_allowed.join(", ")
        ));
        out.push_str(
            "Edit config.toml to remove those [[iroh.listen.peers]] entries and reload the daemon to disconnect and revoke access.\n",
        );
    }
    out.push_str(&describe_status(&outcome.status));
    out
}

fn finish_enable_disable(enabled: bool, status: Option<IrohStatus>, json: bool) -> R {
    let check_err = status
        .as_ref()
        .and_then(|s| check_post_reload_status(enabled, s).err());
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "enabled": enabled,
                "reloaded": status.is_some(),
                "status": status,
            }))?
        );
    } else if let Some(s) = &status {
        print!("{}", describe_status(s));
    } else if enabled {
        println!("Enabled [iroh.listen] in config (start thurmd to listen).");
    } else {
        println!("Disabled [iroh.listen] in config.");
    }
    if let Some(err) = check_err {
        return Err(err.into());
    }
    Ok(ExitCode::SUCCESS)
}

fn check_post_reload_status(enabled: bool, status: &IrohStatus) -> Result<(), String> {
    if enabled {
        if let Some(err) = &status.error {
            return Err(format!("saved config, but iroh listener failed: {err}"));
        }
        if !status.running {
            return Err(
                "saved config, but iroh listener is not running after daemon reload".into(),
            );
        }
    } else if status.running || status.enabled {
        return Err(
            "saved config, but iroh listener is still enabled after daemon reload".into(),
        );
    }
    Ok(())
}

fn reload_and_fetch_status() -> Result<Option<IrohStatus>, String> {
    let c = match Client::connect(
        ConnectOptions {
            client_name: "thurm-cli",
            ..Default::default()
        },
        |_| {},
        || {},
    ) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    c.request_timeout(Request::ReloadConfig, Some(TIMEOUT))
        .map_err(|e| format!("saved config, but daemon reload failed: {e}"))?;
    match c
        .request_timeout(Request::IrohStatus, Some(TIMEOUT))
        .map_err(|e| format!("saved config, but failed to query iroh status: {e}"))?
    {
        Response::IrohStatus(status) => Ok(Some(status)),
        other => Err(format!(
            "saved config, but daemon returned unexpected status reply: {other:?}"
        )),
    }
}

/// Updates `text` (TOML config) to enable `[iroh.listen]`, optionally overriding `discovery` and
/// `relay_url`, while preserving existing comments, `discovery` (when `None`), and
/// `[[iroh.listen.peers]]`.
#[cfg(test)]
pub(crate) fn with_iroh_listen_enabled(
    text: &str,
    relay_url: Option<&str>,
    discovery: Option<bool>,
) -> Result<String, String> {
    if let Some(url) = relay_url {
        thurm_config::validate_iroh_relay_url(url)?;
    }
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| format!("invalid config.toml: {e}"))?;
    let listen = ensure_iroh_listen_table(&mut doc)?;
    listen["enabled"] = toml_edit::value(true);
    if let Some(d) = discovery {
        listen["discovery"] = toml_edit::value(d);
    }
    if let Some(url) = relay_url {
        listen["relay_url"] = toml_edit::value(url);
    }
    let out = doc.to_string();
    thurm_config::Config::parse(&out).map_err(|e| format!("resulting config is invalid: {e}"))?;
    Ok(out)
}

/// Updates `text` (TOML config) to disable `[iroh.listen]` (`enabled = false`).
#[cfg(test)]
pub(crate) fn with_iroh_listen_disabled(text: &str) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| format!("invalid config.toml: {e}"))?;
    let listen = ensure_iroh_listen_table(&mut doc)?;
    listen["enabled"] = toml_edit::value(false);
    let out = doc.to_string();
    thurm_config::Config::parse(&out).map_err(|e| format!("resulting config is invalid: {e}"))?;
    Ok(out)
}

#[cfg(test)]
fn ensure_iroh_listen_table(
    doc: &mut toml_edit::DocumentMut,
) -> Result<&mut toml_edit::Table, String> {
    if !doc.contains_key("iroh") {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        doc["iroh"] = toml_edit::Item::Table(t);
    }
    let iroh_tbl = doc["iroh"]
        .as_table_mut()
        .ok_or("`iroh` in config.toml is not a table")?;
    if !iroh_tbl.contains_key("listen") {
        iroh_tbl["listen"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    iroh_tbl["listen"]
        .as_table_mut()
        .ok_or_else(|| "`iroh.listen` in config.toml is not a table".to_owned())
}

pub(crate) fn describe_status(s: &IrohStatus) -> String {
    let mut out = String::new();
    let state = if s.running {
        "running"
    } else if s.enabled {
        "enabled (not running)"
    } else {
        "disabled"
    };
    out.push_str(&format!("iroh: {state}\n"));
    if let Some(id) = &s.endpoint_id {
        out.push_str(&format!("endpoint_id: {id}\n"));
    }
    if let Some(relay) = &s.relay_url {
        out.push_str(&format!("relay_url: {relay}\n"));
    }
    if let Some(err) = &s.error {
        out.push_str(&format!("error: {err}\n"));
    }
    if s.paired_peers.is_empty() {
        out.push_str("peers: (none)\n");
    } else {
        out.push_str(&format!("peers ({}):\n", s.paired_peers.len()));
        for peer in &s.paired_peers {
            let name = peer.name.as_deref().unwrap_or("-");
            out.push_str(&format!(
                "  {name:<16}  {}  [{}]\n",
                peer.endpoint_id, peer.source
            ));
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RelayCheckReport {
    relay_url: String,
    probe_url: String,
    probe_mode: &'static str,
    status: u16,
    challenge_verified: bool,
    latency_ms: u64,
}

fn validate_relay_check_url(raw: &str, allow_insecure_http: bool) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("relay URL cannot be empty".into());
    }
    if allow_insecure_http && let Some(rest) = trimmed.strip_prefix("http://") {
        let https_equiv = format!("https://{rest}");
        let normalized_https = thurm_config::validate_iroh_relay_url(&https_equiv)?;
        return Ok(format!(
            "http://{}",
            normalized_https
                .strip_prefix("https://")
                .unwrap_or(rest)
        ));
    }
    thurm_config::validate_iroh_relay_url(trimmed)
}

fn is_loopback_relay_url(normalized_url: &str) -> bool {
    let Ok(uri) = normalized_url.parse::<ureq::http::Uri>() else {
        return false;
    };
    let Some(host) = uri.host() else {
        return false;
    };
    let host = host.trim_matches(['[', ']']);
    if host.eq_ignore_ascii_case("localhost") || host.to_ascii_lowercase().ends_with(".localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(std::net::IpAddr::V6(v6)) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

/// Resolves the single effective proxy shared by both `/generate_204` and the HTTPS `/relay`
/// WebSocket fallback.
///
/// Loopback relays and `NO_PROXY` hosts bypass proxies. Because `thurm-cli` builds `ureq` without
/// the `socks-proxy` feature, SOCKS environment proxies fall back to direct routing with a single
/// warning so both probes take the exact same route.
fn resolve_effective_proxy(
    normalized: &str,
    env_proxy: Option<ureq::Proxy>,
) -> Result<Option<ureq::Proxy>, String> {
    if is_loopback_relay_url(normalized) {
        return Ok(None);
    }
    let uri = normalized.parse::<ureq::http::Uri>().ok();
    let Some(p) = env_proxy else {
        return Ok(None);
    };
    if uri.as_ref().is_some_and(|u| p.is_no_proxy(u)) {
        return Ok(None);
    }
    match p.protocol() {
        ureq::ProxyProtocol::Http | ureq::ProxyProtocol::Https => Ok(Some(p)),
        other if !p.resolve_target() => Err(format!(
            "relay-check does not support {other:?} remote-DNS SOCKS proxies; refusing to bypass proxy and leak local DNS"
        )),
        other => {
            eprintln!(
                "warning: ignoring unsupported {other:?} environment proxy for relay-check; connecting directly"
            );
            Ok(None)
        }
    }
}

fn probe_relay(relay_url: &str, allow_insecure_http: bool) -> Result<RelayCheckReport, String> {
    let normalized = validate_relay_check_url(relay_url, allow_insecure_http)?;
    let base = normalized.trim_end_matches('/');
    let probe_url = format!("{base}/generate_204");
    let challenge = format!(
        "thurm_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let expected_response = format!("response {challenge}");

    let effective_proxy = resolve_effective_proxy(&normalized, ureq::Proxy::try_from_env())?;

    let cfg_builder = ureq::Agent::config_builder()
        .timeout_global(Some(RELAY_PROBE_TIMEOUT))
        .max_redirects(0)
        .http_status_as_error(false)
        .proxy(effective_proxy.clone())
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::Rustls)
                .unversioned_rustls_crypto_provider(Arc::new(
                    rustls::crypto::aws_lc_rs::default_provider(),
                ))
                .build(),
        );
    let agent: ureq::Agent = cfg_builder.build().into();

    let started = Instant::now();
    let resp = agent
        .get(&probe_url)
        .header(IROH_CHALLENGE_HEADER, &challenge)
        .call()
        .map_err(|e| format!("probe {probe_url} failed: {e}"))?;
    let latency_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    let status = resp.status().as_u16();
    let got_response = resp
        .headers()
        .get(IROH_RESPONSE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    let challenge_verified = got_response == Some(expected_response.as_str());

    if (300..400).contains(&status) {
        return Err(format!(
            "relay probe {probe_url} returned redirect HTTP {status} (redirects are not followed)"
        ));
    }
    if status == 204 {
        if !challenge_verified {
            return Err(format!(
                "relay probe {probe_url} returned 204 but did not echo {IROH_RESPONSE_HEADER} challenge (target may not be an Iroh relay)"
            ));
        }
        return Ok(RelayCheckReport {
            relay_url: normalized,
            probe_url,
            probe_mode: "challenge",
            status,
            challenge_verified: true,
            latency_ms,
        });
    }

    // In `iroh-relay` 1.7, a relay running built-in TLS serves `/generate_204` on its plain HTTP
    // captive-portal listener while the HTTPS listener serves `/relay` (WebSocket) and `/ping`.
    // Never accept `/ping` 200 OK or a bare `101` alone as relay proof: open a direct TLS stream
    // to `/relay`, complete the RFC 6455 WebSocket upgrade negotiating a supported `iroh-relay-v*`
    // subprotocol, AND verify the initial 17-byte `FrameType::ServerChallenge` handshake frame.
    if status == 404 && normalized.starts_with("https://") {
        let base_owned = base.to_owned();
        return probe_https_relay_websocket(
            &base_owned,
            &probe_url,
            normalized,
            effective_proxy.as_ref(),
        );
    }

    Err(format!(
        "relay probe {probe_url} returned HTTP {status} (expected 204 No Content)"
    ))
}

const MAX_UPGRADE_HEADER_BYTES: usize = 16 * 1024;

/// Wrapper around `TcpStream` that tightens `SO_RCVTIMEO`/`SO_SNDTIMEO` before every I/O call so
/// the entire multi-step fallback (connect + proxy tunnel + TLS + HTTP upgrade + challenge read)
/// strictly obeys one overall wall-clock deadline.
struct DeadlineTcpStream {
    inner: std::net::TcpStream,
    deadline: Instant,
}

fn resolve_addrs_with_deadline(
    host: &str,
    port: u16,
    deadline: Instant,
    label: &str,
) -> Result<Vec<std::net::SocketAddr>, String> {
    use std::net::{IpAddr, SocketAddr, ToSocketAddrs as _};

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format!("probe {label} timed out"));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let host_owned = host.to_owned();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("iroh-relay-dns".into())
        .spawn(move || {
            let res = (host_owned.as_str(), port)
                .to_socket_addrs()
                .map(|it| it.collect::<Vec<_>>());
            let _ = tx.send(res);
        })
        .map_err(|e| format!("spawn DNS resolver for {host}:{port}: {e}"))?;

    let addrs = match rx.recv_timeout(remaining) {
        Ok(Ok(addrs)) => addrs,
        Ok(Err(e)) => return Err(format!("resolve {host}:{port}: {e}")),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            return Err(format!("resolve {host}:{port} timed out"));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            return Err(format!("resolve {host}:{port}: resolver thread aborted"));
        }
    };
    if addrs.is_empty() {
        return Err(format!("resolve {host}:{port}: no addresses"));
    }
    Ok(addrs)
}

impl DeadlineTcpStream {
    fn connect_host(host: &str, port: u16, deadline: Instant, label: &str) -> Result<Self, String> {
        use std::net::TcpStream;

        let addrs = resolve_addrs_with_deadline(host, port, deadline, label)?;
        let mut last_err = None;
        for addr in addrs {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!("probe {label} timed out"));
            }
            match TcpStream::connect_timeout(&addr, remaining) {
                Ok(inner) => return Ok(Self { inner, deadline }),
                Err(e) => last_err = Some(e),
            }
        }
        Err(format!(
            "connect {label}: {}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "timed out".into())
        ))
    }

    fn apply_remaining_timeout(&self) -> std::io::Result<()> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "relay probe deadline exceeded",
            ));
        }
        self.inner.set_read_timeout(Some(remaining))?;
        self.inner.set_write_timeout(Some(remaining))?;
        Ok(())
    }
}

impl std::io::Read for DeadlineTcpStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.apply_remaining_timeout()?;
        self.inner.read(buf)
    }
}

impl std::io::Write for DeadlineTcpStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.apply_remaining_timeout()?;
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.apply_remaining_timeout()?;
        self.inner.flush()
    }
}

trait ReadWrite: std::io::Read + std::io::Write {}
impl<T: std::io::Read + std::io::Write> ReadWrite for T {}

fn build_probe_tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Ok(Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol versions: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth(),
    ))
}

fn establish_http_connect_tunnel<S: std::io::Read + std::io::Write>(
    mut stream: S,
    target_authority: &str,
    proxy_auth: Option<(&str, &str)>,
    ws_url: &str,
) -> Result<(S, Vec<u8>), String> {
    use base64::Engine as _;

    let mut req = format!(
        "CONNECT {target_authority} HTTP/1.1\r\nHost: {target_authority}\r\n"
    );
    if let Some((user, pass)) = proxy_auth {
        let creds = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        req.push_str(&format!("Proxy-Authorization: Basic {creds}\r\n"));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| format!("proxy CONNECT for {ws_url} write failed: {e}"))?;

    let (header_bytes, leftover) =
        read_http_headers_bounded(&mut stream, MAX_UPGRADE_HEADER_BYTES, ws_url)?;
    let status = parse_http_status_code(&header_bytes, ws_url)?;
    if status != 200 {
        return Err(format!(
            "proxy CONNECT for {ws_url} failed with HTTP {status}"
        ));
    }
    Ok((stream, leftover))
}

fn probe_https_relay_websocket(
    base: &str,
    generate_204_url: &str,
    normalized: String,
    proxy: Option<&ureq::Proxy>,
) -> Result<RelayCheckReport, String> {
    let uri: ureq::http::Uri = base
        .parse()
        .map_err(|e| format!("invalid relay URI {base}: {e}"))?;
    let host_raw = uri
        .host()
        .ok_or_else(|| format!("relay URL {base} missing host"))?;
    let port = uri.port_u16().unwrap_or(443);
    let path_prefix = uri.path().trim_end_matches('/');
    let ws_url = format!("{base}/relay");

    let host_unbracketed = host_raw.trim_matches(['[', ']']);
    let host_header = if port == 443 {
        host_raw.to_owned()
    } else {
        format!("{host_raw}:{port}")
    };
    let target_authority = format!("{host_raw}:{port}");

    let tls_cfg = build_probe_tls_config()?;
    let server_name = rustls::pki_types::ServerName::try_from(host_unbracketed.to_owned())
        .map_err(|e| format!("invalid TLS server name {host_unbracketed}: {e}"))?;

    let started = Instant::now();
    let deadline = started + RELAY_PROBE_TIMEOUT;

    let transport: Box<dyn ReadWrite> = if let Some(p) = proxy {
        match p.protocol() {
            ureq::ProxyProtocol::Http | ureq::ProxyProtocol::Https => {
                let proxy_host = p.host().trim_matches(['[', ']']);
                let proxy_port = p.port();
                let proxy_tcp =
                    DeadlineTcpStream::connect_host(proxy_host, proxy_port, deadline, &ws_url)?;
                let proxy_auth = match (p.username(), p.password()) {
                    (Some(u), Some(pw)) => Some((u, pw)),
                    (Some(u), None) => Some((u, "")),
                    _ => None,
                };
                if p.protocol() == ureq::ProxyProtocol::Https {
                    let proxy_sni =
                        rustls::pki_types::ServerName::try_from(proxy_host.to_owned())
                            .map_err(|e| format!("invalid proxy TLS server name: {e}"))?;
                    let proxy_tls_conn = rustls::ClientConnection::new(Arc::clone(&tls_cfg), proxy_sni)
                        .map_err(|e| format!("proxy TLS init for {ws_url}: {e}"))?;
                    let proxy_tls = rustls::StreamOwned::new(proxy_tls_conn, proxy_tcp);
                    let (tunneled, leftover) = establish_http_connect_tunnel(
                        proxy_tls,
                        &target_authority,
                        proxy_auth,
                        &ws_url,
                    )?;
                    Box::new(PrefixedStream {
                        prefix: std::io::Cursor::new(leftover),
                        inner: tunneled,
                    })
                } else {
                    let (tunneled, leftover) = establish_http_connect_tunnel(
                        proxy_tcp,
                        &target_authority,
                        proxy_auth,
                        &ws_url,
                    )?;
                    Box::new(PrefixedStream {
                        prefix: std::io::Cursor::new(leftover),
                        inner: tunneled,
                    })
                }
            }
            other => {
                return Err(format!(
                    "probe {ws_url} cannot tunnel WebSocket fallback through unsupported proxy protocol {other:?}"
                ));
            }
        }
    } else {
        Box::new(DeadlineTcpStream::connect_host(
            host_unbracketed,
            port,
            deadline,
            &ws_url,
        )?)
    };

    let tls_conn = rustls::ClientConnection::new(tls_cfg, server_name)
        .map_err(|e| format!("TLS client init for {ws_url}: {e}"))?;
    let tls_stream = rustls::StreamOwned::new(tls_conn, transport);
    probe_relay_websocket_over_stream(
        tls_stream,
        &host_header,
        path_prefix,
        &ws_url,
        generate_204_url,
        normalized,
        started,
        deadline,
    )
}

struct PrefixedStream<S> {
    prefix: std::io::Cursor<Vec<u8>>,
    inner: S,
}

impl<S: std::io::Read> std::io::Read for PrefixedStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.prefix.read(buf)?;
        if n > 0 {
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl<S: std::io::Write> std::io::Write for PrefixedStream<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Reads HTTP response headers up to `max_bytes` strictly BEFORE allocating unbounded memory,
/// returning `(header_bytes, leftover_body_bytes)`.
fn read_http_headers_bounded<R: std::io::Read>(
    reader: &mut R,
    max_bytes: usize,
    ws_url: &str,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(pos) = find_header_end(&buf) {
            let leftover = buf.split_off(pos);
            return Ok((buf, leftover));
        }
        if buf.len() >= max_bytes {
            return Err(format!(
                "probe {ws_url} response headers exceeded {max_bytes} bytes"
            ));
        }
        let max_read = (max_bytes - buf.len()).min(chunk.len());
        let n = reader
            .read(&mut chunk[..max_read])
            .map_err(|e| format!("probe {ws_url} header read failed: {e}"))?;
        if n == 0 {
            return Err(format!("probe {ws_url} closed before end of headers"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    if let Some(idx) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some(idx + 4);
    }
    if let Some(idx) = buf.windows(2).position(|w| w == b"\n\n") {
        return Some(idx + 2);
    }
    None
}

fn parse_http_status_code(header_bytes: &[u8], ws_url: &str) -> Result<u16, String> {
    let first_line_end = header_bytes
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(header_bytes.len());
    let first_line = std::str::from_utf8(&header_bytes[..first_line_end])
        .map_err(|_| format!("probe {ws_url} returned non-UTF-8 HTTP status line"))?;
    let mut parts = first_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    let code_str = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(format!("probe {ws_url} returned malformed HTTP status line"));
    }
    code_str
        .parse::<u16>()
        .map_err(|_| format!("probe {ws_url} returned malformed HTTP status code"))
}

#[allow(clippy::too_many_arguments)]
fn probe_relay_websocket_over_stream<S: std::io::Read + std::io::Write>(
    mut stream: S,
    host_header: &str,
    path_prefix: &str,
    ws_url: &str,
    generate_204_url: &str,
    normalized: String,
    started: Instant,
    deadline: Instant,
) -> Result<RelayCheckReport, String> {
    use std::io::Read as _;

    if Instant::now() >= deadline {
        return Err(format!("probe {ws_url} timed out"));
    }
    let req = format!(
        "GET {path_prefix}/relay HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: {WS_PROBE_KEY}\r\n\
         Sec-WebSocket-Protocol: {IROH_RELAY_SUBPROTOCOLS_HEADER}\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| format!("probe {ws_url} write failed: {e}"))?;

    let (header_bytes, leftover) =
        read_http_headers_bounded(&mut stream, MAX_UPGRADE_HEADER_BYTES, ws_url)?;
    let ws_status = parse_http_status_code(&header_bytes, ws_url)?;
    if (300..400).contains(&ws_status) {
        return Err(format!(
            "relay probe {ws_url} returned redirect HTTP {ws_status} (redirects are not followed)"
        ));
    }

    let mut upgrade_ok = false;
    let mut accept_ok = false;
    let mut negotiated_proto: Option<String> = None;
    let header_text = String::from_utf8_lossy(&header_bytes);
    for line in header_text.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let val = v.trim();
            if k.eq_ignore_ascii_case("upgrade") && val.eq_ignore_ascii_case("websocket") {
                upgrade_ok = true;
            } else if k.eq_ignore_ascii_case("sec-websocket-accept")
                && val == WS_PROBE_EXPECTED_ACCEPT
            {
                accept_ok = true;
            } else if k.eq_ignore_ascii_case("sec-websocket-protocol")
                && IROH_RELAY_SUBPROTOCOLS.contains(&val)
            {
                negotiated_proto = Some(val.to_owned());
            }
        }
    }

    if ws_status != 101 || !upgrade_ok || !accept_ok || negotiated_proto.is_none() {
        return Err(format!(
            "relay probe {generate_204_url} returned HTTP 404 and {ws_url} did not complete an \
             Iroh WebSocket relay upgrade (HTTP {ws_status}, upgrade_ok={upgrade_ok}, \
             accept_ok={accept_ok}, protocol={negotiated_proto:?})"
        ));
    }

    if Instant::now() >= deadline {
        return Err(format!("probe {ws_url} timed out"));
    }
    let mut framed = std::io::Cursor::new(leftover).chain(stream);
    read_iroh_server_challenge_frame(&mut framed).map_err(|e| {
        format!(
            "relay probe {ws_url} upgraded to WebSocket (protocol={negotiated_proto:?}) but \
             did not send a valid Iroh ServerChallenge handshake frame: {e}"
        )
    })?;
    let ws_latency_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    Ok(RelayCheckReport {
        relay_url: normalized,
        probe_url: ws_url.to_owned(),
        probe_mode: "websocket",
        status: ws_status,
        challenge_verified: false,
        latency_ms: ws_latency_ms,
    })
}

fn read_iroh_server_challenge_frame(mut reader: impl std::io::Read) -> Result<(), String> {
    // Parse one unmasked RFC 6455 server->client binary WebSocket frame. An authentic Iroh relay
    // immediately emits `FrameType::ServerChallenge` (QUIC varint tag 0x00) + 16-byte random
    // challenge = 17 payload bytes.
    let mut header = [0u8; 2];
    reader
        .read_exact(&mut header)
        .map_err(|e| format!("reading WebSocket frame header: {e}"))?;
    let fin = (header[0] & 0x80) != 0;
    let rsv = header[0] & 0x70;
    let opcode = header[0] & 0x0f;
    let masked = (header[1] & 0x80) != 0;
    let len_code = header[1] & 0x7f;
    if !fin || rsv != 0 || opcode != 0x02 || masked {
        return Err(format!(
            "unexpected WebSocket frame header (b0=0x{:02x}, b1=0x{:02x})",
            header[0], header[1]
        ));
    }
    let payload_len: usize = match len_code {
        0..=125 => len_code as usize,
        126 => {
            let mut ext = [0u8; 2];
            reader
                .read_exact(&mut ext)
                .map_err(|e| format!("reading extended WebSocket length: {e}"))?;
            u16::from_be_bytes(ext) as usize
        }
        _ => return Err("unexpected oversized WebSocket handshake frame".into()),
    };
    if payload_len != 17 {
        return Err(format!(
            "expected 17-byte Iroh ServerChallenge payload (got {payload_len} bytes)"
        ));
    }
    let mut payload = [0u8; 17];
    reader
        .read_exact(&mut payload)
        .map_err(|e| format!("reading Iroh ServerChallenge payload: {e}"))?;
    if payload[0] != 0x00 {
        return Err(format!(
            "expected Iroh FrameType::ServerChallenge tag 0x00 (got 0x{:02x})",
            payload[0]
        ));
    }
    Ok(())
}

fn run_relay_check(url: Option<&str>, allow_insecure_http: bool, json: bool) -> R {
    let target = match url {
        Some(u) => u.to_owned(),
        None => {
            let cfg = thurm_config::Config::load()?;
            cfg.iroh_listen.relay_url.ok_or(
                "no relay URL provided and iroh.listen.relay_url is not set in config.toml \
                 (pass a URL, e.g. `thurm iroh relay-check https://relay.example.com`)",
            )?
        }
    };
    let report = probe_relay(&target, allow_insecure_http)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": true,
                "relay_url": report.relay_url,
                "probe_url": report.probe_url,
                "probe_mode": report.probe_mode,
                "status": report.status,
                "challenge_verified": report.challenge_verified,
                "latency_ms": report.latency_ms,
            }))?
        );
    } else if report.challenge_verified {
        println!(
            "OK  {}  (HTTP {} via /generate_204, challenge verified, {} ms)",
            report.relay_url, report.status, report.latency_ms
        );
    } else {
        println!(
            "OK  {}  (HTTP {} via /relay WebSocket upgrade, built-in HTTPS listener, {} ms)",
            report.relay_url, report.status, report.latency_ms
        );
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use thurm_proto::IrohPeerInfo;

    #[test]
    fn toml_enable_and_disable_preserves_comments_and_peers() {
        let base = r#"# User comment
[iroh.listen]
enabled = false

[[iroh.listen.peers]]
name = "laptop"
endpoint_id = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6"
"#;
        let enabled = with_iroh_listen_enabled(base, Some("https://relay.example.com"), Some(false))
            .expect("enable with relay and no_discovery");
        assert!(enabled.contains("# User comment"));
        let cfg = thurm_config::Config::parse(&enabled).expect("valid config");
        assert!(cfg.iroh_listen.enabled);
        assert!(!cfg.iroh_listen.discovery);
        assert_eq!(
            cfg.iroh_listen.relay_url.as_deref(),
            Some("https://relay.example.com")
        );
        assert_eq!(cfg.iroh_listen.peers.len(), 1);
        assert_eq!(cfg.iroh_listen.peers[0].name.as_deref(), Some("laptop"));

        let disabled = with_iroh_listen_disabled(&enabled).expect("disable");
        let cfg2 = thurm_config::Config::parse(&disabled).expect("valid config");
        assert!(!cfg2.iroh_listen.enabled);
        assert!(!cfg2.iroh_listen.discovery);
        assert_eq!(cfg2.iroh_listen.peers.len(), 1);

        // Re-enabling without specifying discovery preserves `discovery = false`!
        let reenabled = with_iroh_listen_enabled(&disabled, None, None).expect("re-enable");
        let cfg3 = thurm_config::Config::parse(&reenabled).expect("valid config");
        assert!(cfg3.iroh_listen.enabled);
        assert!(
            !cfg3.iroh_listen.discovery,
            "re-enabling without --discovery must preserve discovery = false"
        );
    }

    #[test]
    fn toml_enable_creates_section_on_empty_config_and_rejects_bad_relay() {
        let out = with_iroh_listen_enabled("", None, None).expect("enable on empty");
        let cfg = thurm_config::Config::parse(&out).expect("valid config");
        assert!(cfg.iroh_listen.enabled);
        assert!(cfg.iroh_listen.discovery);
        assert!(cfg.iroh_listen.relay_url.is_none());

        assert!(with_iroh_listen_enabled("", Some("http://insecure.example.com"), None).is_err());
    }

    #[test]
    fn persist_enable_preserves_discovery_and_disable_overrides_settings_overlay() {
        crate::wireguard::test_support::with_temp_config_dir("iroh-overlay", |dir| {
            // Base config disables discovery and listener; settings.toml overlay enables listener.
            std::fs::write(
                dir.join("config.toml"),
                "[iroh.listen]\nenabled = false\ndiscovery = false\n",
            )
            .unwrap();
            std::fs::write(dir.join("settings.toml"), "[iroh.listen]\nenabled = true\n").unwrap();

            assert!(thurm_config::Config::load().unwrap().iroh_listen.enabled);
            assert!(!thurm_config::Config::load().unwrap().iroh_listen.discovery);

            // `disable` must disable the effective setting (including settings.toml overlay).
            persist_iroh_listen_disabled().expect("disable effective listener");
            let after_disable = thurm_config::Config::load().unwrap();
            assert!(
                !after_disable.iroh_listen.enabled,
                "disable must turn off effective listener even when settings.toml enabled it"
            );

            // `enable` without discovery flag must preserve `discovery = false`.
            persist_iroh_listen_enabled(None, None).expect("re-enable preserving discovery");
            let after_enable = thurm_config::Config::load().unwrap();
            assert!(after_enable.iroh_listen.enabled);
            assert!(
                !after_enable.iroh_listen.discovery,
                "re-enable must preserve discovery = false"
            );

            // Explicit `--discovery` turns it back on.
            persist_iroh_listen_enabled(None, Some(true)).expect("re-enable with discovery");
            assert!(thurm_config::Config::load().unwrap().iroh_listen.discovery);
        });
    }

    #[test]
    fn post_reload_status_check_reports_listener_failures() {
        let err = check_post_reload_status(
            true,
            &IrohStatus {
                enabled: true,
                running: false,
                error: Some("bad secret_key_file".into()),
                ..Default::default()
            },
        )
        .expect_err("enable with error must fail");
        assert!(err.contains("bad secret_key_file"), "{err}");

        assert!(
            check_post_reload_status(
                true,
                &IrohStatus {
                    enabled: true,
                    running: false,
                    error: None,
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(
            check_post_reload_status(
                true,
                &IrohStatus {
                    enabled: true,
                    running: true,
                    error: None,
                    ..Default::default()
                },
            )
            .is_ok()
        );
        assert!(
            check_post_reload_status(
                false,
                &IrohStatus {
                    enabled: true,
                    running: true,
                    ..Default::default()
                },
            )
            .is_err()
        );
    }

    #[test]
    fn validate_authorize_and_revoke_args() {
        let valid_id = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        let (n, id) = validate_authorize_args(" iphone ", valid_id).unwrap();
        assert_eq!(n, "iphone");
        assert_eq!(id, valid_id);

        assert!(validate_authorize_args("", valid_id).is_err());
        assert!(validate_authorize_args("bad name", valid_id).is_err());
        assert!(validate_authorize_args("iphone", "not-hex").is_err());
        assert!(validate_revoke_name("  ").is_err());
        assert_eq!(validate_revoke_name(" iphone ").unwrap(), "iphone");
    }

    #[test]
    fn describe_status_formats_running_disabled_and_error() {
        let disabled = describe_status(&IrohStatus::default());
        assert!(disabled.contains("iroh: disabled\n"));
        assert!(disabled.contains("peers: (none)\n"));

        let running = describe_status(&IrohStatus {
            enabled: true,
            running: true,
            endpoint_id: Some(
                "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6".into(),
            ),
            relay_url: Some("https://relay.example.com".into()),
            paired_peers: vec![IrohPeerInfo {
                name: Some("iphone".into()),
                endpoint_id: "1111111111111111111111111111111111111111111111111111111111111111"
                    .into(),
                source: "paired".into(),
            }],
            error: None,
        });
        assert!(running.contains("iroh: running\n"));
        assert!(running.contains("endpoint_id: ae58ff"));
        assert!(running.contains("relay_url: https://relay.example.com"));
        assert!(running.contains("peers (1):"));
        assert!(running.contains("iphone"));
        assert!(running.contains("[paired]"));

        let errored = describe_status(&IrohStatus {
            enabled: true,
            running: false,
            error: Some("key permissions too open".into()),
            ..Default::default()
        });
        assert!(errored.contains("iroh: enabled (not running)"));
        assert!(errored.contains("error: key permissions too open"));
    }

    #[test]
    fn persist_enable_with_options_is_atomic_over_readonly_base_and_overlay() {
        use std::os::unix::fs::PermissionsExt as _;

        crate::wireguard::test_support::with_temp_config_dir("iroh-ro-batch", |dir| {
            let base_path = dir.join("config.toml");
            let overlay_path = dir.join("settings.toml");
            std::fs::write(&base_path, "[iroh.listen]\ndiscovery = true\n").unwrap();
            std::fs::set_permissions(&base_path, std::fs::Permissions::from_mode(0o444)).unwrap();
            std::fs::write(&overlay_path, "[iroh.listen]\nenabled = false\n").unwrap();

            // Invalid relay URL must fail BEFORE modifying settings.toml.
            assert!(
                persist_iroh_listen_enabled(Some("http://insecure.example.com"), Some(false))
                    .is_err()
            );
            assert!(
                !thurm_config::Config::load().unwrap().iroh_listen.enabled,
                "failed enable must not leave enabled=true committed"
            );

            // `enable --no-discovery --relay ...` must commit all options atomically to
            // settings.toml even when config.toml is read-only and discovery is inherited from it.
            persist_iroh_listen_enabled(Some("https://relay.example.com"), Some(false))
                .expect("atomic overlay batch write must succeed over read-only config.toml");

            let effective = thurm_config::Config::load().unwrap();
            assert!(effective.iroh_listen.enabled);
            assert!(
                !effective.iroh_listen.discovery,
                "discovery = false must be committed alongside enabled = true"
            );
            assert_eq!(
                effective.iroh_listen.relay_url.as_deref(),
                Some("https://relay.example.com")
            );
            // Read-only base remained untouched.
            assert_eq!(
                std::fs::read_to_string(&base_path).unwrap(),
                "[iroh.listen]\ndiscovery = true\n"
            );

            // Restore writable perms before tempdir cleanup.
            std::fs::set_permissions(&base_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        });
    }

    #[test]
    fn revoke_formatting_distinguishes_unpairing_from_revoking_static_access() {
        let ep = "1111111111111111111111111111111111111111111111111111111111111111".to_owned();
        // Pairing name ("macbook") differs from static [[iroh.listen.peers]] name ("ops-key").
        let static_still_allowed = IrohRevokeOutcome {
            removed_paired: 1,
            revoked_endpoint_ids: Vec::new(),
            still_statically_allowed: vec![ep.clone()],
            status: IrohStatus {
                enabled: true,
                running: true,
                paired_peers: vec![IrohPeerInfo {
                    name: Some("ops-key".into()),
                    endpoint_id: ep.clone(),
                    source: "config".into(),
                }],
                ..Default::default()
            },
        };
        let text = format_revoke_text("macbook", &static_still_allowed);
        assert!(text.contains("access was NOT revoked"), "{text}");
        assert!(text.contains(&ep), "{text}");
        assert!(text.contains("[[iroh.listen.peers]]"), "{text}");
        let json = format_revoke_json("macbook", &static_still_allowed);
        assert_eq!(json["revoked"], false);
        assert_eq!(json["removed_paired"], 1);
        assert_eq!(json["still_statically_allowed"], serde_json::json!([ep]));
        assert_eq!(json["revoked_endpoint_ids"], serde_json::json!([]));

        let fully_revoked = IrohRevokeOutcome {
            removed_paired: 1,
            revoked_endpoint_ids: vec![ep.clone()],
            still_statically_allowed: Vec::new(),
            status: IrohStatus::default(),
        };
        let ok_text = format_revoke_text("macbook", &fully_revoked);
        assert!(ok_text.contains("Revoked peer macbook."), "{ok_text}");
        assert!(!ok_text.contains("NOT revoked"), "{ok_text}");
        let ok_json = format_revoke_json("macbook", &fully_revoked);
        assert_eq!(ok_json["revoked"], true);
        assert_eq!(ok_json["revoked_endpoint_ids"], serde_json::json!([ep]));
        assert_eq!(ok_json["still_statically_allowed"], serde_json::json!([]));
    }

    #[test]
    fn relay_check_validates_urls_and_probes_challenge_response() {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::net::TcpListener;

        // Plain HTTP rejected unless --allow-insecure-http is passed; query/userinfo always rejected.
        assert!(validate_relay_check_url("http://127.0.0.1:3340", false).is_err());
        assert_eq!(
            validate_relay_check_url("http://127.0.0.1:3340/", true).unwrap(),
            "http://127.0.0.1:3340/"
        );
        assert!(validate_relay_check_url("http://user:pass@127.0.0.1:3340", true).is_err());
        assert!(validate_relay_check_url("https://relay.example.com?x=1", false).is_err());

        // Real loopback mock HTTP relay: (1) valid 204 + challenge echo, (2) 302 redirect, (3) 204 without echo.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for mode in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut challenge = None;
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 {
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case(IROH_CHALLENGE_HEADER)
                    {
                        challenge = Some(v.trim().to_owned());
                    }
                    line.clear();
                }
                match mode {
                    0 => {
                        let ch = challenge.expect("client must send X-Iroh-Challenge");
                        let resp = format!(
                            "HTTP/1.1 204 No Content\r\n{IROH_RESPONSE_HEADER}: response {ch}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        stream.write_all(resp.as_bytes()).unwrap();
                    }
                    1 => {
                        let resp = "HTTP/1.1 302 Found\r\nLocation: https://other.example.com/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        stream.write_all(resp.as_bytes()).unwrap();
                    }
                    _ => {
                        let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        stream.write_all(resp.as_bytes()).unwrap();
                    }
                }
            }
        });

        let url = format!("http://{addr}");
        let ok = probe_relay(&url, true).expect("valid 204 with challenge echo should succeed");
        assert_eq!(ok.status, 204);
        assert!(ok.challenge_verified);

        let redir = probe_relay(&url, true).unwrap_err();
        assert!(redir.contains("redirect"), "{redir}");

        let bad_echo = probe_relay(&url, true).unwrap_err();
        assert!(bad_echo.contains(IROH_RESPONSE_HEADER), "{bad_echo}");

        server.join().unwrap();
    }

    #[test]
    fn relay_check_https_fallback_requires_iroh_websocket_upgrade_not_generic_ping() {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for mode in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 {
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    line.clear();
                }
                assert!(req_line.starts_with("GET /relay "), "expected /relay probe, got {req_line}");
                match mode {
                    // 0: generic server (would return 200 on /ping, 404 on /relay) -> must fail.
                    0 => {
                        stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .unwrap();
                    }
                    // 1: generic WebSocket server with wrong/missing Iroh subprotocol -> must fail.
                    1 => {
                        let resp = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: upgrade\r\nSec-WebSocket-Accept: {WS_PROBE_EXPECTED_ACCEPT}\r\nSec-WebSocket-Protocol: chat-v1\r\n\r\n"
                        );
                        stream.write_all(resp.as_bytes()).unwrap();
                    }
                    // 2: generic WebSocket server that echoes iroh-relay-v3 without sending an
                    // Iroh ServerChallenge frame -> must fail!
                    2 => {
                        let resp = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: upgrade\r\nSec-WebSocket-Accept: {WS_PROBE_EXPECTED_ACCEPT}\r\nSec-WebSocket-Protocol: iroh-relay-v3\r\n\r\n"
                        );
                        stream.write_all(resp.as_bytes()).unwrap();
                        // Send a non-Iroh text WebSocket frame ("hi") and close.
                        stream.write_all(&[0x81, 0x02, b'h', b'i']).unwrap();
                    }
                    // 3: authentic Iroh relay negotiating iroh-relay-v3 + sending 17-byte
                    // FrameType::ServerChallenge binary frame -> must succeed.
                    _ => {
                        let resp = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: upgrade\r\nSec-WebSocket-Accept: {WS_PROBE_EXPECTED_ACCEPT}\r\nSec-WebSocket-Protocol: iroh-relay-v3\r\n\r\n"
                        );
                        stream.write_all(resp.as_bytes()).unwrap();
                        let mut frame = [0u8; 19];
                        frame[0] = 0x82; // FIN=1, binary
                        frame[1] = 0x11; // unmasked, len=17
                        frame[2] = 0x00; // FrameType::ServerChallenge
                        frame[3..19].copy_from_slice(&[0x42; 16]);
                        stream.write_all(&frame).unwrap();
                    }
                }
            }
        });

        let base = format!("https://{addr}");
        let ws_url = format!("{base}/relay");
        let gen204 = format!("{base}/generate_204");
        let host = addr.to_string();
        let probe_once = || {
            let tcp = std::net::TcpStream::connect(addr).unwrap();
            let now = Instant::now();
            probe_relay_websocket_over_stream(
                DeadlineTcpStream {
                    inner: tcp,
                    deadline: now + Duration::from_secs(5),
                },
                &host,
                "",
                &ws_url,
                &gen204,
                base.clone(),
                now,
                now + Duration::from_secs(5),
            )
        };

        let err_404 = probe_once().unwrap_err();
        assert!(err_404.contains("HTTP 404"), "{err_404}");

        let err_proto = probe_once().unwrap_err();
        assert!(err_proto.contains("protocol=None"), "{err_proto}");

        let err_frame = probe_once().unwrap_err();
        assert!(err_frame.contains("ServerChallenge"), "{err_frame}");

        let ok = probe_once()
            .expect("valid iroh-relay-v3 WebSocket upgrade + ServerChallenge must succeed");
        assert_eq!(ok.status, 101);
        assert_eq!(ok.probe_mode, "websocket");
        assert!(!ok.challenge_verified);

        server.join().unwrap();
    }

    #[test]
    fn relay_websocket_probe_bounds_headers_sanitizes_status_and_supports_connect_proxy() {
        use std::io::{BufRead as _, BufReader, Cursor, Write as _};
        use std::net::TcpListener;

        // 1. Oversized status line without CRLF is rejected strictly at MAX_UPGRADE_HEADER_BYTES.
        let huge = vec![b'A'; MAX_UPGRADE_HEADER_BYTES + 1024];
        let mut cursor = Cursor::new(huge);
        let err = read_http_headers_bounded(&mut cursor, MAX_UPGRADE_HEADER_BYTES, "https://r")
            .unwrap_err();
        assert!(err.contains("exceeded"), "{err}");

        // 2. Malformed status line containing ANSI escape sequences never leaks into error output.
        let malicious = b"\x1b[31mFAKE_TERMINAL_INJECTION\r\n\r\n";
        let err = parse_http_status_code(malicious, "https://r").unwrap_err();
        assert!(!err.contains('\x1b') && !err.contains("FAKE_TERMINAL"), "{err}");

        // 3. HTTP CONNECT proxy tunnel routes /relay upgrade + ServerChallenge cleanly.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let proxy_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut connect_line = String::new();
            reader.read_line(&mut connect_line).unwrap();
            assert_eq!(connect_line.trim(), "CONNECT relay.example.com:443 HTTP/1.1");
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 {
                if line == "\r\n" || line == "\n" {
                    break;
                }
                line.clear();
            }
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .unwrap();
            // After tunnel established, serve the WebSocket 101 + ServerChallenge frame.
            let mut ws_req = String::new();
            reader.read_line(&mut ws_req).unwrap();
            assert!(ws_req.starts_with("GET /relay "), "{ws_req}");
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
            }
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: upgrade\r\nSec-WebSocket-Accept: {WS_PROBE_EXPECTED_ACCEPT}\r\nSec-WebSocket-Protocol: iroh-relay-v3\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).unwrap();
            let mut frame = [0u8; 19];
            frame[0] = 0x82;
            frame[1] = 0x11;
            frame[2] = 0x00;
            frame[3..19].copy_from_slice(&[0x99; 16]);
            stream.write_all(&frame).unwrap();
        });

        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        let proxy_tcp =
            DeadlineTcpStream::connect_host("127.0.0.1", addr.port(), deadline, "https://relay.example.com/relay")
                .unwrap();
        let (tunneled, leftover) = establish_http_connect_tunnel(
            proxy_tcp,
            "relay.example.com:443",
            None,
            "https://relay.example.com/relay",
        )
        .unwrap();
        let report = probe_relay_websocket_over_stream(
            PrefixedStream {
                prefix: Cursor::new(leftover),
                inner: tunneled,
            },
            "relay.example.com",
            "",
            "https://relay.example.com/relay",
            "https://relay.example.com/generate_204",
            "https://relay.example.com".into(),
            now,
            deadline,
        )
        .expect("proxied /relay upgrade + ServerChallenge must succeed");
        assert_eq!(report.status, 101);
        assert_eq!(report.probe_mode, "websocket");
        proxy_thread.join().unwrap();

        // 4. Shared proxy resolution fails closed on remote-DNS SOCKS proxies (socks5h/socks4a),
        // falls back to direct for locally-resolved socks5, keeps HTTP/HTTPS proxies for
        // non-loopback targets, and bypasses proxies for loopback targets.
        let socks5h = ureq::Proxy::new("socks5h://127.0.0.1:1080").unwrap();
        assert!(
            resolve_effective_proxy("https://relay.example.com", Some(socks5h.clone())).is_err(),
            "remote-DNS socks5h proxy must fail closed rather than leaking local DNS"
        );
        assert!(
            resolve_effective_proxy("https://127.0.0.1:8443", Some(socks5h))
                .unwrap()
                .is_none(),
            "loopback relays still bypass socks5h"
        );
        let socks = ureq::Proxy::new("socks5://127.0.0.1:1080").unwrap();
        assert!(
            resolve_effective_proxy("https://relay.example.com", Some(socks))
                .unwrap()
                .is_none(),
            "locally-resolved SOCKS proxy falls back to direct for both probes"
        );
        let http_proxy = ureq::Proxy::new("http://127.0.0.1:8080").unwrap();
        assert!(
            resolve_effective_proxy("https://relay.example.com", Some(http_proxy.clone()))
                .unwrap()
                .is_some()
        );
        assert!(
            resolve_effective_proxy("https://127.0.0.1:8443", Some(http_proxy))
                .unwrap()
                .is_none(),
            "loopback relays must bypass environment proxies"
        );

        // 5. DNS lookup honors an already-expired overall deadline.
        let expired = Instant::now() - Duration::from_secs(1);
        let dns_err = resolve_addrs_with_deadline("relay.example.com", 443, expired, "https://r")
            .unwrap_err();
        assert!(dns_err.contains("timed out"), "{dns_err}");
    }
}
