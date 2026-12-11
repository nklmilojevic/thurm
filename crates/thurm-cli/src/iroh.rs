//! `thurm iroh`: manage the daemon's peer-to-peer Iroh QUIC listener and paired peers.

use std::process::ExitCode;
use std::time::Duration;

use clap::Subcommand;
use thurm_client::{Client, ConnectOptions};
use thurm_proto::{IrohStatus, Request, Response};

type R = Result<ExitCode, Box<dyn std::error::Error>>;

const TIMEOUT: Duration = Duration::from_secs(15);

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
        #[arg(long)]
        no_discovery: bool,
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
}

/// Handles `thurm iroh` subcommands that operate on local files/config (`id --client`, `enable`,
/// `disable`) without requiring an active daemon connection.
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
        } => {
            let relay_clean = relay
                .as_deref()
                .map(thurm_config::validate_iroh_relay_url)
                .transpose()?;
            let discovery = !no_discovery;
            thurm_config::edit_config(|text| {
                with_iroh_listen_enabled(text, relay_clean.as_deref(), discovery)
            })?;
            let status = reload_and_fetch_status();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "enabled": true,
                        "reloaded": status.is_some(),
                        "status": status,
                    }))?
                );
            } else if let Some(s) = status {
                print!("{}", describe_status(&s));
            } else {
                println!("Enabled [iroh.listen] in config.toml (start thurmd to listen).");
            }
            Ok(ExitCode::SUCCESS)
        }
        IrohCmd::Disable => {
            thurm_config::edit_config(with_iroh_listen_disabled)?;
            let status = reload_and_fetch_status();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "enabled": false,
                        "reloaded": status.is_some(),
                        "status": status,
                    }))?
                );
            } else if let Some(s) = status {
                print!("{}", describe_status(&s));
            } else {
                println!("Disabled [iroh.listen] in config.toml.");
            }
            Ok(ExitCode::SUCCESS)
        }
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
            let Response::Ok =
                c.request_timeout(Request::RevokePhone { name: name.clone() }, Some(TIMEOUT))?
            else {
                return Err("unexpected response".into());
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "revoked": name,
                    }))?
                );
            } else {
                println!("Revoked peer {name}.");
            }
            Ok(ExitCode::SUCCESS)
        }
        IrohCmd::Id { client: true } | IrohCmd::Enable { .. } | IrohCmd::Disable => {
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

fn reload_and_fetch_status() -> Option<IrohStatus> {
    let c = Client::connect(
        ConnectOptions {
            client_name: "thurm-cli",
            ..Default::default()
        },
        |_| {},
        || {},
    )
    .ok()?;
    let _ = c.request_timeout(Request::ReloadConfig, Some(TIMEOUT));
    match c.request_timeout(Request::IrohStatus, Some(TIMEOUT)) {
        Ok(Response::IrohStatus(status)) => Some(status),
        _ => None,
    }
}

/// Updates `text` (TOML config) to enable `[iroh.listen]`, setting `discovery` and optionally
/// `relay_url`, while preserving existing comments and `[iroh.listen.peers]`.
pub(crate) fn with_iroh_listen_enabled(
    text: &str,
    relay_url: Option<&str>,
    discovery: bool,
) -> Result<String, String> {
    if let Some(url) = relay_url {
        thurm_config::validate_iroh_relay_url(url)?;
    }
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| format!("invalid config.toml: {e}"))?;
    let listen = ensure_iroh_listen_table(&mut doc)?;
    listen["enabled"] = toml_edit::value(true);
    listen["discovery"] = toml_edit::value(discovery);
    if let Some(url) = relay_url {
        listen["relay_url"] = toml_edit::value(url);
    }
    let out = doc.to_string();
    thurm_config::Config::parse(&out).map_err(|e| format!("resulting config is invalid: {e}"))?;
    Ok(out)
}

/// Updates `text` (TOML config) to disable `[iroh.listen]` (`enabled = false`).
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
        let enabled = with_iroh_listen_enabled(base, Some("https://relay.example.com"), false)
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
        assert_eq!(cfg2.iroh_listen.peers.len(), 1);
    }

    #[test]
    fn toml_enable_creates_section_on_empty_config_and_rejects_bad_relay() {
        let out = with_iroh_listen_enabled("", None, true).expect("enable on empty");
        let cfg = thurm_config::Config::parse(&out).expect("valid config");
        assert!(cfg.iroh_listen.enabled);
        assert!(cfg.iroh_listen.discovery);
        assert!(cfg.iroh_listen.relay_url.is_none());

        assert!(with_iroh_listen_enabled("", Some("http://insecure.example.com"), true).is_err());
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
}
