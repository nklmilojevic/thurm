//! `thurm acp` and `thurm plain` subcommands.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::Args;
use serde_json::json;
use thurm_acp::{AcpLaunchSpec, AcpStart, parse_typed};
use thurm_client::ClientError;
use thurm_proto::UiCommand;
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
    /// Fork the resumed session instead of modifying it.
    #[arg(long, requires = "resume")]
    pub fork: bool,
    /// Initial prompt to send once the session starts.
    #[arg(long)]
    pub prompt: Option<String>,
    /// Working directory for the session.
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Interpret trailing arguments as typed interactively for CLI (`claude`, `codex`, `copilot`,
    /// `agy`). Falls back to exec'ing the real CLI if flags are unsupported or non-interactive.
    #[arg(long)]
    pub typed: Option<String>,
    /// Trailing CLI arguments after `--` (parsed when `--typed` is supplied).
    #[arg(last = true, allow_hyphen_values = true)]
    pub args: Vec<OsString>,
}

/// Run an agent CLI directly with `THURM_PLAIN=1`, bypassing shell ACP wrappers.
#[derive(Args, Debug, Clone)]
pub struct PlainArgs {
    /// Program name or path to execute.
    pub cli: OsString,
    /// Arguments passed verbatim to the program.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<OsString>,
}

/// Convert `AcpArgs` into a daemon `AcpStartRequest`.
///
/// Returns `Ok(None)` when `--typed` determines the invocation must pass through to the native
/// CLI (unsupported flags, non-UTF-8 arguments or cwd, pick queries, or options `acp.start`
/// rejects). Returns `Err(_)` for direct invocations with invalid/non-UTF-8 inputs.
pub fn resolve_start_request(args: &AcpArgs) -> Result<Option<AcpStartRequest>, String> {
    if let Some(cli) = args.typed.as_deref() {
        let Some(utf8_args) = os_args_to_utf8(&args.args) else {
            return Ok(None);
        };
        let Some(spec) = parse_typed(cli, &utf8_args) else {
            return Ok(None);
        };
        return Ok(request_from_spec(spec, args, std::env::current_dir));
    }
    let forward_args = args
        .args
        .iter()
        .map(|arg| {
            arg.to_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("ACP forward argument is not valid UTF-8: {arg:?}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if args.fork && args.resume.as_deref().is_none_or(str::is_empty) {
        return Err("fork requires --resume <session-id>".into());
    }
    let cwd = resolve_cwd_from(args.cwd.as_deref(), std::env::current_dir)?;
    Ok(Some(AcpStartRequest {
        agent: args.agent.clone(),
        cwd,
        resume: args.resume.clone(),
        continue_last: false,
        fork: args.fork,
        model: None,
        effort: None,
        mode: None,
        prompt: args.prompt.clone(),
        add_dirs: Vec::new(),
        forward_args,
        pane: None,
    }))
}

fn os_args_to_utf8(args: &[OsString]) -> Option<Vec<String>> {
    args.iter()
        .map(|a| a.to_str().map(str::to_owned))
        .collect()
}

fn resolve_cwd_from(
    raw: Option<&Path>,
    current_dir: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<Option<String>, String> {
    let path = match raw.filter(|p| !p.as_os_str().is_empty()) {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => current_dir()
            .map_err(|e| format!("failed to determine current directory: {e}"))?
            .join(p),
        None => match current_dir() {
            Ok(p) => p,
            Err(_) => return Ok(None),
        },
    };
    let s = path
        .to_str()
        .ok_or_else(|| format!("working directory path is not valid UTF-8: {path:?}"))?;
    Ok(Some(s.to_owned()))
}

fn request_from_spec(
    spec: AcpLaunchSpec,
    args: &AcpArgs,
    current_dir: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Option<AcpStartRequest> {
    let (resume, continue_last) = match spec.start {
        AcpStart::New => (args.resume.clone(), false),
        // `acp.start` rejects `continue_last` and pick queries; pass through to the native CLI.
        AcpStart::Continue | AcpStart::Pick { .. } => return None,
        AcpStart::Resume { session_id } => (Some(session_id), false),
    };
    let fork = spec.fork || args.fork;
    if fork && resume.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    if spec.model.as_deref().is_some_and(|s| !s.is_empty())
        || spec.effort.as_deref().is_some_and(|s| !s.is_empty())
        || spec.mode.as_deref().is_some_and(|s| !s.is_empty())
        || !spec.add_dirs.is_empty()
    {
        return None;
    }
    let raw_cwd = spec
        .cwd
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| args.cwd.as_deref().filter(|p| !p.as_os_str().is_empty()));
    let cwd = resolve_cwd_from(raw_cwd, current_dir).ok()?;
    Some(AcpStartRequest {
        agent: args.agent.clone(),
        cwd,
        resume,
        continue_last,
        fork,
        model: None,
        effort: None,
        mode: None,
        prompt: spec.prompt.or_else(|| args.prompt.clone()),
        add_dirs: Vec::new(),
        forward_args: spec.forward_args,
        pane: None,
    })
}

fn should_fallback_on_start_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let Some(client_err) = err.downcast_ref::<ClientError>() else {
        return false;
    };
    match client_err {
        ClientError::Connect(_) => true,
        ClientError::Daemon(msg) => is_fallback_daemon_error(msg),
        ClientError::Disconnected
        | ClientError::Timeout
        | ClientError::QueueFull
        | ClientError::Io(_) => false,
    }
}

fn is_fallback_daemon_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("unknown method")
        || lower.contains("unknown acp agent")
        || lower.contains("is not available on path")
        || lower.contains("cli not found on path")
        || lower.contains("requires `npx` or `bunx` on path")
        || lower.contains("is not supported for acp start")
        || (lower.contains("acp agent") && lower.contains("not found"))
}

pub fn run_acp(args: AcpArgs, json_out: bool) -> R {
    if std::env::var_os("THURM_PLAIN").is_some_and(|v| v == "1")
        && let Some(cli) = args.typed.as_deref()
    {
        return exec_plain(OsStr::new(cli), &args.args);
    }

    let req = match resolve_start_request(&args)? {
        Some(req) => req,
        None => {
            let cli = args.typed.as_deref().unwrap_or(&args.agent);
            return exec_plain(OsStr::new(cli), &args.args);
        }
    };

    let client = match crate::connect(true) {
        Ok(client) => client,
        Err(err) => {
            if let Some(cli) = args.typed.as_deref() {
                return exec_plain(OsStr::new(cli), &args.args);
            }
            return Err(err.into());
        }
    };
    let val = match ext::call(&client, method::ACP_START, json!(req)) {
        Ok(val) => val,
        Err(err) => {
            if let Some(cli) = args.typed.as_deref()
                && should_fallback_on_start_error(err.as_ref())
            {
                return exec_plain(OsStr::new(cli), &args.args);
            }
            return Err(err);
        }
    };
    let resp: AcpStartResponse = serde_json::from_value(val)?;
    let target = crate::current_pane(None).ok();
    crate::open(
        &client,
        UiCommand::NewTab {
            pane: resp.pane,
            new_window: false,
        },
        UiCommand::Open {
            pane: resp.pane,
            split: None,
            target,
            new_window: false,
            percent: None,
            background: false,
        },
    );
    if json_out {
        println!("{}", serde_json::to_string_pretty(&resp)?);
    } else {
        println!("{}", resp.pane);
    }
    Ok(ExitCode::SUCCESS)
}

pub fn split_plain_argv(raw: &[OsString]) -> Option<(Vec<OsString>, Vec<OsString>)> {
    let mut i = 1;
    while i < raw.len() {
        let bytes = raw[i].as_bytes();
        if bytes == b"--json" {
            i += 1;
        } else if bytes == b"--remote" {
            if i + 1 >= raw.len() {
                return None;
            }
            i += 2;
        } else if bytes.starts_with(b"--remote=") {
            i += 1;
        } else {
            break;
        }
    }
    if raw.get(i).map(|s| s.as_bytes()) != Some(b"plain") {
        return None;
    }
    let mut prog_idx = i + 1;
    let first_after = raw.get(prog_idx)?;
    if first_after.as_bytes() == b"-h" || first_after.as_bytes() == b"--help" {
        return None;
    }
    if first_after.as_bytes() == b"--" {
        prog_idx += 1;
        if prog_idx >= raw.len() {
            return None;
        }
    }
    let prefix = raw[..=prog_idx].to_vec();
    let mut tail = raw[prog_idx + 1..].to_vec();
    if tail.first().map(|s| s.as_bytes()) == Some(b"--") {
        tail.remove(0);
    }
    Some((prefix, tail))
}

pub fn run_plain(args: PlainArgs) -> R {
    exec_plain(&args.cli, &args.args)
}

fn validate_cli_name(cli: &OsStr) -> Result<(), String> {
    let bytes = cli.as_bytes();
    if bytes.is_empty()
        || bytes.contains(&0)
        || bytes.iter().any(|&b| b < 0x20 || b == 0x7f)
        || cli.to_str().is_some_and(|s| s.chars().any(char::is_control))
    {
        return Err(format!("invalid CLI program name: {cli:?}"));
    }
    Ok(())
}

fn exec_plain(cli: &OsStr, args: &[OsString]) -> R {
    validate_cli_name(cli)?;
    let mut cmd = Command::new(cli);
    cmd.env("THURM_PLAIN", "1");
    cmd.args(args);
    let err = cmd.exec();
    Err(format!("failed to exec {cli:?}: {err}").into())
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStringExt as _;

    use super::*;

    fn base_args(agent: &str, typed: Option<&str>, trailing: &[&str]) -> AcpArgs {
        AcpArgs {
            agent: agent.into(),
            resume: None,
            fork: false,
            prompt: None,
            cwd: None,
            typed: typed.map(str::to_owned),
            args: trailing.iter().map(OsString::from).collect(),
        }
    }

    #[test]
    fn typed_translates_supported_and_falls_back_on_unsupported() {
        let uuid = "12345678-1234-1234-1234-123456789abc";
        let ok = base_args(
            "claude",
            Some("claude"),
            &["--resume", uuid, "--fork-session"],
        );
        let req = resolve_start_request(&ok).unwrap().unwrap();
        assert_eq!(req.agent, "claude");
        assert_eq!(req.resume.as_deref(), Some(uuid));
        assert!(req.fork);
        assert!(!req.continue_last);

        for unsupported in [
            &["-p", "hello"][..],
            &["-c"][..],
            &["--model", "opus"][..],
            &["--effort", "high"][..],
            &["--permission-mode", "plan"][..],
            &["--add-dir", "/tmp"][..],
            &["--fork-session"][..],
        ] {
            let args = base_args("claude", Some("claude"), unsupported);
            assert!(
                resolve_start_request(&args).unwrap().is_none(),
                "expected fallback for {unsupported:?}"
            );
        }

        let codex_exec = base_args("codex", Some("codex"), &["exec", "ls"]);
        assert!(resolve_start_request(&codex_exec).unwrap().is_none());
    }

    #[test]
    fn direct_cli_rejects_unsupported_flags_and_fork_without_resume() {
        use clap::Parser;

        for argv in [
            &["thurm", "acp", "claude", "-c"][..],
            &["thurm", "acp", "claude", "--continue"][..],
            &["thurm", "acp", "claude", "--model", "opus"][..],
            &["thurm", "acp", "claude", "--effort", "high"][..],
            &["thurm", "acp", "claude", "--mode", "plan"][..],
            &["thurm", "acp", "claude", "--add-dir", "/tmp"][..],
            &["thurm", "acp", "claude", "--fork"][..],
        ] {
            assert!(
                crate::Cli::try_parse_from(argv).is_err(),
                "expected clap rejection for {argv:?}"
            );
        }
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "acp",
                "claude",
                "--resume",
                "12345678-1234-1234-1234-123456789abc",
                "--fork",
            ])
            .is_ok()
        );
    }

    #[test]
    fn non_utf8_args_fall_back_for_typed_and_error_for_direct() {
        let non_utf8 = OsString::from_vec(vec![b'a', 0xff, b'b']);
        let mut typed = base_args("claude", Some("claude"), &[]);
        typed.args.push(non_utf8.clone());
        assert!(resolve_start_request(&typed).unwrap().is_none());

        let mut direct = base_args("claude", None, &[]);
        direct.args.push(non_utf8);
        assert!(resolve_start_request(&direct).is_err());
    }

    #[test]
    fn non_utf8_cwd_falls_back_for_typed_and_errors_for_direct() {
        let bad_cwd = PathBuf::from(OsString::from_vec(vec![b'/', b't', b'm', b'p', b'/', 0xff]));
        let mut typed = base_args("claude", Some("claude"), &[]);
        typed.cwd = Some(bad_cwd.clone());
        assert!(resolve_start_request(&typed).unwrap().is_none());

        let mut direct = base_args("claude", None, &[]);
        direct.cwd = Some(bad_cwd.clone());
        assert!(resolve_start_request(&direct).is_err());

        let err = resolve_cwd_from(None, || Ok(bad_cwd.clone())).unwrap_err();
        assert!(err.contains("UTF-8"));
    }

    #[test]
    fn relative_cwd_resolves_against_invoking_shell_dir() {
        let resolved =
            resolve_cwd_from(Some(Path::new("sub/dir")), || Ok(PathBuf::from("/work/repo")))
                .unwrap();
        assert_eq!(resolved.as_deref(), Some("/work/repo/sub/dir"));

        let abs = resolve_cwd_from(Some(Path::new("/abs/dir")), || {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "missing cwd",
            ))
        })
        .unwrap();
        assert_eq!(abs.as_deref(), Some("/abs/dir"));

        let spec = AcpLaunchSpec {
            agent: "claude".into(),
            cwd: Some(PathBuf::from("child")),
            ..AcpLaunchSpec::default()
        };
        let args = base_args("claude", Some("claude"), &[]);
        let req = request_from_spec(spec, &args, || Ok(PathBuf::from("/work/repo"))).unwrap();
        assert_eq!(req.cwd.as_deref(), Some("/work/repo/child"));
    }

    #[test]
    fn start_error_fallback_only_matches_unavailable_or_unsupported() {
        assert!(should_fallback_on_start_error(&ClientError::Connect(
            "no socket".into()
        )));
        for msg in [
            "unknown method \"acp.start\"",
            "unknown ACP agent \"agy\"",
            "ACP agent \"claude\" is not available on PATH",
            "ACP agent \"claude\" requires `npx` or `bunx` on PATH",
            "ACP agent \"copilot\" CLI not found on PATH",
            "ACP agent \"my\" program \"my-acp\" not found",
            "model override is not supported for ACP start yet",
        ] {
            assert!(
                should_fallback_on_start_error(&ClientError::Daemon(msg.into())),
                "expected fallback for {msg:?}"
            );
        }

        assert!(!should_fallback_on_start_error(&ClientError::Daemon(
            "acp.start is local-only".into()
        )));
        assert!(!should_fallback_on_start_error(&ClientError::Timeout));
        assert!(!should_fallback_on_start_error(&ClientError::Disconnected));
    }

    #[test]
    fn clap_forwards_double_dash_args_verbatim_for_typed_wrappers() {
        use clap::Parser;

        let parsed = crate::Cli::try_parse_from([
            "thurm",
            "acp",
            "claude",
            "--typed=claude",
            "--",
            "-p",
            "hi",
        ])
        .unwrap();
        let crate::Cmd::Acp(a) = parsed.cmd else {
            panic!("expected Cmd::Acp");
        };
        assert_eq!(a.agent, "claude");
        assert_eq!(a.typed.as_deref(), Some("claude"));
        assert_eq!(a.args, vec![OsString::from("-p"), OsString::from("hi")]);
        assert!(resolve_start_request(&a).unwrap().is_none());

        let help = crate::Cli::try_parse_from([
            "thurm",
            "acp",
            "claude",
            "--typed=claude",
            "--",
            "--help",
        ])
        .unwrap();
        let crate::Cmd::Acp(help_args) = help.cmd else {
            panic!("expected Cmd::Acp");
        };
        assert_eq!(help_args.args, vec![OsString::from("--help")]);
        assert!(resolve_start_request(&help_args).unwrap().is_none());

        let uuid = "12345678-1234-1234-1234-123456789abc";
        let resume = crate::Cli::try_parse_from([
            "thurm",
            "acp",
            "claude",
            "--typed=claude",
            "--",
            "--resume",
            uuid,
        ])
        .unwrap();
        let crate::Cmd::Acp(resume_args) = resume.cmd else {
            panic!("expected Cmd::Acp");
        };
        let resume_req = resolve_start_request(&resume_args).unwrap().unwrap();
        assert_eq!(resume_req.resume.as_deref(), Some(uuid));

        let pick_query = crate::Cli::try_parse_from([
            "thurm",
            "acp",
            "claude",
            "--typed=claude",
            "--",
            "--resume",
            "my-search-term",
        ])
        .unwrap();
        let crate::Cmd::Acp(pick_query_args) = pick_query.cmd else {
            panic!("expected Cmd::Acp");
        };
        assert!(resolve_start_request(&pick_query_args).unwrap().is_none());

        let pick = crate::Cli::try_parse_from([
            "thurm",
            "acp",
            "claude",
            "--typed=claude",
            "--",
            "--resume",
        ])
        .unwrap();
        let crate::Cmd::Acp(pick_args) = pick.cmd else {
            panic!("expected Cmd::Acp");
        };
        assert!(resolve_start_request(&pick_args).unwrap().is_none());

        let codex = crate::Cli::try_parse_from([
            "thurm",
            "acp",
            "codex",
            "--typed=codex",
            "--",
            "--yolo",
        ])
        .unwrap();
        let crate::Cmd::Acp(codex_args) = codex.cmd else {
            panic!("expected Cmd::Acp");
        };
        assert_eq!(codex_args.agent, "codex");
        assert_eq!(codex_args.typed.as_deref(), Some("codex"));
        assert_eq!(codex_args.args, vec![OsString::from("--yolo")]);
    }

    #[test]
    fn remote_flag_rejects_acp_and_plain() {
        use clap::Parser;

        for argv in [
            &["thurm", "--remote", "box", "acp", "claude"][..],
            &["thurm", "--remote", "box", "plain", "claude"][..],
        ] {
            let cli = crate::Cli::try_parse_from(argv).unwrap();
            let err = crate::run(cli).unwrap_err();
            assert!(
                err.to_string().contains("--remote"),
                "unexpected error for {argv:?}: {err}"
            );
        }
    }

    #[test]
    fn plain_rejects_control_chars_and_empty() {
        assert!(exec_plain(OsStr::new(""), &[]).is_err());
        assert!(exec_plain(OsStr::new("claude\n"), &[]).is_err());
        assert!(exec_plain(OsStr::new("claude\0bad"), &[]).is_err());
    }

    #[test]
    fn plain_preserves_first_native_arg_with_non_utf8_option_bytes() {
        let bad_flag = OsString::from_vec(vec![b'-', b'-', b'f', 0xff, b'o']);
        let cli = crate::parse_cli_from([
            OsString::from("thurm"),
            OsString::from("plain"),
            OsString::from("claude"),
            bad_flag.clone(),
            OsString::from("rest"),
        ])
        .unwrap();
        let crate::Cmd::Plain(plain) = cli.cmd else {
            panic!("expected Cmd::Plain");
        };
        assert_eq!(plain.cli, OsString::from("claude"));
        assert_eq!(plain.args, vec![bad_flag.clone(), OsString::from("rest")]);

        // Optional `--` separator after the program name is stripped once.
        let cli_sep = crate::parse_cli_from([
            OsString::from("thurm"),
            OsString::from("plain"),
            OsString::from("claude"),
            OsString::from("--"),
            bad_flag.clone(),
        ])
        .unwrap();
        let crate::Cmd::Plain(plain_sep) = cli_sep.cmd else {
            panic!("expected Cmd::Plain");
        };
        assert_eq!(plain_sep.args, vec![bad_flag.clone()]);

        // Pre-program global flags remain parsed.
        let cli_remote = crate::parse_cli_from([
            OsString::from("thurm"),
            OsString::from("--remote"),
            OsString::from("box"),
            OsString::from("plain"),
            OsString::from("claude"),
            bad_flag.clone(),
        ])
        .unwrap();
        assert_eq!(cli_remote.remote.as_deref(), Some("box"));
        let crate::Cmd::Plain(plain_remote) = cli_remote.cmd else {
            panic!("expected Cmd::Plain");
        };
        assert_eq!(plain_remote.args, vec![bad_flag]);

        // `thurm plain --help` still delegates to Clap.
        assert!(crate::parse_cli_from(["thurm", "plain", "--help"]).is_err());
    }
}
