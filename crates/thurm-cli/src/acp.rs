//! `thurm acp` and `thurm plain` subcommands.

use std::os::unix::process::CommandExt as _;
use std::process::{Command, ExitCode};

use clap::Args;
use serde_json::json;
use thurm_acp::{AcpLaunchSpec, AcpStart, catalog, parse_typed};
use thurm_proto::ext::{AcpStartRequest, AcpStartResponse, method};

use crate::ext;

type R = Result<ExitCode, Box<dyn std::error::Error>>;

/// Start or intercept an ACP (Agent Client Protocol) chat session.
#[derive(Args, Debug, Clone)]
pub struct AcpArgs {
    /// ACP agent id (`claude`, `codex`, `copilot`, `agy`, or a configured custom agent).
    pub agent: String,
    /// Resume an existing session by id.
    #[arg(long)]
    pub resume: Option<String>,
    /// Continue the most recent session.
    #[arg(short = 'c', long = "continue")]
    pub continue_last: bool,
    /// Fork the resumed/continued session instead of modifying it.
    #[arg(long)]
    pub fork: bool,
    /// Model id to request.
    #[arg(long)]
    pub model: Option<String>,
    /// Reasoning effort level.
    #[arg(long)]
    pub effort: Option<String>,
    /// Permission / approval mode.
    #[arg(long)]
    pub mode: Option<String>,
    /// Initial prompt to send once the session starts.
    #[arg(long)]
    pub prompt: Option<String>,
    /// Additional workspace directories to grant access to.
    #[arg(long = "add-dir")]
    pub add_dirs: Vec<String>,
    /// Working directory for the session.
    #[arg(long)]
    pub cwd: Option<String>,
    /// Interpret trailing arguments as typed interactively for CLI (`claude`, `codex`, `copilot`,
    /// `agy`). Falls back to exec'ing the real CLI if flags are unsupported or non-interactive.
    #[arg(long)]
    pub typed: Option<String>,
    /// Trailing CLI arguments (parsed when `--typed` is supplied).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

/// Run an agent CLI directly with `THURM_PLAIN=1`, bypassing shell ACP wrappers.
#[derive(Args, Debug, Clone)]
pub struct PlainArgs {
    /// Program name or path to execute.
    pub cli: String,
    /// Arguments passed verbatim to the program.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

/// Convert `AcpArgs` into a daemon `AcpStartRequest`, or return `None` when `--typed`
/// determines the invocation must pass through to the native CLI.
pub fn resolve_start_request(args: &AcpArgs) -> Option<AcpStartRequest> {
    if let Some(cli) = args.typed.as_deref() {
        let spec = parse_typed(cli, &args.args)?;
        return Some(request_from_spec(spec, args));
    }
    Some(AcpStartRequest {
        agent: args.agent.clone(),
        cwd: args.cwd.clone().or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        }),
        resume: args.resume.clone(),
        continue_last: args.continue_last,
        fork: args.fork,
        model: args.model.clone(),
        effort: args.effort.clone(),
        mode: args.mode.clone(),
        prompt: args.prompt.clone(),
        add_dirs: args.add_dirs.clone(),
        forward_args: args.args.clone(),
        pane: None,
    })
}

fn request_from_spec(spec: AcpLaunchSpec, args: &AcpArgs) -> AcpStartRequest {
    let (resume, continue_last) = match spec.start {
        AcpStart::New => (args.resume.clone(), args.continue_last),
        AcpStart::Continue => (None, true),
        AcpStart::Resume { session_id } => (Some(session_id), false),
        AcpStart::Pick { query } => (query, false),
    };
    AcpStartRequest {
        agent: args.agent.clone(),
        cwd: spec
            .cwd
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| args.cwd.clone())
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            }),
        resume,
        continue_last,
        fork: spec.fork || args.fork,
        model: spec.model.or_else(|| args.model.clone()),
        effort: spec.effort.or_else(|| args.effort.clone()),
        mode: spec.mode.or_else(|| args.mode.clone()),
        prompt: spec.prompt.or_else(|| args.prompt.clone()),
        add_dirs: if spec.add_dirs.is_empty() {
            args.add_dirs.clone()
        } else {
            spec.add_dirs
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        },
        forward_args: spec.forward_args,
        pane: None,
    }
}

pub fn run_acp(args: AcpArgs, json_out: bool) -> R {
    if std::env::var_os("THURM_PLAIN").is_some_and(|v| v == "1")
        && let Some(cli) = args.typed.as_deref()
    {
        return exec_plain(cli, &args.args);
    }

    let Some(req) = resolve_start_request(&args) else {
        let cli = args.typed.as_deref().unwrap_or(&args.agent);
        return exec_plain(cli, &args.args);
    };

    let client = crate::connect(true)?;
    let val = ext::call(&client, method::ACP_START, json!(req))?;
    let resp: AcpStartResponse = serde_json::from_value(val)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&resp)?);
    } else {
        println!("{}", resp.pane);
    }
    Ok(ExitCode::SUCCESS)
}

pub fn run_plain(args: PlainArgs) -> R {
    exec_plain(&args.cli, &args.args)
}

fn exec_plain(cli: &str, args: &[String]) -> R {
    if cli.is_empty() || cli.contains('\0') || cli.chars().any(char::is_control) {
        return Err(format!("invalid CLI program name: {cli:?}").into());
    }
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let program = if cli.contains('/') {
        std::path::PathBuf::from(cli)
    } else {
        catalog::which(cli, &path_env)
            .ok_or_else(|| format!("command not found on PATH: {cli:?}"))?
    };
    let mut cmd = Command::new(program);
    cmd.env("THURM_PLAIN", "1");
    cmd.args(args);
    let err = cmd.exec();
    Err(format!("failed to exec {cli:?}: {err}").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_args(agent: &str, typed: Option<&str>, trailing: &[&str]) -> AcpArgs {
        AcpArgs {
            agent: agent.into(),
            resume: None,
            continue_last: false,
            fork: false,
            model: None,
            effort: None,
            mode: None,
            prompt: None,
            add_dirs: vec![],
            cwd: None,
            typed: typed.map(str::to_owned),
            args: trailing.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn typed_translates_interactive_and_falls_back_on_print() {
        let ok = base_args("claude", Some("claude"), &["-c", "--model", "opus"]);
        let req = resolve_start_request(&ok).unwrap();
        assert_eq!(req.agent, "claude");
        assert!(req.continue_last);
        assert_eq!(req.model.as_deref(), Some("opus"));

        let fallback = base_args("claude", Some("claude"), &["-p", "hello"]);
        assert!(resolve_start_request(&fallback).is_none());

        let codex_exec = base_args("codex", Some("codex"), &["exec", "ls"]);
        assert!(resolve_start_request(&codex_exec).is_none());
    }

    #[test]
    fn plain_rejects_control_chars_and_empty() {
        assert!(exec_plain("", &[]).is_err());
        assert!(exec_plain("claude\n", &[]).is_err());
        assert!(exec_plain("claude\0bad", &[]).is_err());
    }
}
