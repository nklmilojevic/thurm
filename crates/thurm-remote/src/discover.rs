//! Safe, bounded tailnet peer auto-discovery (`wss://<dns_name>/v1/connect`, plus optional
//! `ws://<tailnet_ip>:7297/v1/connect` strictly over `Via::Node`).
//!
//! Anti-SSRF invariants:
//! - Only enumerates peers returned by a verified Tailscale netmap (`thurm-tailnet` dial socket or
//!   `thurm-tailnet --system-peers`).
//! - Never dials arbitrary user-supplied hosts, RFC1918 LAN IPs, loopback (`127.0.0.0/8`, `::1`,
//!   `localhost`, `*.localhost`), link-local (`169.254.0.0/16`, `fe80::/10`), or arbitrary ports.
//! - Never dials plain `ws://` over `Via::System`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use thurm_config::RemoteConfig;
use thurm_proto::{
    DISCOVER_MAX_PEERS, DiscoveredPeer, PeerProbeStatus, TailnetDiscoverOptions,
    tailnet::CONNECT_PATH,
};
use thurm_tailnet_client::ConnectError;

use crate::tailnet::{CODE_NODE_OFF, DialError, Peer, Via, dial, peers};
use crate::tunnel::{PingError, hello_stream};

/// Maximum concurrent peer probe workers in Rust/CLI/daemon discovery.
pub const MAX_CONCURRENT_PROBES: usize = 8;
/// Only permitted plain-text port when probing over `Via::Node`.
pub const PLAIN_TAILNET_PORT: u16 = 7297;
/// Only permitted TLS port for `wss://` tailnet discovery.
pub const WSS_TAILNET_PORT: u16 = 443;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProbeEndpoint {
    Wss {
        host: String,
        url: String,
    },
    Plain {
        ip: IpAddr,
        port: u16,
        url: String,
    },
}

impl ProbeEndpoint {
    fn url(&self) -> &str {
        match self {
            ProbeEndpoint::Wss { url, .. } | ProbeEndpoint::Plain { url, .. } => url,
        }
    }
}

pub(crate) enum ProbeOutcome {
    Ready {
        url: String,
        via: Via,
        protocol: u32,
        build: String,
        daemon_id: Option<String>,
    },
    ProtocolMismatch {
        url: String,
        via: Via,
        protocol: u32,
        detail: String,
    },
    NotThurm {
        detail: String,
    },
}

fn has_unsafe_scalar(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{0600}'..='\u{0605}'
                    | '\u{061C}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2060}'..='\u{206F}'
                    | '\u{FEFF}'
            )
    })
}

fn is_numeric_ipv4_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    if let Some(hex) = label.strip_prefix("0x").or_else(|| label.strip_prefix("0X")) {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    label.bytes().all(|b| b.is_ascii_digit())
}

/// Validates a peer MagicDNS hostname from the netmap before building a `wss://` probe URL.
/// Rejects IP literals, legacy integer/octal/hex IPv4 forms, single-label names,
/// loopback/localhost/mDNS-local names, userinfo/query/fragment/port syntax, and unsafe scalars.
pub(crate) fn validate_peer_dns_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.is_empty()
        || trimmed.len() > 253
        || !trimmed.contains('.')
        || trimmed.chars().any(char::is_whitespace)
        || has_unsafe_scalar(trimmed)
        || trimmed.contains(['@', '?', '#', '/', '\\', ':'])
    {
        return None;
    }
    if trimmed.parse::<IpAddr>().is_ok() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.starts_with("localhost.")
        || lower == "local"
        || lower.ends_with(".local")
    {
        return None;
    }
    let labels: Vec<&str> = trimmed.split('.').collect();
    if labels.len() < 2
        || !labels.iter().all(|l| thurm_proto::tailnet::valid_hostname(l))
        || is_numeric_ipv4_label(labels[labels.len() - 1])
        || labels.iter().all(|l| is_numeric_ipv4_label(l))
    {
        return None;
    }
    let url = format!("wss://{trimmed}{CONNECT_PATH}");
    thurm_config::parse_remote_tailnet(&url).ok()?;
    Some(trimmed.to_owned())
}

fn is_tailnet_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

fn is_tailnet_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
}

pub(crate) fn is_tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_tailnet_v4(v4),
        IpAddr::V6(v6) => is_tailnet_v6(v6),
    }
}

pub(crate) fn validate_tailnet_ip(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let ip: IpAddr = unbracketed.parse().ok()?;
    is_tailnet_ip(ip).then_some(ip)
}

/// Builds the strictly closed list of probe endpoints allowed for `peer` under `(via_node, include_plain)`:
/// - Always at most `wss://<dns_name>/v1/connect` (port 443).
/// - Plain `ws://<tailnet_ip>:7297/v1/connect` ONLY when `via_node && include_plain`, IPv4 before IPv6.
pub(crate) fn allowed_probe_endpoints(
    peer: &Peer,
    via_node: bool,
    include_plain: bool,
) -> Vec<ProbeEndpoint> {
    let mut endpoints = Vec::new();
    if let Some(host) = validate_peer_dns_name(&peer.dns_name) {
        endpoints.push(ProbeEndpoint::Wss {
            url: format!("wss://{host}{CONNECT_PATH}"),
            host,
        });
    }
    if via_node && include_plain {
        let mut tailnet_ips: Vec<IpAddr> = peer
            .addrs
            .iter()
            .filter_map(|a| validate_tailnet_ip(a))
            .collect();
        // IPv4 literals first, then IPv6, deduplicated stably.
        tailnet_ips.sort_by_key(|ip| match ip {
            IpAddr::V4(_) => 0u8,
            IpAddr::V6(_) => 1u8,
        });
        let mut deduped = Vec::with_capacity(tailnet_ips.len());
        for ip in tailnet_ips {
            if !deduped.contains(&ip) {
                deduped.push(ip);
            }
        }
        for ip in deduped {
            let url = match ip {
                IpAddr::V4(v4) => format!("ws://{v4}:{PLAIN_TAILNET_PORT}{CONNECT_PATH}"),
                IpAddr::V6(v6) => format!("ws://[{v6}]:{PLAIN_TAILNET_PORT}{CONNECT_PATH}"),
            };
            endpoints.push(ProbeEndpoint::Plain {
                ip,
                port: PLAIN_TAILNET_PORT,
                url,
            });
        }
    }
    endpoints
}

/// Parses stdout/stderr from `thurm-tailnet --system-peers`.
#[cfg(not(target_os = "ios"))]
pub fn parse_system_peers_output(output: &std::process::Output) -> Result<Vec<Peer>, String> {
    #[derive(serde::Deserialize)]
    struct SystemPeersReply {
        #[serde(default)]
        ok: bool,
        #[serde(default)]
        peers: Vec<Peer>,
        #[serde(default)]
        error: String,
    }

    if let Ok(reply) = serde_json::from_slice::<SystemPeersReply>(&output.stdout) {
        if reply.ok {
            return Ok(reply.peers);
        }
        let msg = reply.error.trim();
        return Err(if msg.is_empty() {
            "system Tailscale peers unavailable".to_owned()
        } else {
            msg.to_owned()
        });
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() {
        return Err(if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("thurm-tailnet --system-peers failed ({})", output.status)
        });
    }
    Err("unreadable output from thurm-tailnet --system-peers".to_owned())
}

#[cfg(not(target_os = "ios"))]
fn find_tailnet_helper() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("THURM_TAILNET") {
        return std::path::PathBuf::from(p);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("thurm-tailnet");
        if sibling.is_file() {
            return sibling;
        }
        // Inside macOS nested daemon bundle: Contents/Helpers/Thurm Daemon.app/Contents/MacOS/thurmd
        // or main app bundle: Contents/MacOS/Thurm -> Contents/Helpers/thurm-tailnet
        if let Some(contents) = dir.parent() {
            let app_helpers = contents.join("Helpers").join("thurm-tailnet");
            if app_helpers.is_file() {
                return app_helpers;
            }
            if let Some(bundle) = contents.parent()
                && let Some(outer_helpers) = bundle.parent()
            {
                let nested = outer_helpers.join("thurm-tailnet");
                if nested.is_file() {
                    return nested;
                }
            }
        }
    }
    std::path::PathBuf::from("thurm-tailnet")
}

/// Discovers and probes tailnet peers, falling back to `thurm-tailnet --system-peers` when the
/// embedded node's dial socket is unavailable or off.
#[cfg(not(target_os = "ios"))]
pub fn discover(
    dial_socket: &Path,
    saved: &[RemoteConfig],
    opts: &TailnetDiscoverOptions,
) -> Result<Vec<DiscoveredPeer>, String> {
    discover_with_system(dial_socket, saved, opts, || {
        let helper = find_tailnet_helper();
        let output = std::process::Command::new(&helper)
            .arg("--system-peers")
            .output()
            .map_err(|e| format!("running {}: {e}", helper.display()))?;
        parse_system_peers_output(&output)
    })
}

/// Discovers and probes tailnet peers using `dial_socket` when the embedded node is running, else
/// calling `system_peers` to enumerate the OS Tailscale netmap.
pub fn discover_with_system<F>(
    dial_socket: &Path,
    saved: &[RemoteConfig],
    opts: &TailnetDiscoverOptions,
    system_peers: F,
) -> Result<Vec<DiscoveredPeer>, String>
where
    F: FnOnce() -> Result<Vec<Peer>, String>,
{
    let timeout = Duration::from_millis(u64::from(opts.effective_timeout_ms()));
    let (raw_peers, via_node) = match peers(dial_socket, timeout) {
        Ok(list) => (list, true),
        Err(DialError::NoSocket(_)) => (system_peers()?, false),
        Err(DialError::Refused { code, .. }) if code == CODE_NODE_OFF => (system_peers()?, false),
        Err(e) => return Err(e.to_string()),
    };

    discover_from_peers(
        raw_peers,
        via_node,
        saved,
        opts,
        |endpoint| probe_endpoint(dial_socket, endpoint, timeout),
    )
}

pub(crate) fn discover_from_peers<P>(
    mut raw_peers: Vec<Peer>,
    via_node: bool,
    saved: &[RemoteConfig],
    opts: &TailnetDiscoverOptions,
    probe: P,
) -> Result<Vec<DiscoveredPeer>, String>
where
    P: Fn(&ProbeEndpoint) -> ProbeOutcome + Sync,
{
    // Prioritize online peers first so the 256-peer cap never drops reachable peers behind offline ones.
    raw_peers.sort_by_key(|p| !p.online);
    raw_peers.truncate(DISCOVER_MAX_PEERS);

    let mut targets: Vec<Peer> = Vec::with_capacity(raw_peers.len());
    for peer in raw_peers {
        if !peer.online && !opts.include_offline {
            continue;
        }
        targets.push(peer);
    }

    if targets.is_empty() {
        return Ok(Vec::new());
    }

    let results: Vec<Mutex<Option<DiscoveredPeer>>> =
        (0..targets.len()).map(|_| Mutex::new(None)).collect();
    let next_idx = AtomicUsize::new(0);
    let worker_count = targets
        .iter()
        .filter(|p| p.online)
        .count()
        .clamp(1, MAX_CONCURRENT_PROBES);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    let Some(peer) = targets.get(idx) else {
                        break;
                    };
                    let discovered = evaluate_peer(peer, via_node, saved, opts, &probe);
                    *results[idx].lock() = discovered;
                }
            });
        }
    });

    let mut out = Vec::with_capacity(targets.len());
    for slot in results {
        if let Some(item) = slot.into_inner() {
            out.push(item);
        }
    }
    Ok(out)
}

fn evaluate_peer<P>(
    peer: &Peer,
    via_node: bool,
    saved: &[RemoteConfig],
    opts: &TailnetDiscoverOptions,
    probe: &P,
) -> Option<DiscoveredPeer>
where
    P: Fn(&ProbeEndpoint) -> ProbeOutcome,
{
    let dns_name = peer.dns_name.trim().trim_end_matches('.').to_owned();
    if !peer.online {
        let already_saved = saved
            .iter()
            .any(|r| r.matches_tailnet_peer(&dns_name, &peer.addrs, None));
        return Some(DiscoveredPeer {
            name: peer.name.clone(),
            dns_name,
            addrs: peer.addrs.clone(),
            online: false,
            status: PeerProbeStatus::Offline,
            url: None,
            via: None,
            protocol: None,
            build: None,
            daemon_id: None,
            already_saved,
            detail: Some("peer is offline in Tailscale".into()),
        });
    }

    let endpoints = allowed_probe_endpoints(peer, via_node, opts.include_plain);
    if endpoints.is_empty() {
        if !opts.include_non_thurm {
            return None;
        }
        let already_saved = saved
            .iter()
            .any(|r| r.matches_tailnet_peer(&dns_name, &peer.addrs, None));
        return Some(DiscoveredPeer {
            name: peer.name.clone(),
            dns_name,
            addrs: peer.addrs.clone(),
            online: true,
            status: PeerProbeStatus::NotThurm,
            url: None,
            via: None,
            protocol: None,
            build: None,
            daemon_id: None,
            already_saved,
            detail: Some("peer has no valid tailnet probe endpoint".into()),
        });
    }

    let mut last_detail: Option<String> = None;
    for endpoint in &endpoints {
        match probe(endpoint) {
            ProbeOutcome::Ready {
                url,
                via,
                protocol,
                build,
                daemon_id,
            } => {
                let already_saved = saved.iter().any(|r| {
                    r.matches_tailnet_peer(&dns_name, &peer.addrs, daemon_id.as_deref())
                });
                return Some(DiscoveredPeer {
                    name: peer.name.clone(),
                    dns_name,
                    addrs: peer.addrs.clone(),
                    online: true,
                    status: PeerProbeStatus::Ready,
                    url: Some(url),
                    via: Some(via_str(via).to_owned()),
                    protocol: Some(protocol),
                    build: Some(build),
                    daemon_id,
                    already_saved,
                    detail: None,
                });
            }
            ProbeOutcome::ProtocolMismatch {
                url,
                via,
                protocol,
                detail,
            } => {
                let already_saved = saved
                    .iter()
                    .any(|r| r.matches_tailnet_peer(&dns_name, &peer.addrs, None));
                return Some(DiscoveredPeer {
                    name: peer.name.clone(),
                    dns_name,
                    addrs: peer.addrs.clone(),
                    online: true,
                    status: PeerProbeStatus::ProtocolMismatch,
                    url: Some(url),
                    via: Some(via_str(via).to_owned()),
                    protocol: Some(protocol),
                    build: None,
                    daemon_id: None,
                    already_saved,
                    detail: Some(detail),
                });
            }
            ProbeOutcome::NotThurm { detail } => {
                last_detail = Some(format!("{}: {detail}", endpoint.url()));
            }
        }
    }

    if !opts.include_non_thurm {
        return None;
    }
    let already_saved = saved
        .iter()
        .any(|r| r.matches_tailnet_peer(&dns_name, &peer.addrs, None));
    Some(DiscoveredPeer {
        name: peer.name.clone(),
        dns_name,
        addrs: peer.addrs.clone(),
        online: true,
        status: PeerProbeStatus::NotThurm,
        url: None,
        via: None,
        protocol: None,
        build: None,
        daemon_id: None,
        already_saved,
        detail: last_detail,
    })
}

fn via_str(via: Via) -> &'static str {
    match via {
        Via::Node => "node",
        Via::System => "system",
    }
}

fn probe_endpoint(dial_socket: &Path, endpoint: &ProbeEndpoint, timeout: Duration) -> ProbeOutcome {
    let (stream, session, via, url) = match endpoint {
        ProbeEndpoint::Wss { host, url } => match dial(dial_socket, host, WSS_TAILNET_PORT, timeout)
        {
            Ok((sock, _)) => {
                match thurm_tailnet_client::open_tailnet_fd(OwnedFd::from(sock), url, timeout) {
                    Ok((stream, session)) => (stream, session, Via::Node, url.clone()),
                    Err(e) => return classify_connect_error(e),
                }
            }
            Err(DialError::NoSocket(_)) => {
                match thurm_tailnet_client::open(url, timeout) {
                    Ok((stream, session)) => (stream, session, Via::System, url.clone()),
                    Err(e) => return classify_connect_error(e),
                }
            }
            Err(DialError::Refused { code, .. }) if code == CODE_NODE_OFF => {
                match thurm_tailnet_client::open(url, timeout) {
                    Ok((stream, session)) => (stream, session, Via::System, url.clone()),
                    Err(e) => return classify_connect_error(e),
                }
            }
            Err(e) => {
                return ProbeOutcome::NotThurm {
                    detail: e.to_string(),
                };
            }
        },
        ProbeEndpoint::Plain { ip, port, url } => {
            if *port != PLAIN_TAILNET_PORT || !is_tailnet_ip(*ip) {
                return ProbeOutcome::NotThurm {
                    detail: "refused non-tailnet plain probe endpoint".into(),
                };
            }
            let host = ip.to_string();
            match dial(dial_socket, &host, *port, timeout) {
                Ok((sock, _)) => {
                    match thurm_tailnet_client::open_tailnet_fd(OwnedFd::from(sock), url, timeout)
                    {
                        Ok((stream, session)) => (stream, session, Via::Node, url.clone()),
                        Err(e) => return classify_connect_error(e),
                    }
                }
                Err(e) => {
                    return ProbeOutcome::NotThurm {
                        detail: e.to_string(),
                    };
                }
            }
        }
    };

    let pinged = hello_stream(stream, timeout, true);
    drop(session);
    match pinged {
        Ok(h) => ProbeOutcome::Ready {
            url,
            via,
            protocol: h.version,
            build: h.build,
            daemon_id: h.daemon_id,
        },
        Err(PingError::Protocol(v)) => ProbeOutcome::ProtocolMismatch {
            url,
            via,
            protocol: v,
            detail: format!(
                "daemon speaks protocol {v} (this client speaks {})",
                thurm_proto::PROTOCOL_VERSION
            ),
        },
        Err(PingError::Unreachable(detail)) => ProbeOutcome::NotThurm { detail },
    }
}

fn classify_connect_error(err: ConnectError) -> ProbeOutcome {
    ProbeOutcome::NotThurm {
        detail: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use thurm_proto::{Envelope, PROTOCOL_VERSION, Request, Response, ServerMessage, codec};

    fn peer(name: &str, dns_name: &str, addrs: &[&str], online: bool) -> Peer {
        Peer {
            name: name.into(),
            dns_name: dns_name.into(),
            addrs: addrs.iter().map(|s| (*s).to_owned()).collect(),
            online,
        }
    }

    #[test]
    fn anti_ssrf_rejects_non_netmap_loopback_link_local_rfc1918_and_bad_dns() {
        for bad_dns in [
            "",
            "127.0.0.1",
            "2130706433",
            "0x7f000001",
            "0177.0.0.1",
            "127.1",
            "singlelabel",
            "169.254.169.254",
            "10.0.0.1",
            "192.168.1.1",
            "[::1]",
            "::1",
            "localhost",
            "evil.localhost",
            "localhost.localdomain",
            "box.local",
            "user@box.tail1234.ts.net",
            "box.tail1234.ts.net:8080",
            "box.tail1234.ts.net?x=1",
            "box.tail1234.ts.net#frag",
            "box.tail1234.ts.net/other",
            "box\n.tail1234.ts.net",
        ] {
            assert!(
                validate_peer_dns_name(bad_dns).is_none(),
                "expected dns rejection for {bad_dns:?}"
            );
        }
        assert_eq!(
            validate_peer_dns_name("devbox.tail1234.ts.net."),
            Some("devbox.tail1234.ts.net".into())
        );

        for bad_ip in [
            "127.0.0.1",
            "2130706433",
            "0x7f000001",
            "0177.0.0.1",
            "127.1",
            "singlelabel",
            "169.254.169.254",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "8.8.8.8",
            "::1",
            "::ffff:127.0.0.1",
            "fe80::1",
            "fd00::1",
            "evil.example",
        ] {
            assert!(
                validate_tailnet_ip(bad_ip).is_none(),
                "expected tailnet IP rejection for {bad_ip:?}"
            );
        }
        assert!(validate_tailnet_ip("100.64.0.1").is_some());
        assert!(validate_tailnet_ip("100.127.255.254").is_some());
        assert!(validate_tailnet_ip("fd7a:115c:a1e0::1").is_some());
    }

    #[test]
    fn allowed_endpoints_never_include_ws_over_system_and_order_v4_before_v6() {
        let p = peer(
            "devbox",
            "devbox.tail1234.ts.net.",
            &[
                "169.254.169.254",
                "127.0.0.1",
                "10.0.0.1",
                "fd7a:115c:a1e0::5",
                "100.64.0.9",
                "100.64.0.9",
            ],
            true,
        );

        // Via::System with include_plain=true: NEVER emits ws://.
        let system_eps = allowed_probe_endpoints(&p, false, true);
        assert_eq!(
            system_eps,
            vec![ProbeEndpoint::Wss {
                host: "devbox.tail1234.ts.net".into(),
                url: "wss://devbox.tail1234.ts.net/v1/connect".into(),
            }]
        );

        // Via::Node with include_plain=false: ONLY wss://.
        let node_tls_only = allowed_probe_endpoints(&p, true, false);
        assert_eq!(node_tls_only, system_eps);

        // Via::Node with include_plain=true: wss:// then deduplicated tailnet IPs (IPv4 first, port 7297 only).
        let node_with_plain = allowed_probe_endpoints(&p, true, true);
        assert_eq!(
            node_with_plain,
            vec![
                ProbeEndpoint::Wss {
                    host: "devbox.tail1234.ts.net".into(),
                    url: "wss://devbox.tail1234.ts.net/v1/connect".into(),
                },
                ProbeEndpoint::Plain {
                    ip: "100.64.0.9".parse().unwrap(),
                    port: 7297,
                    url: "ws://100.64.0.9:7297/v1/connect".into(),
                },
                ProbeEndpoint::Plain {
                    ip: "fd7a:115c:a1e0::5".parse().unwrap(),
                    port: 7297,
                    url: "ws://[fd7a:115c:a1e0::5]:7297/v1/connect".into(),
                },
            ]
        );
    }

    #[test]
    fn peer_cap_online_prioritization_bounded_concurrency_and_status_filtering() {
        let mut peers_in = Vec::new();
        for i in 0..270 {
            peers_in.push(peer(
                &format!("off-{i}"),
                &format!("off-{i}.tail.ts.net"),
                &["100.64.0.1"],
                false,
            ));
        }
        peers_in.push(peer(
            "ready-box",
            "ready-box.tail.ts.net",
            &["100.64.0.2"],
            true,
        ));
        peers_in.push(peer(
            "old-box",
            "old-box.tail.ts.net",
            &["100.64.0.3"],
            true,
        ));
        peers_in.push(peer(
            "other-box",
            "other-box.tail.ts.net",
            &["100.64.0.4"],
            true,
        ));
        // Add extra online peers to verify bounded concurrency <= 8.
        for i in 0..16 {
            peers_in.push(peer(
                &format!("extra-{i}"),
                &format!("extra-{i}.tail.ts.net"),
                &["100.64.0.5"],
                true,
            ));
        }

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let probed_urls = Arc::new(Mutex::new(Vec::new()));

        let saved = vec![RemoteConfig {
            name: "saved".into(),
            tailnet: Some("wss://ready-box.tail.ts.net/v1/connect".into()),
            daemon_id: Some("did-ready".into()),
            ..Default::default()
        }];

        let opts = TailnetDiscoverOptions {
            include_non_thurm: false,
            include_offline: true,
            include_plain: false,
            timeout_ms: Some(1200),
        };

        let out = discover_from_peers(peers_in, true, &saved, &opts, |ep| {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(15));
            probed_urls.lock().push(ep.url().to_owned());
            let res = if ep.url().contains("ready-box") {
                ProbeOutcome::Ready {
                    url: ep.url().to_owned(),
                    via: Via::Node,
                    protocol: PROTOCOL_VERSION,
                    build: "0.2.0".into(),
                    daemon_id: Some("did-ready".into()),
                }
            } else if ep.url().contains("old-box") {
                ProbeOutcome::ProtocolMismatch {
                    url: ep.url().to_owned(),
                    via: Via::Node,
                    protocol: 17,
                    detail: "protocol 17".into(),
                }
            } else {
                ProbeOutcome::NotThurm {
                    detail: "connection refused".into(),
                }
            };
            active.fetch_sub(1, Ordering::SeqCst);
            res
        })
        .unwrap();

        assert!(
            max_active.load(Ordering::SeqCst) <= MAX_CONCURRENT_PROBES,
            "exceeded max concurrent probes: {}",
            max_active.load(Ordering::SeqCst)
        );
        // 19 online peers + 237 offline peers = 256 total cap; 17 online were NotThurm and filtered out.
        assert_eq!(probed_urls.lock().len(), 19);
        assert_eq!(out.len(), 2 + (DISCOVER_MAX_PEERS - 19));

        assert_eq!(out[0].name, "ready-box");
        assert_eq!(out[0].status, PeerProbeStatus::Ready);
        assert!(out[0].already_saved);
        assert_eq!(out[0].daemon_id.as_deref(), Some("did-ready"));

        assert_eq!(out[1].name, "old-box");
        assert_eq!(out[1].status, PeerProbeStatus::ProtocolMismatch);
        assert!(!out[1].already_saved);
        assert_eq!(out[1].protocol, Some(17));

        assert!(out[2..].iter().all(|p| p.status == PeerProbeStatus::Offline));
    }

    #[test]
    fn discover_with_system_never_dials_ws_over_system_and_probes_node_plain_end_to_end() {
        let dir = std::env::temp_dir().join(format!("thurm-disc-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. System fallback (missing dial socket) with include_plain=true and a peer that has ONLY
        // an invalid dns_name ("127.0.0.1") and a tailnet IP ("100.64.0.2") must NEVER dial ws://.
        let missing_sock = dir.join("missing-dial.sock");
        let opts = TailnetDiscoverOptions {
            include_non_thurm: true,
            include_offline: false,
            include_plain: true,
            timeout_ms: Some(500),
        };
        let sys_res = discover_with_system(&missing_sock, &[], &opts, || {
            Ok(vec![peer("evil", "127.0.0.1", &["100.64.0.2"], true)])
        })
        .unwrap();
        assert_eq!(sys_res.len(), 1);
        assert_eq!(sys_res[0].status, PeerProbeStatus::NotThurm);
        assert!(
            sys_res[0]
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("no valid tailnet probe endpoint"))
        );

        // 2. Via::Node plain probe end-to-end against a mock dial socket + WebSocket + thurmd Hello server.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ws_ln = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let ws_port = ws_ln.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        // Fake daemon Unix socket that answers Hello + DaemonId.
        let fake_daemon_sock = dir.join("fake-daemon.sock");
        let daemon_ln = UnixListener::bind(&fake_daemon_sock).unwrap();
        std::thread::spawn(move || {
            while let Ok((mut conn, _)) = daemon_ln.accept() {
                std::thread::spawn(move || {
                    while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                        let result = match env.request {
                            Request::Hello { .. } => Ok(Response::Hello {
                                version: PROTOCOL_VERSION,
                                daemon_pid: 99,
                                restored: false,
                                build: "test-build".into(),
                                capabilities: vec![
                                    thurm_proto::CAP_ACTIVE_SIZE.into(),
                                    thurm_proto::CAP_DAEMON_ID.into(),
                                ],
                            }),
                            Request::DaemonId => Ok(Response::Text("daemon-xyz".into())),
                            _ => Ok(Response::Ok),
                        };
                        if codec::write_message(
                            &mut conn,
                            &ServerMessage::Response { id: env.id, result },
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });

        // Fake WebSocket gateway bridging to fake_daemon_sock.
        let daemon_path_for_ws = fake_daemon_sock.clone();
        rt.spawn(async move {
            use futures_util::{SinkExt, StreamExt};
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio_tungstenite::tungstenite::Message;
            while let Ok((tcp, _)) = ws_ln.accept().await {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let dp = daemon_path_for_ws.clone();
                tokio::spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    let Ok(unix) = tokio::net::UnixStream::connect(&dp).await else {
                        return;
                    };
                    let (mut sink, mut stream) = ws.split();
                    let (mut rd, mut wr) = unix.into_split();
                    let down = async {
                        let mut buf = vec![0u8; 16 * 1024];
                        while let Ok(n) = rd.read(&mut buf).await {
                            if n == 0
                                || sink
                                    .send(Message::Binary(buf[..n].to_vec().into()))
                                    .await
                                    .is_err()
                            {
                                break;
                            }
                        }
                    };
                    let up = async {
                        while let Some(Ok(msg)) = stream.next().await {
                            if let Message::Binary(b) = msg
                                && wr.write_all(&b).await.is_err()
                            {
                                break;
                            }
                        }
                    };
                    tokio::select! { _ = down => {}, _ = up => {} }
                });
            }
        });

        // Mock dial socket: answers {"peers":true} and {"host":"100.64.0.7","port":7297}.
        let dial_sock = dir.join("dial.sock");
        let dial_ln = UnixListener::bind(&dial_sock).unwrap();
        let dialed_hosts = Arc::new(Mutex::new(Vec::new()));
        let dialed_bg = dialed_hosts.clone();
        std::thread::spawn(move || {
            while let Ok((mut s, _)) = dial_ln.accept() {
                let dialed_bg = dialed_bg.clone();
                std::thread::spawn(move || {
                    let mut line = String::new();
                    if BufReader::new(&s).read_line(&mut line).is_err() {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if req.get("peers").and_then(|v| v.as_bool()) == Some(true) {
                        let answer = serde_json::json!({
                            "ok": true,
                            "peers": [
                                // Peer with no DNS name (so it skips wss and tries ws://100.64.0.7:7297),
                                // plus an evil RFC1918 peer that must never be dialed.
                                {"name": "box", "dns_name": "", "addrs": ["100.64.0.7", "192.168.1.9"], "online": true},
                                {"name": "ssrf", "dns_name": "169.254.169.254", "addrs": ["169.254.169.254", "127.0.0.1"], "online": true},
                            ]
                        });
                        let _ = s.write_all(format!("{answer}\n").as_bytes());
                    } else {
                        let host = req["host"].as_str().unwrap().to_owned();
                        let port = req["port"].as_u64().unwrap() as u16;
                        dialed_bg.lock().push((host.clone(), port));
                        assert_eq!(host, "100.64.0.7");
                        assert_eq!(port, 7297);
                        let mut tcp = std::net::TcpStream::connect(("127.0.0.1", ws_port)).unwrap();
                        let _ = s.write_all(b"{\"ok\":true,\"dns_name\":\"box.tail.ts.net\"}\n");
                        let mut s_read = s.try_clone().unwrap();
                        let mut tcp_read = tcp.try_clone().unwrap();
                        std::thread::spawn(move || {
                            let _ = std::io::copy(&mut tcp_read, &mut s);
                        });
                        let _ = std::io::copy(&mut s_read, &mut tcp);
                    }
                });
            }
        });

        let found = discover_with_system(
            &dial_sock,
            &[],
            &TailnetDiscoverOptions {
                include_non_thurm: false,
                include_offline: false,
                include_plain: true,
                timeout_ms: Some(3000),
            },
            || panic!("should not invoke system_peers when node is running"),
        )
        .unwrap();

        stop.store(true, Ordering::Relaxed);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "box");
        assert_eq!(found[0].status, PeerProbeStatus::Ready);
        assert_eq!(
            found[0].url.as_deref(),
            Some("ws://100.64.0.7:7297/v1/connect")
        );
        assert_eq!(found[0].via.as_deref(), Some("node"));
        assert_eq!(found[0].protocol, Some(PROTOCOL_VERSION));
        assert_eq!(found[0].build.as_deref(), Some("test-build"));
        assert_eq!(found[0].daemon_id.as_deref(), Some("daemon-xyz"));
        assert_eq!(*dialed_hosts.lock(), vec![("100.64.0.7".into(), 7297)]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
