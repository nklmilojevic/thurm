//! `thurm share`: create, list, revoke, and approve scoped ephemeral share links (`CAP_SHARE`).

use std::collections::HashSet;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand};
use thurm_client::Client;
use thurm_proto::tailnet::{HttpsState, TailscaleState};
use thurm_proto::{
    CAP_SHARE, DEFAULT_SHARE_TTL_SECS, ENV_PANE_ID, Layout, PaneId, Request, Response,
    ShareControlRequest, ShareInfo, ShareMode, ShareScope, TailscaleStatus, validate_share_id,
    validate_share_label, validate_share_ttl,
};

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct ShareArgs {
    /// Share a single pane (default: current `$THURM_PANE_ID`, or the focused pane in the app).
    #[arg(short, long, value_name = "PANE_ID", conflicts_with = "workspace")]
    pub pane: Option<PaneId>,

    /// Share a local workspace (numeric ID or unambiguous name).
    #[arg(
        short,
        long,
        value_name = "ID_OR_NAME",
        conflicts_with = "pane",
        allow_hyphen_values = true
    )]
    pub workspace: Option<String>,

    /// Create a read-only share (default).
    #[arg(long, conflicts_with = "interactive")]
    pub read_only: bool,

    /// Allow guests to type, resize, and interact without waiting for host approval.
    #[arg(long, conflicts_with = "read_only")]
    pub interactive: bool,

    /// Share lifetime in seconds (10..=86400, default: 1800).
    #[arg(long, value_name = "SECS")]
    pub ttl: Option<u32>,

    /// Optional display label for this share (max 128 bytes).
    #[arg(long, value_name = "LABEL", allow_hyphen_values = true)]
    pub label: Option<String>,

    #[command(subcommand)]
    pub action: Option<ShareCmd>,
}

#[derive(Subcommand, Debug)]
pub enum ShareCmd {
    /// List active shares and pending keyboard-control requests.
    #[command(alias = "ls")]
    List,
    /// Revoke one active share by ID, or all active shares (`--all`).
    #[command(alias = "rm")]
    Revoke {
        /// Share ID to revoke.
        #[arg(
            value_name = "SHARE_ID",
            allow_hyphen_values = true,
            required_unless_present = "all",
            conflicts_with = "all"
        )]
        share_id: Option<String>,
        /// Revoke all active shares.
        #[arg(long, conflicts_with = "share_id")]
        all: bool,
    },
    /// Approve a guest's pending keyboard-control request.
    Approve {
        /// Request ID from `thurm share list` or the host notification.
        request_id: u64,
    },
    /// Deny a guest's pending keyboard-control request.
    Deny {
        /// Request ID from `thurm share list` or the host notification.
        request_id: u64,
    },
}

pub fn run(c: &Client, args: ShareArgs, json: bool) -> super::R {
    if !c.has_capability(CAP_SHARE) {
        return Err("daemon does not support pane sharing (missing share capability)".into());
    }
    match args.action {
        Some(ShareCmd::List) => run_list(c, json),
        Some(ShareCmd::Revoke { share_id, all }) => run_revoke(c, share_id, all, json),
        Some(ShareCmd::Approve { request_id }) => run_answer_control(c, request_id, true, json),
        Some(ShareCmd::Deny { request_id }) => run_answer_control(c, request_id, false, json),
        None => run_create(c, args, json),
    }
}

fn run_create(c: &Client, args: ShareArgs, json: bool) -> super::R {
    let ttl_secs = args.ttl.unwrap_or(DEFAULT_SHARE_TTL_SECS);
    validate_share_ttl(ttl_secs).map_err(str::to_owned)?;
    let label = args
        .label
        .as_deref()
        .map(validate_share_label)
        .transpose()
        .map_err(str::to_owned)?;
    let mode = if args.interactive {
        ShareMode::Interactive
    } else {
        ShareMode::ReadOnly
    };

    let scope = resolve_share_scope(c, args.pane, args.workspace.as_deref())?;

    let Response::ShareCreated { share, secret } = c.request(Request::CreateShare {
        scope,
        mode,
        ttl_secs,
        label,
    })?
    else {
        return Err("unexpected response".into());
    };

    let ts_status = match c.request(Request::TailscaleStatus) {
        Ok(Response::TailscaleStatus(s)) => Some(s),
        _ => None,
    };
    let web_enabled = thurm_config::Config::load()
        .unwrap_or_default()
        .tailscale
        .web;
    let url_info = build_share_url(&share.id, &secret, ts_status.as_ref(), web_enabled);
    for warning in &url_info.warnings {
        eprintln!("thurm share: warning: {warning}");
    }

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "id": share.id,
                "url": url_info.url,
                "origin": url_info.origin,
                "scope": share.scope,
                "mode": share.mode,
                "label": share.label,
                "created_at_ms": share.created_at_ms,
                "expires_at_ms": share.expires_at_ms,
                "secret": secret,
                "tailscale_web": web_enabled,
                "https_ready": url_info.https_ready,
            }))?
        );
    } else {
        println!("{}", url_info.url);
    }
    Ok(ExitCode::SUCCESS)
}

fn run_list(c: &Client, json: bool) -> super::R {
    let Response::Shares(shares) = c.request(Request::ListShares)? else {
        return Err("unexpected response".into());
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&shares)?);
        return Ok(ExitCode::SUCCESS);
    }
    if shares.is_empty() {
        println!("no active shares");
        return Ok(ExitCode::SUCCESS);
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    println!(
        "{:<24} {:<14} {:<12} {:<6} {:<8} {:<10} LABEL",
        "ID", "SCOPE", "MODE", "PEERS", "PENDING", "EXPIRES"
    );
    let mut pending_all: Vec<&ShareControlRequest> = Vec::new();
    for s in &shares {
        let scope = format_scope(s.scope);
        let mode = match s.mode {
            ShareMode::ReadOnly => "read-only",
            ShareMode::Interactive => "interactive",
        };
        let expires = format_remaining(s.expires_at_ms, now_ms);
        let label = s
            .label
            .as_deref()
            .map(sanitize_terminal_text)
            .unwrap_or_default();
        println!(
            "{:<24} {:<14} {:<12} {:<6} {:<8} {:<10} {}",
            s.id,
            scope,
            mode,
            s.peer_count,
            s.pending_control_requests.len(),
            expires,
            label
        );
        pending_all.extend(&s.pending_control_requests);
    }
    if !pending_all.is_empty() {
        println!("\nPending control requests:");
        for req in pending_all {
            let who = sanitize_terminal_text(&req.peer_display);
            let node = req
                .peer_node
                .as_deref()
                .map(sanitize_terminal_text)
                .filter(|n| !n.is_empty());
            let reason = req
                .reason
                .as_deref()
                .map(sanitize_terminal_text)
                .filter(|r| !r.is_empty());
            let mut line = format!(
                "  #{} share={} scope={} from {}",
                req.request_id,
                req.share_id,
                format_scope(req.scope),
                who
            );
            if let Some(node) = node {
                line.push_str(&format!(" ({node})"));
            }
            if let Some(reason) = reason {
                line.push_str(&format!(" reason={reason:?}"));
            }
            println!("{line}");
        }
        println!("Run `thurm share approve <request_id>` or `thurm share deny <request_id>`.");
    }
    Ok(ExitCode::SUCCESS)
}

fn run_revoke(c: &Client, share_id: Option<String>, all: bool, json: bool) -> super::R {
    let target = if all {
        None
    } else {
        let id = share_id.ok_or("specify a share ID or pass --all")?;
        validate_share_id(&id).map_err(str::to_owned)?;
        Some(id)
    };
    c.request(Request::RevokeShare {
        share_id: target.clone(),
    })?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "revoked": target,
                "all": all,
            }))?
        );
    } else if all {
        println!("revoked all shares");
    } else if let Some(id) = target {
        println!("revoked share {id}");
    }
    Ok(ExitCode::SUCCESS)
}

fn run_answer_control(c: &Client, request_id: u64, allow: bool, json: bool) -> super::R {
    c.request(Request::AnswerShareControl { request_id, allow })?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "request_id": request_id,
                "approved": allow,
            }))?
        );
    } else {
        println!(
            "{} share control request {request_id}",
            if allow { "approved" } else { "denied" }
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn resolve_share_scope(
    c: &Client,
    pane: Option<PaneId>,
    workspace: Option<&str>,
) -> Result<ShareScope, Box<dyn std::error::Error>> {
    if let Some(pane) = pane {
        return Ok(ShareScope::Pane(pane));
    }
    if let Some(ws_spec) = workspace {
        let Response::Layout(raw) = c.request(Request::GetLayout)? else {
            return Err("unexpected layout response".into());
        };
        let Some(json) = raw else {
            return Err("cannot resolve --workspace: daemon has no layout".into());
        };
        let layout: Layout = serde_json::from_str(&json)?;
        let ws_id = resolve_local_workspace(&layout, ws_spec)?;
        return Ok(ShareScope::Workspace(ws_id));
    }

    if !super::remote_mode()
        && let Ok(raw) = std::env::var(ENV_PANE_ID)
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let pane = trimmed
                .parse::<PaneId>()
                .map_err(|_| format!("invalid ${ENV_PANE_ID} value {trimmed:?}"))?;
            return Ok(ShareScope::Pane(pane));
        }
    }

    if let Ok(Response::FocusHistory(records)) = c.request(Request::FocusHistory)
        && let Some(rec) = records
            .iter()
            .find(|r| r.focused)
            .or_else(|| records.first())
    {
        return Ok(ShareScope::Pane(rec.pane));
    }

    Err(format!(
        "not running inside Thurm (no ${ENV_PANE_ID}) and no focused pane; pass --pane or --workspace"
    )
    .into())
}

/// Resolves `spec` (numeric workspace ID or unambiguous local workspace name) from `layout`.
/// Fails closed on empty, unknown, ambiguous, or remote (`host.is_some()`) workspaces.
pub(crate) fn resolve_local_workspace(layout: &Layout, spec: &str) -> Result<u64, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("workspace specifier cannot be empty".into());
    }

    if let Ok(id) = trimmed.parse::<u64>() {
        if id == 0 {
            return Err("workspace id 0 is not valid".into());
        }
        if layout
            .workspaces
            .iter()
            .any(|ws| ws.host.is_none() && ws.id == id)
        {
            return Ok(id);
        }
        if layout
            .workspaces
            .iter()
            .any(|ws| ws.host.is_some() && ws.id == id)
        {
            return Err(format!(
                "workspace {id} is a remote workspace and cannot be shared"
            ));
        }
    }

    let local_matches: Vec<_> = layout
        .workspaces
        .iter()
        .filter(|ws| ws.host.is_none() && ws.id != 0 && ws.name == trimmed)
        .collect();
    match local_matches.len() {
        1 => Ok(local_matches[0].id),
        n if n > 1 => Err(format!(
            "workspace name {trimmed:?} is ambiguous ({n} local workspaces share this name); pass numeric workspace ID"
        )),
        _ => {
            if layout
                .workspaces
                .iter()
                .any(|ws| ws.host.is_some() && ws.name == trimmed)
            {
                Err(format!(
                    "workspace {trimmed:?} is a remote workspace and cannot be shared"
                ))
            } else {
                Err(format!("local workspace {trimmed:?} not found in layout"))
            }
        }
    }
}

pub(crate) struct ShareUrlInfo {
    pub(crate) url: String,
    pub(crate) origin: Option<String>,
    pub(crate) https_ready: bool,
    pub(crate) warnings: Vec<String>,
}

pub(crate) fn build_share_url(
    share_id: &str,
    secret: &str,
    status: Option<&TailscaleStatus>,
    web_enabled: bool,
) -> ShareUrlInfo {
    let mut warnings = Vec::new();
    if !web_enabled {
        warnings.push(
            "`tailscale.web` is false in config; guests cannot load the web share UI until you run `thurm set tailscale.web true`".to_owned(),
        );
    }

    let origin = status.and_then(tailscale_origin);
    let https_ready = status.is_some_and(|s| {
        s.state == TailscaleState::Running && s.https.state == HttpsState::Ready && origin.is_some()
    });

    match status {
        None => {
            warnings.push(
                "could not read Tailscale status; verify `thurm tailscale status` before sharing this link".to_owned(),
            );
        }
        Some(s) if s.state != TailscaleState::Running => {
            warnings.push(format!(
                "Tailscale is not running (state: {:?}); run `thurm tailscale on` so guests can open the share URL",
                s.state
            ));
        }
        Some(s) if s.https.state != HttpsState::Ready || origin.is_none() => {
            warnings.push(format!(
                "Tailscale HTTPS URL is not ready yet (https: {:?}); run `thurm tailscale status` to check readiness",
                s.https.state
            ));
        }
        Some(_) => {}
    }

    let url = match &origin {
        Some(orig) => format!("{orig}/s/{share_id}#{secret}"),
        None => format!("/s/{share_id}#{secret}"),
    };

    ShareUrlInfo {
        url,
        origin,
        https_ready,
        warnings,
    }
}

fn tailscale_origin(status: &TailscaleStatus) -> Option<String> {
    if let Some(dns) = status.dns_name.as_deref() {
        let host = dns.trim().trim_end_matches('.');
        if !host.is_empty()
            && !host
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '#' | '@'))
        {
            return Some(format!("https://{host}"));
        }
    }
    if let Some(url) = status.url.as_deref()
        && let Some(rest) = url.strip_prefix("wss://")
    {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        if !host.is_empty() && !host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Some(format!("https://{host}"));
        }
    }
    None
}

fn format_scope(scope: ShareScope) -> String {
    match scope {
        ShareScope::Pane(id) => format!("pane:{id}"),
        ShareScope::Workspace(id) => format!("workspace:{id}"),
    }
}

fn format_remaining(expires_at_ms: u64, now_ms: u64) -> String {
    if expires_at_ms <= now_ms {
        return "expired".to_owned();
    }
    let secs = (expires_at_ms - now_ms) / 1000;
    if secs < 60 {
        format!("in {secs}s")
    } else if secs < 3600 {
        format!("in {}m", secs.div_ceil(60))
    } else {
        format!("in {}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn sanitize_terminal_text(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if matches!(c, '\t' | '\n' | '\r') {
                ' '
            } else {
                c
            }
        })
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{0600}'..='\u{0605}'
                        | '\u{061C}'
                        | '\u{200B}'..='\u{200F}'
                        | '\u{2028}'..='\u{202E}'
                        | '\u{2060}'..='\u{206F}'
                        | '\u{FEFF}'
                )
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

// Keep `ShareInfo` and `HashSet` referenced cleanly if unused in release builds.
#[allow(dead_code)]
fn _share_info_ids(shares: &[ShareInfo]) -> HashSet<&str> {
    shares.iter().map(|s| s.id.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Cmd};
    use clap::Parser;
    use thurm_proto::layout::{LayoutNode, TabLayout, WindowLayout, Workspace};
    use thurm_proto::tailnet::TailscaleHttps;

    fn parse_share(args: &[&str]) -> Result<(bool, ShareArgs), clap::Error> {
        let cli = Cli::try_parse_from(std::iter::once("thurm").chain(args.iter().copied()))?;
        match cli.cmd {
            Cmd::Share(s) => Ok((cli.json, s)),
            _ => panic!("expected Cmd::Share"),
        }
    }

    #[test]
    fn share_cli_flags_parse_and_validate() {
        let (json, args) = parse_share(&["share"]).unwrap();
        assert!(!json);
        assert!(args.action.is_none());
        assert_eq!(args.pane, None);
        assert_eq!(args.workspace, None);
        assert!(!args.read_only);
        assert!(!args.interactive);

        let (json, args) = parse_share(&[
            "share",
            "--workspace",
            "ops",
            "--interactive",
            "--ttl",
            "600",
            "--label",
            "pair debug",
            "--json",
        ])
        .unwrap();
        assert!(json);
        assert_eq!(args.workspace.as_deref(), Some("ops"));
        assert!(args.interactive);
        assert_eq!(args.ttl, Some(600));
        assert_eq!(args.label.as_deref(), Some("pair debug"));

        let (_, args) = parse_share(&["share", "--pane", "7", "--read-only"]).unwrap();
        assert_eq!(args.pane, Some(7));
        assert!(args.read_only);

        let (json, args) = parse_share(&["share", "list", "--json"]).unwrap();
        assert!(json);
        assert!(matches!(args.action, Some(ShareCmd::List)));

        let (_, args) = parse_share(&["share", "revoke", "AbCdEf0123456789_-abcd"]).unwrap();
        assert!(matches!(
            args.action,
            Some(ShareCmd::Revoke {
                share_id: Some(ref id),
                all: false
            }) if id == "AbCdEf0123456789_-abcd"
        ));

        // Base64url share IDs beginning with `-` (including `-v...` and `-h...`) must parse as
        // positional `share_id`, not short flags; `-h`/`--help` must still trigger DisplayHelp.
        for hyphen_id in ["-voS2St0WWmCPP_gN45hww", "-hAbCdEf0123456789_-ab", "-v"] {
            let (_, args) = parse_share(&["share", "revoke", hyphen_id]).unwrap();
            assert!(matches!(
                args.action,
                Some(ShareCmd::Revoke {
                    share_id: Some(ref id),
                    all: false
                }) if id == hyphen_id
            ));

            let (json, args) = parse_share(&["share", "revoke", "--json", hyphen_id]).unwrap();
            assert!(json);
            assert!(matches!(
                args.action,
                Some(ShareCmd::Revoke {
                    share_id: Some(ref id),
                    all: false
                }) if id == hyphen_id
            ));

            let (json, args) = parse_share(&["share", "revoke", hyphen_id, "--json"]).unwrap();
            assert!(json);
            assert!(matches!(
                args.action,
                Some(ShareCmd::Revoke {
                    share_id: Some(ref id),
                    all: false
                }) if id == hyphen_id
            ));
        }

        let help_short = parse_share(&["share", "revoke", "-h"]).unwrap_err();
        assert_eq!(help_short.kind(), clap::error::ErrorKind::DisplayHelp);
        let help_long = parse_share(&["share", "revoke", "--help"]).unwrap_err();
        assert_eq!(help_long.kind(), clap::error::ErrorKind::DisplayHelp);

        let (_, args) =
            parse_share(&["share", "--workspace", "-ops", "--label", "-debug"]).unwrap();
        assert_eq!(args.workspace.as_deref(), Some("-ops"));
        assert_eq!(args.label.as_deref(), Some("-debug"));

        let (_, args) = parse_share(&["share", "revoke", "--all"]).unwrap();
        assert!(matches!(
            args.action,
            Some(ShareCmd::Revoke {
                share_id: None,
                all: true
            })
        ));

        let (_, args) = parse_share(&["share", "approve", "42"]).unwrap();
        assert!(matches!(
            args.action,
            Some(ShareCmd::Approve { request_id: 42 })
        ));

        let (_, args) = parse_share(&["share", "deny", "99"]).unwrap();
        assert!(matches!(
            args.action,
            Some(ShareCmd::Deny { request_id: 99 })
        ));

        // Conflicts must fail cleanly.
        assert!(parse_share(&["share", "--pane", "1", "--workspace", "main"]).is_err());
        assert!(parse_share(&["share", "--read-only", "--interactive"]).is_err());
        assert!(parse_share(&["share", "revoke"]).is_err());
        assert!(parse_share(&["share", "revoke", "AbCdEf0123456789_-abcd", "--all"]).is_err());
        assert!(parse_share(&["share", "--ttl", "60", "list"]).is_err());
    }

    #[test]
    fn resolve_workspace_handles_id_name_ambiguous_remote_and_unknown() {
        let dummy_tab = TabLayout {
            title: None,
            root: LayoutNode::local(1),
            focused: 1,
            zoomed: None,
            handoff: None,
            wall: None,
            floating: Vec::new(),
            floating_hidden: false,
            pinned: false,
            muted: false,
            unread: false,
            floating_browsers: Vec::new(),
            focused_browser: None,
            zoomed_browser: None,
            floating_plugin_blocks: Vec::new(),
            focused_plugin_block: None,
            zoomed_plugin_block: None,
            floating_order: Vec::new(),
            focused_plugin_block_host: None,
            zoomed_plugin_block_host: None,
        };
        let layout = Layout {
            windows: vec![WindowLayout {
                tabs: vec![dummy_tab],
                workspace: 1,
                ..Default::default()
            }],
            workspaces: vec![
                Workspace {
                    id: 1,
                    name: "Unique".into(),
                    ..Default::default()
                },
                Workspace {
                    id: 2,
                    name: "Dup".into(),
                    ..Default::default()
                },
                Workspace {
                    id: 3,
                    name: "Dup".into(),
                    ..Default::default()
                },
                Workspace {
                    id: 4,
                    name: "RemoteBox".into(),
                    host: Some("devbox".into()),
                    ..Default::default()
                },
            ],
            quick: None,
        };

        assert_eq!(resolve_local_workspace(&layout, "1").unwrap(), 1);
        assert_eq!(resolve_local_workspace(&layout, "Unique").unwrap(), 1);
        assert_eq!(resolve_local_workspace(&layout, "2").unwrap(), 2);

        let ambig = resolve_local_workspace(&layout, "Dup").unwrap_err();
        assert!(ambig.contains("ambiguous"), "{ambig}");

        let remote_by_name = resolve_local_workspace(&layout, "RemoteBox").unwrap_err();
        assert!(remote_by_name.contains("remote"), "{remote_by_name}");

        let remote_by_id = resolve_local_workspace(&layout, "4").unwrap_err();
        assert!(remote_by_id.contains("remote"), "{remote_by_id}");

        assert!(resolve_local_workspace(&layout, "0").is_err());
        assert!(resolve_local_workspace(&layout, "   ").is_err());
        assert!(resolve_local_workspace(&layout, "Missing").is_err());
    }

    #[test]
    fn share_url_warns_when_web_disabled_or_https_unready() {
        let id = "AbCdEf0123456789_-abcd";
        let secret = "0123456789abcdefghijklmnopqrstuvwxyz_-ABCDE";

        let ready = TailscaleStatus {
            state: TailscaleState::Running,
            dns_name: Some("mac.tail1234.ts.net.".into()),
            url: Some("wss://mac.tail1234.ts.net/v1/connect".into()),
            https: TailscaleHttps {
                state: HttpsState::Ready,
                error: None,
            },
            ..Default::default()
        };
        let ok = build_share_url(id, secret, Some(&ready), true);
        assert_eq!(
            ok.url,
            format!("https://mac.tail1234.ts.net/s/{id}#{secret}")
        );
        assert_eq!(ok.origin.as_deref(), Some("https://mac.tail1234.ts.net"));
        assert!(ok.https_ready);
        assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);

        let web_off = build_share_url(id, secret, Some(&ready), false);
        assert_eq!(
            web_off.warnings.len(),
            1,
            "expected tailscale.web warning: {:?}",
            web_off.warnings
        );
        assert!(web_off.warnings[0].contains("tailscale.web"));

        let provisioning = TailscaleStatus {
            https: TailscaleHttps {
                state: HttpsState::Provisioning,
                error: None,
            },
            url: None,
            ..ready
        };
        let not_ready = build_share_url(id, secret, Some(&provisioning), true);
        assert!(!not_ready.https_ready);
        assert!(not_ready.warnings.iter().any(|w| w.contains("HTTPS")));
        assert_eq!(
            not_ready.url,
            format!("https://mac.tail1234.ts.net/s/{id}#{secret}")
        );

        let off = TailscaleStatus::default();
        let ts_off = build_share_url(id, secret, Some(&off), true);
        assert_eq!(ts_off.url, format!("/s/{id}#{secret}"));
        assert!(ts_off.origin.is_none());
        assert!(!ts_off.https_ready);
        assert!(ts_off.warnings.iter().any(|w| w.contains("not running")));
    }

    #[test]
    fn sanitize_terminal_text_strips_escapes_and_bidi() {
        assert_eq!(
            sanitize_terminal_text("  hello\x1b[31m\nworld\u{202E}!  "),
            "hello[31m world!"
        );
    }
}
