//! Built-in typed Model Context Protocol (MCP) server (`thurm mcp`) with fail-closed
//! workspace and pane authorization.

mod delegation;
pub mod http;
pub mod protocol;
pub mod scope;
pub mod tools;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Args;
use thurm_proto::PaneId;

use self::scope::{AuthorizedScope, parse_env_pane_id};

#[derive(Args, Debug, Clone)]
pub struct McpArgs {
    /// Pin MCP access to this local workspace (ID or unambiguous name).
    #[arg(long, value_name = "ID_OR_NAME", conflicts_with = "allow_all_workspaces")]
    pub workspace: Option<String>,

    /// Pin MCP access strictly to this pane (+ session-spawned child panes).
    #[arg(long, value_name = "PANE_ID", conflicts_with = "allow_all_workspaces")]
    pub pane: Option<PaneId>,

    /// Opt in to cross-workspace discovery and control (prints a warning on stderr).
    #[arg(long, conflicts_with_all = ["workspace", "pane"])]
    pub allow_all_workspaces: bool,

    /// Explicitly allow access to shared named todo list(s) under scoped mode.
    #[arg(long = "todo-list", value_name = "NAME")]
    pub todo_list: Vec<String>,

    /// Serve only delegation tools for this managed parent in --pane. Local worktrees only.
    #[arg(
        long,
        value_name = "THREAD",
        requires_all = ["pane", "delegate_provider"],
        conflicts_with_all = ["workspace", "todo_list"]
    )]
    pub delegate_from: Option<String>,

    /// Authorize this provider to run delegated tasks in new worktrees.
    #[arg(long, value_name = "PROVIDER", requires = "delegate_from")]
    pub delegate_provider: Option<String>,

    /// Serve Streamable-HTTP on a loopback address instead of stdio (default: 127.0.0.1:0).
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "127.0.0.1:0",
        value_name = "ADDR"
    )]
    pub http: Option<SocketAddr>,

    /// Write the generated HTTP bearer token to PATH (mode 0600, O_NOFOLLOW) instead of stderr.
    #[arg(long, value_name = "PATH", requires = "http")]
    pub token_file: Option<PathBuf>,
}

/// Performs pure, fail-closed startup validation before connecting to `thurmd` or binding sockets.
pub(crate) fn validate_startup_args(
    args: &McpArgs,
    remote: Option<&str>,
    env_pane_id: Option<&str>,
) -> Result<(), String> {
    // Global flags before the subcommand are propagated after clap checks conflicts.
    if args.delegate_from.is_some() && remote.is_some() {
        return Err("managed delegation requires a local daemon".into());
    }

    if let Some(addr) = args.http
        && !addr.ip().is_loopback()
    {
        return Err(format!(
            "--http address {addr} must be a loopback IP (127.0.0.0/8 or ::1)"
        ));
    }

    AuthorizedScope::validate_todo_lists(&args.todo_list).map_err(|e| e.to_string())?;

    if !args.allow_all_workspaces && args.pane.is_none() && args.workspace.is_none() {
        if remote.is_some() {
            return Err(format!(
                "--remote requires --pane, --workspace, or --allow-all-workspaces \
                 (${} refers to the local daemon)",
                thurm_proto::ENV_PANE_ID
            ));
        }
        parse_env_pane_id(env_pane_id).map_err(|e| e.to_string())?;
    }

    Ok(())
}

pub fn run(args: McpArgs, remote: Option<&str>) -> crate::R {
    let env_pane_id = std::env::var(thurm_proto::ENV_PANE_ID).ok();
    validate_startup_args(&args, remote, env_pane_id.as_deref())?;

    // Never auto-spawn thurmd for `thurm mcp`.
    let client = match remote {
        Some(name) => crate::remote::connect_remote(name)?,
        None => crate::connect(false)?,
    };

    let mut scope =
        AuthorizedScope::resolve(&client, &args, remote.is_some(), env_pane_id.as_deref())?;
    if let (Some(parent), Some(provider)) = (args.delegate_from, args.delegate_provider) {
        if !client.has_capability(thurm_proto::CAP_MANAGED_CHAT) {
            return Err("daemon does not support managed chat".into());
        }
        let grant = delegation::Grant { parent, provider };
        let list = crate::chat::request(&client, serde_json::json!({"op":"list"}), None)?;
        grant.check(&list, scope.anchor_pane.ok_or("missing parent pane")?)?;
        scope.delegation = Some(grant);
    }
    let scope = Arc::new(scope);

    if args.allow_all_workspaces {
        eprintln!(
            "thurm mcp: WARNING: --allow-all-workspaces is enabled; cross-workspace pane and \
             todo access is permitted"
        );
    }

    if let Some(addr) = args.http {
        http::serve_http(client, scope, addr, args.token_file.as_deref())
    } else {
        protocol::serve_stdio(client, scope)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Cmd};
    use clap::Parser;

    fn parse_mcp(args: &[&str]) -> Result<(Option<String>, McpArgs), clap::Error> {
        let cli = Cli::try_parse_from(std::iter::once("thurm").chain(args.iter().copied()))?;
        match cli.cmd {
            Cmd::Mcp(m) => Ok((cli.remote, m)),
            _ => unreachable!(),
        }
    }

    #[test]
    fn mcp_cli_parsing_and_conflicts() {
        let (_, m) = parse_mcp(&["mcp"]).unwrap();
        assert_eq!(m.workspace, None);
        assert_eq!(m.pane, None);
        assert!(!m.allow_all_workspaces);
        assert!(m.todo_list.is_empty());
        assert_eq!(m.http, None);
        assert_eq!(m.token_file, None);

        let (_, m) = parse_mcp(&[
            "mcp",
            "--workspace",
            "alpha",
            "--todo-list",
            "a",
            "--todo-list",
            "b",
            "--http",
            "--token-file",
            "/tmp/tok",
        ])
        .unwrap();
        assert_eq!(m.workspace.as_deref(), Some("alpha"));
        assert_eq!(m.todo_list, vec!["a", "b"]);
        assert_eq!(m.http, Some("127.0.0.1:0".parse().unwrap()));
        assert_eq!(m.token_file, Some(PathBuf::from("/tmp/tok")));

        let (_, m) = parse_mcp(&["mcp", "--http", "[::1]:9090", "--pane", "42"]).unwrap();
        assert_eq!(m.http, Some("[::1]:9090".parse().unwrap()));
        assert_eq!(m.pane, Some(42));

        let (remote, m) = parse_mcp(&["--remote", "devbox", "mcp", "--allow-all-workspaces"]).unwrap();
        assert_eq!(remote.as_deref(), Some("devbox"));
        assert!(m.allow_all_workspaces);

        let delegation = ["mcp", "--delegate-from", "t", "--delegate-provider", "codex"];
        assert!(parse_mcp(&delegation).is_err());
        let mut pinned = delegation.to_vec();
        pinned.extend(["--pane", "1"]);
        assert!(parse_mcp(&pinned).is_ok());
        let (remote, args) = parse_mcp(&pinned).unwrap();
        validate_startup_args(&args, remote.as_deref(), None).unwrap();
        for at in [0, pinned.len()] {
            let mut flags = pinned.clone();
            flags.splice(at..at, ["--remote", "devbox"]);
            let (remote, args) = parse_mcp(&flags).unwrap();
            let err = validate_startup_args(&args, remote.as_deref(), None).unwrap_err();
            assert!(err.contains("requires a local daemon"));
        }

        // Conflicts and requires checks.
        assert!(parse_mcp(&["mcp", "--workspace", "a", "--allow-all-workspaces"]).is_err());
        assert!(parse_mcp(&["mcp", "--pane", "1", "--allow-all-workspaces"]).is_err());
        assert!(parse_mcp(&["mcp", "--token-file", "/tmp/tok"]).is_err());
    }

    #[test]
    fn startup_validation_is_fail_closed() {
        // Non-loopback --http rejected before bind/connect.
        for bad_addr in ["0.0.0.0:8080", "192.168.1.10:8080", "[::]:8080"] {
            let (_, m) = parse_mcp(&["mcp", "--allow-all-workspaces", "--http", bad_addr]).unwrap();
            let err = validate_startup_args(&m, None, None).unwrap_err();
            assert!(err.contains("loopback"), "{err}");
        }

        // Loopback --http accepted.
        for good_addr in ["127.0.0.1:0", "127.0.0.42:8080", "[::1]:8080"] {
            let (_, m) = parse_mcp(&["mcp", "--allow-all-workspaces", "--http", good_addr]).unwrap();
            validate_startup_args(&m, None, None).unwrap();
        }

        // --remote without explicit scope rejected even when local env pane is set.
        let (remote, m) = parse_mcp(&["--remote", "devbox", "mcp"]).unwrap();
        assert!(validate_startup_args(&m, remote.as_deref(), Some("1")).is_err());

        // --remote with explicit scope accepted.
        for args in [
            vec!["--remote", "devbox", "mcp", "--pane", "3"],
            vec!["--remote", "devbox", "mcp", "--workspace", "1"],
            vec!["--remote", "devbox", "mcp", "--allow-all-workspaces"],
        ] {
            let (remote, m) = parse_mcp(&args).unwrap();
            validate_startup_args(&m, remote.as_deref(), None).unwrap();
        }

        // Local without flags and missing/invalid $THURM_PANE_ID rejected.
        let (_, m) = parse_mcp(&["mcp"]).unwrap();
        assert!(validate_startup_args(&m, None, None).is_err());
        assert!(validate_startup_args(&m, None, Some("")).is_err());
        assert!(validate_startup_args(&m, None, Some("abc")).is_err());
        assert!(validate_startup_args(&m, None, Some("12")).is_ok());

        // Invalid --todo-list rejected at startup.
        let (_, m) = parse_mcp(&["mcp", "--pane", "1", "--todo-list", "../bad"]).unwrap();
        assert!(validate_startup_args(&m, None, None).is_err());

        // Unreachable daemon socket fails fast without spawning thurmd.
        let missing =
            std::env::temp_dir().join(format!("thurm-mcp-missing-{}.sock", std::process::id()));
        match thurm_client::Client::connect(
            thurm_client::ConnectOptions {
                socket: missing,
                spawn_daemon: None,
                client_name: "thurm-cli-test",
                ..Default::default()
            },
            |_| {},
            || {},
        ) {
            Err(thurm_client::ClientError::Connect(_)) => {}
            Err(other) => panic!("expected Connect error, got {other}"),
            Ok(_) => panic!("expected unreachable socket to fail"),
        }
    }
}
