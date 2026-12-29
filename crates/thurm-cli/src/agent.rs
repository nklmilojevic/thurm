//! Public agent state commands.

use clap::{ArgGroup, Args, Subcommand, ValueEnum};
use thurm_client::Client;
use thurm_proto::{
    AgentReport, AgentStatus, CAP_AGENT_INTERRUPT, CAP_AGENT_POLICY, CAP_PENDING_PROMPT,
    CAP_PERMISSION_ACTIONS, PaneId, PermissionAction, PolicyAuditEntry, PolicyAuditQuery,
    PolicyDecisionKind, Request, Response, sanitize_denial_reason,
};

#[derive(Subcommand)]
pub enum AgentCmd {
    /// Submit a prompt to an agent and optionally wait for that turn.
    Prompt(crate::agent_prompt::PromptArgs),
    /// Show the process, state source, and detection rules for a pane.
    Explain {
        #[arg(long)]
        pane: Option<PaneId>,
    },
    /// Report state from an agent process in a pane.
    Report(ReportArgs),
    /// End reporting for a process instance.
    Release(ReleaseArgs),
    /// Set the current agent session's title (empty text clears it).
    Title {
        #[arg(long)]
        pane: Option<PaneId>,
        /// Session title (omit to clear).
        text: Vec<String>,
    },
    /// Show the pending permission prompt (with verbatim tool request) for a pane.
    Pending {
        #[arg(short, long)]
        pane: Option<PaneId>,
    },
    /// Answer an agent's active permission prompt in a pane.
    Answer(AnswerArgs),
    /// Interrupt a currently working agent in a pane.
    Interrupt {
        #[arg(short, long)]
        pane: Option<PaneId>,
    },
    /// Inspect or clear the `[agents.policy]` permission audit log.
    Audit {
        /// Filter entries to this pane ID.
        #[arg(short, long)]
        pane: Option<PaneId>,
        /// Filter entries by policy decision.
        #[arg(long, value_enum)]
        action: Option<PolicyDecisionArg>,
        /// Maximum number of entries to return (1..=1000).
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,
        /// Clear all recorded policy audit entries.
        #[arg(long, conflicts_with_all = ["pane", "action"])]
        clear: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum PolicyDecisionArg {
    Allow,
    Deny,
    Escalate,
    Ask,
}

impl From<PolicyDecisionArg> for PolicyDecisionKind {
    fn from(arg: PolicyDecisionArg) -> Self {
        match arg {
            PolicyDecisionArg::Allow => Self::Allow,
            PolicyDecisionArg::Deny => Self::Deny,
            PolicyDecisionArg::Escalate => Self::Escalate,
            PolicyDecisionArg::Ask => Self::Ask,
        }
    }
}

#[derive(Args)]
#[command(group(
    ArgGroup::new("decision")
        .required(true)
        .multiple(false)
        .args(["allow_once", "allow_for_session", "deny", "deny_with_reason"])
))]
pub struct AnswerArgs {
    #[arg(short, long)]
    pane: Option<PaneId>,
    /// Explicit permission prompt identifier (skips pending lookup and verbatim check).
    #[arg(long)]
    prompt: Option<u64>,
    /// Allow approval even if the daemon did not provide a verbatim tool request.
    #[arg(long)]
    allow_unverified: bool,
    /// Approve the permission prompt once.
    #[arg(long)]
    allow_once: bool,
    /// Approve the permission prompt for the rest of the session.
    #[arg(long)]
    allow_for_session: bool,
    /// Deny the permission prompt.
    #[arg(long)]
    deny: bool,
    /// Deny the permission prompt with a feedback message for the agent.
    #[arg(long, value_name = "TEXT")]
    deny_with_reason: Option<String>,
}

#[derive(Args)]
pub struct ReportArgs {
    #[arg(long)]
    pane: Option<PaneId>,
    /// Stable agent kind, such as claude or my-agent.
    #[arg(long)]
    agent: String,
    /// PID of the agent process, not the short-lived reporting command.
    #[arg(long)]
    owner_pid: u32,
    /// Unique ID for this process instance. Keep it for all reports.
    #[arg(long)]
    instance: String,
    /// Strictly increasing sequence number, starting at one.
    #[arg(long)]
    sequence: u64,
    #[arg(long, value_enum)]
    status: Status,
    #[arg(long)]
    session_id: Option<String>,
    #[arg(long)]
    message: Option<String>,
    /// JSON array with the executable and arguments to resume this session.
    #[arg(long)]
    resume_json: Option<String>,
}

#[derive(Args)]
pub struct ReleaseArgs {
    #[arg(long)]
    pane: Option<PaneId>,
    #[arg(long)]
    owner_pid: u32,
    #[arg(long)]
    instance: String,
    #[arg(long)]
    sequence: u64,
}

#[derive(Clone, ValueEnum)]
enum Status {
    Working,
    Idle,
    NeedsInput,
    Done,
}

fn action_label(action: &PermissionAction) -> &'static str {
    match action {
        PermissionAction::AllowOnce => "allow_once",
        PermissionAction::AllowForSession => "allow_for_session",
        PermissionAction::Deny => "deny",
        PermissionAction::DenyWithReason { .. } => "deny_with_reason",
    }
}

fn decision_label(decision: PolicyDecisionKind) -> &'static str {
    match decision {
        PolicyDecisionKind::Allow => "allow",
        PolicyDecisionKind::Deny => "deny",
        PolicyDecisionKind::Escalate => "escalate",
        PolicyDecisionKind::Ask => "ask",
    }
}

fn sanitize_audit_text(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\r' | '\n' | '\t' | '\u{0085}' | '\u{2028}' | '\u{2029}' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

fn format_utc_ms(timestamp_ms: u64) -> String {
    if timestamp_ms == 0 {
        return "-".to_owned();
    }
    let total_secs = timestamp_ms / 1000;
    let secs_of_day = (total_secs % 86_400) as u32;
    let days = (total_secs / 86_400) as i64;
    // Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02}Z")
}

fn format_audit_table(entries: &[PolicyAuditEntry]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<5} {:<20} {:<5} {:<10} {:<10} {:<10} {:<18} {:<16} REQUEST",
        "ID", "TIME", "PANE", "ACTION", "AGENT", "TOOL", "RULE", "OVERRIDE"
    );
    for e in entries {
        let action = if e.escalated && e.decision != PolicyDecisionKind::Escalate {
            format!("{}!", decision_label(e.decision))
        } else {
            decision_label(e.decision).to_owned()
        };
        let agent = sanitize_audit_text(&e.agent);
        let tool = e
            .tool
            .as_deref()
            .map(sanitize_audit_text)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".to_owned());
        let rule = e
            .rule_name
            .as_deref()
            .map(sanitize_audit_text)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".to_owned());
        let override_note = e
            .safety_override
            .as_deref()
            .map(sanitize_audit_text)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".to_owned());
        let req = e
            .verbatim_request
            .as_deref()
            .map(sanitize_audit_text)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".to_owned());
        let _ = writeln!(
            out,
            "{:<5} {:<20} {:<5} {:<10} {:<10} {:<10} {:<18} {:<16} {}",
            e.id,
            format_utc_ms(e.timestamp_ms),
            e.pane,
            action,
            agent,
            tool,
            rule,
            override_note,
            req
        );
    }
    out
}

pub fn run(c: &Client, action: AgentCmd, json: bool) -> crate::R {
    let request = match action {
        AgentCmd::Prompt(args) => return crate::agent_prompt::run(c, args, json),
        AgentCmd::Pending { pane } => {
            let pane = crate::current_pane(pane)?;
            if !c.has_capability(CAP_PENDING_PROMPT) {
                return Err(
                    "the daemon is older than thurm-cli and does not support `thurm agent pending`"
                        .into(),
                );
            }
            match c.request(Request::GetPendingPrompt { pane })? {
                Response::PendingPrompt(opt) => {
                    if json {
                        println!("{}", serde_json::to_string(&opt)?);
                    } else if let Some(p) = opt {
                        println!("Pane {} · Prompt #{}", p.pane, p.prompt);
                        println!("Title: {}", p.title);
                        println!("Body: {}", p.body);
                        match p.request.as_deref().filter(|s| !s.trim().is_empty()) {
                            Some(req) => println!("Request:\n{req}"),
                            None => {
                                println!("Request: (none — verbatim tool request unavailable)")
                            }
                        }
                    } else {
                        println!("No pending permission prompt in pane {pane}.");
                    }
                    return Ok(std::process::ExitCode::SUCCESS);
                }
                other => return Err(format!("unexpected agent response: {other:?}").into()),
            }
        }
        AgentCmd::Answer(args) => {
            let pane = crate::current_pane(args.pane)?;
            let action = if args.allow_once {
                PermissionAction::AllowOnce
            } else if args.allow_for_session {
                PermissionAction::AllowForSession
            } else if args.deny {
                PermissionAction::Deny
            } else if let Some(raw) = args.deny_with_reason {
                PermissionAction::DenyWithReason {
                    reason: sanitize_denial_reason(&raw)?,
                }
            } else {
                unreachable!("clap ArgGroup enforces one decision flag")
            };

            let supports_actions = c.has_capability(CAP_PERMISSION_ACTIONS);
            if !supports_actions
                && matches!(
                    action,
                    PermissionAction::AllowForSession | PermissionAction::DenyWithReason { .. }
                )
            {
                return Err(
                    "the daemon does not support allow-for-session or deny-with-reason".into(),
                );
            }

            let prompt = match args.prompt {
                Some(id) => id,
                None => {
                    if !c.has_capability(CAP_PENDING_PROMPT) {
                        return Err(
                            "pass --prompt <ID> on daemons older than pending-prompt".into(),
                        );
                    }
                    let opt = match c.request(Request::GetPendingPrompt { pane })? {
                        Response::PendingPrompt(opt) => opt,
                        other => return Err(format!("unexpected agent response: {other:?}").into()),
                    };
                    let Some(p) = opt else {
                        return Err(format!("no pending permission prompt in pane {pane}").into());
                    };
                    if matches!(
                        action,
                        PermissionAction::AllowOnce | PermissionAction::AllowForSession
                    ) && !args.allow_unverified
                        && p.request
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .is_none()
                    {
                        return Err(format!(
                            "pending prompt #{} in pane {pane} has no verbatim tool request; inspect with `thurm agent pending` and pass --allow-unverified (or explicit --prompt {}) to approve",
                            p.prompt, p.prompt
                        )
                        .into());
                    }
                    p.prompt
                }
            };

            let req = if supports_actions {
                Request::AnswerPermissionWith {
                    pane,
                    prompt,
                    action: action.clone(),
                }
            } else {
                Request::AnswerPermission {
                    pane,
                    prompt,
                    allow: matches!(action, PermissionAction::AllowOnce),
                }
            };

            match c.request(req)? {
                Response::Ok => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "ok": true,
                                "pane": pane,
                                "prompt": prompt,
                                "action": action_label(&action),
                            })
                        );
                    } else {
                        println!("Answered permission prompt #{prompt} in pane {pane}.");
                    }
                    return Ok(std::process::ExitCode::SUCCESS);
                }
                other => return Err(format!("unexpected agent response: {other:?}").into()),
            }
        }
        AgentCmd::Interrupt { pane } => {
            let pane = crate::current_pane(pane)?;
            if !c.has_capability(CAP_AGENT_INTERRUPT) {
                return Err("the daemon does not support agent interrupt".into());
            }
            match c.request(Request::InterruptAgent { pane })? {
                Response::Ok => {
                    if json {
                        println!("{}", serde_json::json!({ "ok": true, "pane": pane }));
                    } else {
                        println!("Interrupted working agent in pane {pane}.");
                    }
                    return Ok(std::process::ExitCode::SUCCESS);
                }
                other => return Err(format!("unexpected agent response: {other:?}").into()),
            }
        }
        AgentCmd::Audit {
            pane,
            action,
            limit,
            clear,
        } => {
            if !c.has_capability(CAP_AGENT_POLICY) {
                return Err(
                    "this daemon does not support agent policy auditing (`agent-policy`); restart or upgrade `thurmd`"
                        .into(),
                );
            }
            if clear {
                match c.request(Request::ClearPolicyAudit)? {
                    Response::Ok => {
                        if json {
                            println!("{}", serde_json::json!({ "cleared": true }));
                        } else {
                            println!("Cleared agent policy audit log.");
                        }
                        return Ok(std::process::ExitCode::SUCCESS);
                    }
                    other => return Err(format!("unexpected agent response: {other:?}").into()),
                }
            }
            let query = PolicyAuditQuery {
                pane,
                decision: action.map(Into::into),
                limit: Some(limit.clamp(1, 1000) as u32),
            };
            match c.request(Request::GetPolicyAudit(query))? {
                Response::PolicyAudit(entries) => {
                    if json {
                        println!("{}", serde_json::to_string(&entries)?);
                    } else if entries.is_empty() {
                        println!("No policy audit entries.");
                    } else {
                        print!("{}", format_audit_table(&entries));
                    }
                    return Ok(std::process::ExitCode::SUCCESS);
                }
                other => return Err(format!("unexpected agent response: {other:?}").into()),
            }
        }
        AgentCmd::Explain { pane } => Request::AgentExplain {
            pane: crate::current_pane(pane)?,
        },
        AgentCmd::Report(args) => {
            if crate::remote_mode() {
                return Err("run agent report on the host where the agent runs".into());
            }
            Request::AgentReport {
                pane: crate::current_pane(args.pane)?,
                report: AgentReport {
                    agent: args.agent,
                    owner_pid: args.owner_pid,
                    instance: args.instance,
                    sequence: args.sequence,
                    status: match args.status {
                        Status::Working => AgentStatus::Working,
                        Status::Idle => AgentStatus::Idle,
                        Status::NeedsInput => AgentStatus::NeedsInput,
                        Status::Done => AgentStatus::Done,
                    },
                    session_id: args.session_id,
                    message: args.message,
                    resume_argv: args
                        .resume_json
                        .map(|s| serde_json::from_str::<Vec<String>>(&s))
                        .transpose()?,
                },
            }
        }
        AgentCmd::Release(args) => {
            if crate::remote_mode() {
                return Err("run agent release on the host where the agent runs".into());
            }
            Request::AgentRelease {
                pane: crate::current_pane(args.pane)?,
                owner_pid: args.owner_pid,
                instance: args.instance,
                sequence: args.sequence,
            }
        }
        AgentCmd::Title { pane, text } => {
            let title = text.join(" ");
            let title = title.trim();
            Request::AgentHook {
                pane: crate::current_pane(pane)?,
                agent: String::new(),
                event: "session-title".into(),
                session_id: None,
                message: (!title.is_empty()).then(|| title.to_owned()),
                transcript_path: None,
                pgrp: None,
            }
        }
    };
    match c.request(request)? {
        Response::AgentExplanation(e) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&e)?);
            } else {
                println!("pane {}: {}", e.pane, e.source);
                if let Some(state) = e.state {
                    println!("agent: {} ({:?})", state.kind, state.status);
                }
                if let Some(process) = e.foreground {
                    println!("process: {} (PID {})", process.name, process.pid);
                    println!("argv: {}", serde_json::to_string(&process.argv)?);
                }
                println!("idle: {} ms; threshold: {} ms", e.idle_ms, e.idle_after_ms);
                for rule in e.rules {
                    println!("rule: {rule}");
                }
                if let Some(instance) = e.report_instance {
                    println!(
                        "report: {instance}, owner PID {}, sequence {}",
                        e.report_owner_pid.unwrap_or(0),
                        e.report_sequence.unwrap_or(0)
                    );
                }
                if !e.screen_tail.is_empty() {
                    println!("screen evidence:\n{}", e.screen_tail);
                }
            }
        }
        Response::Ok => {
            if json {
                println!("{{\"ok\":true}}");
            }
        }
        other => return Err(format!("unexpected agent response: {other:?}").into()),
    }
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};
    use thurm_proto::{Envelope, PendingPrompt, ServerMessage, codec};

    #[test]
    fn report_requires_a_process_identity_sequence_and_status() {
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "agent",
                "report",
                "--agent",
                "example",
                "--owner-pid",
                "42",
                "--instance",
                "one",
                "--sequence",
                "1",
                "--status",
                "needs-input",
            ])
            .is_ok()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thurm", "agent", "report", "--agent", "example", "--status", "idle",
            ])
            .is_err()
        );
    }

    #[test]
    fn explain_and_release_are_public_commands() {
        assert!(
            crate::Cli::try_parse_from(["thurm", "--json", "agent", "explain", "--pane", "7",])
                .is_ok()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "agent",
                "release",
                "--pane",
                "7",
                "--owner-pid",
                "42",
                "--instance",
                "one",
                "--sequence",
                "2",
            ])
            .is_ok()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "agent",
                "title",
                "--pane",
                "7",
                "Fix login redirect",
            ])
            .is_ok()
        );
        assert!(crate::Cli::try_parse_from(["thurm", "agent", "title"]).is_ok());
    }

    #[test]
    fn pending_answer_and_interrupt_cli_parsing() {
        // agent pending
        assert!(crate::Cli::try_parse_from(["thurm", "agent", "pending"]).is_ok());
        let cli = crate::Cli::try_parse_from([
            "thurm", "--remote", "devbox", "--json", "agent", "pending", "--pane", "7",
        ])
        .unwrap();
        assert_eq!(cli.remote.as_deref(), Some("devbox"));
        assert!(cli.json);
        assert!(matches!(
            cli.cmd,
            crate::Cmd::Agent {
                action: AgentCmd::Pending { pane: Some(7) }
            }
        ));

        // agent interrupt
        assert!(crate::Cli::try_parse_from(["thurm", "agent", "interrupt"]).is_ok());
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "--remote",
                "devbox",
                "--json",
                "agent",
                "interrupt",
                "--pane",
                "7",
            ])
            .is_ok()
        );

        // agent answer requires exactly one action flag
        assert!(crate::Cli::try_parse_from(["thurm", "agent", "answer", "--pane", "7"]).is_err());
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "agent",
                "answer",
                "--pane",
                "7",
                "--allow-once",
                "--deny",
            ])
            .is_err()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "agent",
                "answer",
                "--pane",
                "7",
                "--allow-for-session",
                "--deny-with-reason",
                "nope",
            ])
            .is_err()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "agent",
                "answer",
                "--pane",
                "7",
                "--prompt",
                "42",
                "--allow-unverified",
                "--allow-once",
            ])
            .is_ok()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "--remote",
                "devbox",
                "--json",
                "agent",
                "answer",
                "--pane",
                "7",
                "--deny-with-reason",
                "use rg",
            ])
            .is_ok()
        );
        // Empty string still satisfies clap (rejected later by sanitize_denial_reason)
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "agent",
                "answer",
                "--pane",
                "7",
                "--deny-with-reason",
                "",
            ])
            .is_ok()
        );
    }

    #[test]
    fn denial_reason_sanitization_matches_daemon() {
        assert_eq!(
            sanitize_denial_reason("  line1\r\nline2\nline3\r ").unwrap(),
            "line1 line2 line3"
        );
        assert!(sanitize_denial_reason("").is_err());
        assert!(sanitize_denial_reason("   \r\n ").is_err());
        assert!(sanitize_denial_reason("bad\0nul").is_err());
        assert!(sanitize_denial_reason("bad\x07bel").is_err());
        assert!(sanitize_denial_reason("bad\x1besc").is_err());
        assert!(sanitize_denial_reason("bad\x7fdel").is_err());
        assert!(sanitize_denial_reason("bad\u{0085}nel").is_err());
        assert!(sanitize_denial_reason("bad\u{009f}apc").is_err());
        assert!(sanitize_denial_reason(&"a".repeat(4096)).is_ok());
        assert!(sanitize_denial_reason(&"a".repeat(4097)).is_err());
        // Multi-byte UTF-8 boundary: 2048 * 2 = 4096 bytes (ok), plus one byte = 4097 (err).
        assert!(sanitize_denial_reason(&"é".repeat(2048)).is_ok());
        assert!(sanitize_denial_reason(&format!("{}a", "é".repeat(2048))).is_err());
    }

    #[test]
    fn migrate_recognizes_agent_attention_inbox_action() {
        assert!(crate::migrate::normalize::is_valid_action(
            "agent_attention_inbox"
        ));
    }

    fn mock_client(
        caps: Vec<String>,
        handler: impl Fn(&Request) -> Result<Response, String> + Send + 'static,
    ) -> (
        Arc<Client>,
        Arc<Mutex<Vec<serde_json::Value>>>,
        std::thread::JoinHandle<()>,
    ) {
        let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let log_thread = log.clone();
        let server = std::thread::spawn(move || {
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream) {
                let result = match &env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: caps.clone(),
                    }),
                    other => {
                        log_thread
                            .lock()
                            .unwrap()
                            .push(serde_json::to_value(other).unwrap());
                        handler(other)
                    }
                };
                if codec::write_message(&mut s_stream, &ServerMessage::Response { id: env.id, result })
                    .is_err()
                {
                    break;
                }
            }
        });
        let client = Client::from_stream(c_stream, "cli-test", false, &[], |_| {}, || {}).unwrap();
        (client, log, server)
    }

    #[test]
    fn agent_answer_enforces_verbatim_check_and_capability_no_downgrade() {
        // Legacy daemon without capabilities refuses extended actions and auto-lookup without --prompt.
        let (legacy, legacy_log, legacy_srv) =
            mock_client(vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()], |_| {
                Ok(Response::Ok)
            });
        assert!(
            run(
                &legacy,
                AgentCmd::Pending { pane: Some(7) },
                false,
            )
            .is_err()
        );
        assert!(
            run(
                &legacy,
                AgentCmd::Interrupt { pane: Some(7) },
                false,
            )
            .is_err()
        );
        assert!(
            run(
                &legacy,
                AgentCmd::Answer(AnswerArgs {
                    pane: Some(7),
                    prompt: None,
                    allow_unverified: false,
                    allow_once: false,
                    allow_for_session: true,
                    deny: false,
                    deny_with_reason: None,
                }),
                false,
            )
            .is_err()
        );
        assert!(
            run(
                &legacy,
                AgentCmd::Answer(AnswerArgs {
                    pane: Some(7),
                    prompt: None,
                    allow_unverified: false,
                    allow_once: true,
                    allow_for_session: false,
                    deny: false,
                    deny_with_reason: None,
                }),
                false,
            )
            .is_err()
        );
        assert!(legacy_log.lock().unwrap().is_empty());

        // Legacy daemon accepts explicit --prompt with --allow-once or --deny via AnswerPermission.
        assert_eq!(
            run(
                &legacy,
                AgentCmd::Answer(AnswerArgs {
                    pane: Some(7),
                    prompt: Some(42),
                    allow_unverified: false,
                    allow_once: true,
                    allow_for_session: false,
                    deny: false,
                    deny_with_reason: None,
                }),
                true,
            )
            .unwrap(),
            std::process::ExitCode::SUCCESS
        );
        assert_eq!(
            *legacy_log.lock().unwrap(),
            vec![serde_json::json!({
                "AnswerPermission": { "pane": 7, "prompt": 42, "allow": true }
            })]
        );
        drop(legacy);
        legacy_srv.join().unwrap();

        // Modern daemon: prompt without verbatim request refuses Allow unless --allow-unverified.
        let mut modern_caps: Vec<String> = thurm_proto::CAPABILITIES
            .iter()
            .copied()
            .map(str::to_owned)
            .collect();
        modern_caps.push(CAP_PENDING_PROMPT.to_owned());
        let (modern, modern_log, modern_srv) = mock_client(modern_caps, |req| match req {
            Request::GetPendingPrompt { pane: 7 } => Ok(Response::PendingPrompt(Some(PendingPrompt {
                pane: 7,
                prompt: 99,
                title: "Claude".into(),
                body: "Waiting".into(),
                request: None,
            }))),
            Request::GetPendingPrompt { pane: 8 } => Ok(Response::PendingPrompt(Some(PendingPrompt {
                pane: 8,
                prompt: 100,
                title: "Claude".into(),
                body: "Waiting".into(),
                request: Some("Bash: ls".into()),
            }))),
            Request::AnswerPermissionWith { .. } | Request::InterruptAgent { .. } => Ok(Response::Ok),
            other => Err(format!("unexpected {other:?}")),
        });

        let err = run(
            &modern,
            AgentCmd::Answer(AnswerArgs {
                pane: Some(7),
                prompt: None,
                allow_unverified: false,
                allow_once: true,
                allow_for_session: false,
                deny: false,
                deny_with_reason: None,
            }),
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--allow-unverified"), "{err}");

        // --deny works without verbatim request; --allow-unverified unlocks allow.
        assert_eq!(
            run(
                &modern,
                AgentCmd::Answer(AnswerArgs {
                    pane: Some(7),
                    prompt: None,
                    allow_unverified: false,
                    allow_once: false,
                    allow_for_session: false,
                    deny: true,
                    deny_with_reason: None,
                }),
                false,
            )
            .unwrap(),
            std::process::ExitCode::SUCCESS
        );
        assert_eq!(
            run(
                &modern,
                AgentCmd::Answer(AnswerArgs {
                    pane: Some(7),
                    prompt: None,
                    allow_unverified: true,
                    allow_once: false,
                    allow_for_session: true,
                    deny: false,
                    deny_with_reason: None,
                }),
                false,
            )
            .unwrap(),
            std::process::ExitCode::SUCCESS
        );
        assert_eq!(
            run(
                &modern,
                AgentCmd::Answer(AnswerArgs {
                    pane: Some(8),
                    prompt: None,
                    allow_unverified: false,
                    allow_once: false,
                    allow_for_session: true,
                    deny: false,
                    deny_with_reason: None,
                }),
                false,
            )
            .unwrap(),
            std::process::ExitCode::SUCCESS
        );
        assert_eq!(
            run(&modern, AgentCmd::Interrupt { pane: Some(8) }, true).unwrap(),
            std::process::ExitCode::SUCCESS
        );

        assert_eq!(
            *modern_log.lock().unwrap(),
            vec![
                serde_json::json!({ "GetPendingPrompt": { "pane": 7 } }),
                serde_json::json!({ "GetPendingPrompt": { "pane": 7 } }),
                serde_json::json!({
                    "AnswerPermissionWith": { "pane": 7, "prompt": 99, "action": "Deny" }
                }),
                serde_json::json!({ "GetPendingPrompt": { "pane": 7 } }),
                serde_json::json!({
                    "AnswerPermissionWith": {
                        "pane": 7,
                        "prompt": 99,
                        "action": "AllowForSession"
                    }
                }),
                serde_json::json!({ "GetPendingPrompt": { "pane": 8 } }),
                serde_json::json!({
                    "AnswerPermissionWith": {
                        "pane": 8,
                        "prompt": 100,
                        "action": "AllowForSession"
                    }
                }),
                serde_json::json!({ "InterruptAgent": { "pane": 8 } }),
            ]
        );
        drop(modern);
        modern_srv.join().unwrap();
    }

    #[test]
    fn audit_cli_parsing_and_conflicts() {
        assert!(crate::Cli::try_parse_from(["thurm", "agent", "audit"]).is_ok());

        let cli = crate::Cli::try_parse_from([
            "thurm", "--json", "agent", "audit", "--pane", "7", "--action", "deny", "-n", "10",
        ])
        .unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.cmd,
            crate::Cmd::Agent {
                action: AgentCmd::Audit {
                    pane: Some(7),
                    action: Some(PolicyDecisionArg::Deny),
                    limit: 10,
                    clear: false,
                }
            }
        ));

        let clear_cli =
            crate::Cli::try_parse_from(["thurm", "agent", "audit", "--clear", "--json"]).unwrap();
        assert!(clear_cli.json);
        assert!(matches!(
            clear_cli.cmd,
            crate::Cmd::Agent {
                action: AgentCmd::Audit {
                    pane: None,
                    action: None,
                    limit: 50,
                    clear: true,
                }
            }
        ));

        // --clear conflicts with --pane and --action
        assert!(
            crate::Cli::try_parse_from(["thurm", "agent", "audit", "--clear", "--pane", "7"])
                .is_err()
        );
        assert!(
            crate::Cli::try_parse_from(["thurm", "agent", "audit", "--clear", "--action", "allow"])
                .is_err()
        );
    }

    #[test]
    fn audit_capability_check_query_clamping_clear_and_sanitization() {
        // Legacy daemon without CAP_AGENT_POLICY refuses listing and --clear cleanly without wire traffic.
        let (legacy, legacy_log, legacy_srv) = mock_client(
            vec![
                thurm_proto::CAP_ACTIVE_SIZE.to_owned(),
                thurm_proto::CAP_PENDING_PROMPT.to_owned(),
            ],
            |_| Ok(Response::Ok),
        );
        let err_list = run(
            &legacy,
            AgentCmd::Audit {
                pane: None,
                action: None,
                limit: 50,
                clear: false,
            },
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err_list.contains("agent-policy"), "{err_list}");

        let err_clear = run(
            &legacy,
            AgentCmd::Audit {
                pane: None,
                action: None,
                limit: 50,
                clear: true,
            },
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err_clear.contains("agent-policy"), "{err_clear}");
        assert!(legacy_log.lock().unwrap().is_empty());
        drop(legacy);
        legacy_srv.join().unwrap();

        // Modern daemon with CAP_AGENT_POLICY handles query clamping, filters, and --clear.
        let caps: Vec<String> = thurm_proto::CAPABILITIES
            .iter()
            .copied()
            .map(str::to_owned)
            .collect();
        let (modern, modern_log, modern_srv) = mock_client(caps, |req| match req {
            Request::GetPolicyAudit(_) => Ok(Response::PolicyAudit(vec![PolicyAuditEntry {
                id: 1,
                timestamp_ms: 1_700_000_000_000,
                pane: 7,
                agent: "claude".into(),
                workspace: Some("core".into()),
                repo_root: Some("/tmp/repo".into()),
                tool: Some("Bash".into()),
                verbatim_request: Some("Bash: git status".into()),
                decision: PolicyDecisionKind::Allow,
                rule_name: Some("allow-git-status".into()),
                safety_override: None,
                escalated: false,
            }])),
            Request::ClearPolicyAudit => Ok(Response::Ok),
            other => Err(format!("unexpected {other:?}")),
        });

        assert_eq!(
            run(
                &modern,
                AgentCmd::Audit {
                    pane: Some(7),
                    action: Some(PolicyDecisionArg::Escalate),
                    limit: 5000,
                    clear: false,
                },
                true,
            )
            .unwrap(),
            std::process::ExitCode::SUCCESS
        );
        assert_eq!(
            run(
                &modern,
                AgentCmd::Audit {
                    pane: None,
                    action: None,
                    limit: 0,
                    clear: false,
                },
                false,
            )
            .unwrap(),
            std::process::ExitCode::SUCCESS
        );
        assert_eq!(
            run(
                &modern,
                AgentCmd::Audit {
                    pane: None,
                    action: None,
                    limit: 50,
                    clear: true,
                },
                true,
            )
            .unwrap(),
            std::process::ExitCode::SUCCESS
        );

        assert_eq!(
            *modern_log.lock().unwrap(),
            vec![
                serde_json::json!({
                    "GetPolicyAudit": {
                        "pane": 7,
                        "decision": "escalate",
                        "limit": 1000
                    }
                }),
                serde_json::json!({
                    "GetPolicyAudit": {
                        "pane": null,
                        "decision": null,
                        "limit": 1
                    }
                }),
                serde_json::json!("ClearPolicyAudit"),
            ]
        );
        drop(modern);
        modern_srv.join().unwrap();

        // Table output strips all C0/C1/DEL control characters and normalizes newlines/tabs.
        let dirty = vec![PolicyAuditEntry {
            id: 42,
            timestamp_ms: 1_700_000_000_000,
            pane: 9,
            agent: "claude\x1b[31m".into(),
            workspace: Some("ws\x07".into()),
            repo_root: None,
            tool: Some("Bash\x00".into()),
            verbatim_request: Some("Bash:\x1b]0;pwn\x07\r\nrm\t-rf\u{009b}31m /".into()),
            decision: PolicyDecisionKind::Deny,
            rule_name: Some("deny-rm\x7f".into()),
            safety_override: Some("destructive\u{0085}guard".into()),
            escalated: true,
        }];
        let table = format_audit_table(&dirty);
        assert!(table.contains("42"), "{table}");
        assert!(table.contains("2023-11-14 22:13:20Z"), "{table}");
        assert!(table.contains("deny!"), "{table}");
        assert!(table.contains("Bash:]0;pwn  rm -rf31m /"), "{table}");
        assert!(table.contains("destructive guard"), "{table}");
        assert!(
            table.lines().skip(1).all(|line| !line.chars().any(char::is_control)),
            "control characters leaked into table: {table:?}"
        );
    }
}
