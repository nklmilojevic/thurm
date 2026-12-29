//! `thurm open`: open a URL or file in the Thurm app showing this pane (including over a remote
//! connection, with automatic `localhost` port forwarding). Run under the name `thurm-open` (a
//! single-word `$BROWSER` wrapper), `thurm` acts as `thurm open`. Run under the name `zed`,
//! `thurm` opens host paths in the attached Mac's Zed (`thurm open --app zed`).

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};

use serde_json::{Value, json};
use thurm_client::Client;
use thurm_proto::ext::method;
use thurm_proto::{ENV_CLIP_SHIMS, ENV_PANE_ID, PaneId, ZED_TOOL};

use crate::ext;

pub const OPEN_TOOL: &str = "thurm-open";
const ENV_ZED_DELEGATING: &str = "THURM_ZED_DELEGATING";

#[derive(Debug, PartialEq, Eq)]
enum ToolAction {
    Open {
        pane: Option<PaneId>,
        leaf: bool,
        app: Option<String>,
        verbose: bool,
        targets: Vec<String>,
    },
    Help,
}

#[derive(Debug, PartialEq, Eq)]
enum ZedAction {
    Open {
        pane: Option<PaneId>,
        targets: Vec<String>,
    },
    Help,
    Version,
    UnsupportedFlag(String),
}

fn parse_tool_args(args: &[String]) -> Result<ToolAction, String> {
    let mut pane: Option<PaneId> = None;
    let mut leaf = false;
    let mut app: Option<String> = None;
    let mut verbose = false;
    let mut targets = Vec::new();
    let mut it = args.iter();
    let mut rest_positional = false;

    while let Some(arg) = it.next() {
        if rest_positional {
            targets.push(arg.clone());
            continue;
        }
        match arg.as_str() {
            "--" => rest_positional = true,
            "-h" | "--help" => return Ok(ToolAction::Help),
            "--leaf" => leaf = true,
            "-v" | "--verbose" => verbose = true,
            "--app" => {
                let raw = it
                    .next()
                    .ok_or_else(|| format!("{OPEN_TOOL}: {arg} needs an app name"))?;
                app = Some(raw.clone());
            }
            s if s.starts_with("--app=") => {
                app = Some(s["--app=".len()..].to_owned());
            }
            "-p" | "--pane" => {
                let raw = it
                    .next()
                    .ok_or_else(|| format!("{OPEN_TOOL}: {arg} needs a pane id"))?;
                pane = Some(
                    raw.parse::<PaneId>()
                        .map_err(|_| format!("{OPEN_TOOL}: invalid pane id {raw:?}"))?,
                );
            }
            s if s.starts_with("--pane=") => {
                let raw = &s["--pane=".len()..];
                pane = Some(
                    raw.parse::<PaneId>()
                        .map_err(|_| format!("{OPEN_TOOL}: invalid pane id {raw:?}"))?,
                );
            }
            s if s.starts_with('-') && s != "-" => {
                return Err(format!("{OPEN_TOOL}: unknown option {s:?}"));
            }
            _ => targets.push(arg.clone()),
        }
    }

    if targets.is_empty() {
        return Err(format!(
            "usage: {OPEN_TOOL} [--leaf] [--app APP] [--pane ID] [-v|--verbose] [--] URL|FILE..."
        ));
    }

    Ok(ToolAction::Open {
        pane,
        leaf,
        app,
        verbose,
        targets,
    })
}

fn parse_zed_args(args: &[String]) -> Result<ZedAction, String> {
    let mut pane: Option<PaneId> = None;
    let mut targets = Vec::new();
    let mut it = args.iter();
    let mut rest_positional = false;

    while let Some(arg) = it.next() {
        if rest_positional {
            targets.push(arg.clone());
            continue;
        }
        match arg.as_str() {
            "--" => rest_positional = true,
            "-h" | "--help" => return Ok(ZedAction::Help),
            "-v" | "--version" => return Ok(ZedAction::Version),
            "-p" | "--pane" => {
                let raw = it
                    .next()
                    .ok_or_else(|| format!("{ZED_TOOL}: {arg} needs a pane id"))?;
                pane = Some(
                    raw.parse::<PaneId>()
                        .map_err(|_| format!("{ZED_TOOL}: invalid pane id {raw:?}"))?,
                );
            }
            s if s.starts_with("--pane=") => {
                let raw = &s["--pane=".len()..];
                pane = Some(
                    raw.parse::<PaneId>()
                        .map_err(|_| format!("{ZED_TOOL}: invalid pane id {raw:?}"))?,
                );
            }
            s if s.starts_with('-') => {
                return Ok(ZedAction::UnsupportedFlag(s.to_owned()));
            }
            _ => targets.push(arg.clone()),
        }
    }

    if targets.is_empty() {
        return Err(format!("usage: {ZED_TOOL} [--pane ID] [--] PATH..."));
    }

    Ok(ZedAction::Open { pane, targets })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated C string.
        unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_real_zed_in(
    path_env: Option<&OsStr>,
    self_exe: Option<&Path>,
    shims_dir: Option<&Path>,
    delegating: bool,
) -> Option<PathBuf> {
    if delegating {
        return None;
    }
    let path_env = path_env?;
    let self_exe = self_exe?;
    let self_canon = std::fs::canonicalize(self_exe).ok();
    #[cfg(unix)]
    let self_dev_ino = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(self_exe)
            .ok()
            .map(|m| (m.dev(), m.ino()))
    };
    #[cfg(unix)]
    if self_canon.is_none() && self_dev_ino.is_none() {
        return None;
    }
    #[cfg(not(unix))]
    if self_canon.is_none() {
        return None;
    }
    let shims_canon = shims_dir.map(|d| std::fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf()));

    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if let Some(shims) = shims_dir
            && dir == shims
        {
            continue;
        }
        if let Some(ref sc) = shims_canon
            && std::fs::canonicalize(&dir).ok().as_ref() == Some(sc)
        {
            continue;
        }
        let candidate = dir.join(ZED_TOOL);
        if !is_executable_file(&candidate) {
            continue;
        }
        if let (Some(sc), Ok(cc)) = (&self_canon, std::fs::canonicalize(&candidate))
            && cc == *sc
        {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let (Some(self_id), Ok(meta)) = (self_dev_ino, std::fs::metadata(&candidate))
                && (meta.dev(), meta.ino()) == self_id
            {
                continue;
            }
        }
        return Some(candidate);
    }
    None
}

fn find_real_zed() -> Option<PathBuf> {
    let delegating = std::env::var_os(ENV_ZED_DELEGATING).is_some();
    let path_env = std::env::var_os("PATH");
    let self_exe = std::env::current_exe().ok();
    let shims_dir = std::env::var_os(ENV_CLIP_SHIMS).map(PathBuf::from);
    find_real_zed_in(
        path_env.as_deref(),
        self_exe.as_deref(),
        shims_dir.as_deref(),
        delegating,
    )
}

fn exit_status_code(status: ExitStatus) -> ExitCode {
    if let Some(code) = status.code() {
        return ExitCode::from(code.clamp(0, 255) as u8);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return ExitCode::from(128i32.saturating_add(sig).clamp(128, 255) as u8);
        }
    }
    ExitCode::FAILURE
}

fn delegate_real_zed(real: &Path, args: &[OsString]) -> ExitCode {
    match Command::new(real)
        .env(ENV_ZED_DELEGATING, "1")
        .args(args)
        .status()
    {
        Ok(status) => exit_status_code(status),
        Err(e) => {
            eprintln!("{ZED_TOOL}: failed to run {}: {e}", real.display());
            ExitCode::FAILURE
        }
    }
}

fn run_as_zed(args: &[OsString]) -> ExitCode {
    let in_thurm = std::env::var_os(ENV_PANE_ID).is_some_and(|v| !v.is_empty());
    if !in_thurm {
        if let Some(real) = find_real_zed() {
            return delegate_real_zed(&real, args);
        }
        eprintln!(
            "{ZED_TOOL}: not running inside Thurm (no ${ENV_PANE_ID}) and no local zed found on PATH"
        );
        return ExitCode::FAILURE;
    }

    let str_args: Vec<String> = match args
        .iter()
        .map(|a| {
            a.to_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{ZED_TOOL}: argument is not valid UTF-8"))
        })
        .collect()
    {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let action = match parse_zed_args(&str_args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    match action {
        ZedAction::Help => {
            println!("usage: {ZED_TOOL} [--pane ID] [--] PATH...");
            ExitCode::SUCCESS
        }
        ZedAction::Version => {
            if let Some(real) = find_real_zed() {
                delegate_real_zed(&real, args)
            } else {
                println!("{ZED_TOOL} (thurm shim)");
                ExitCode::SUCCESS
            }
        }
        ZedAction::UnsupportedFlag(flag) => {
            if let Some(real) = find_real_zed() {
                delegate_real_zed(&real, args)
            } else {
                eprintln!("{ZED_TOOL}: option {flag} is not supported over remote Thurm");
                ExitCode::FAILURE
            }
        }
        ZedAction::Open { pane, targets } => {
            let result = (|| -> Result<ExitCode, Box<dyn std::error::Error>> {
                let c = crate::connect(false)?;
                run(&c, pane, false, Some(ZED_TOOL), &targets, false, false, false)
            })();
            match result {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("{ZED_TOOL}: {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// `thurm` invoked via a `thurm-open` or `zed` symlink: `None` when `argv0` is neither.
pub fn run_as_tool(argv0: &OsStr, args: &[OsString]) -> Option<ExitCode> {
    let name = Path::new(argv0).file_name()?.to_str()?;
    if name == ZED_TOOL {
        return Some(run_as_zed(args));
    }
    if name != OPEN_TOOL {
        return None;
    }
    let str_args: Vec<String> = match args
        .iter()
        .map(|a| {
            a.to_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{OPEN_TOOL}: argument is not valid UTF-8"))
        })
        .collect()
    {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return Some(ExitCode::FAILURE);
        }
    };
    let action = match parse_tool_args(&str_args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return Some(ExitCode::FAILURE);
        }
    };
    match action {
        ToolAction::Help => {
            println!(
                "usage: {OPEN_TOOL} [--leaf] [--app APP] [--pane ID] [-v|--verbose] [--] URL|FILE..."
            );
            Some(ExitCode::SUCCESS)
        }
        ToolAction::Open {
            pane,
            leaf,
            app,
            verbose,
            targets,
        } => {
            let result = (|| -> Result<ExitCode, Box<dyn std::error::Error>> {
                let c = crate::connect(false)?;
                run(&c, pane, leaf, app.as_deref(), &targets, false, false, verbose)
            })();
            match result {
                Ok(code) => Some(code),
                Err(e) => {
                    eprintln!("{OPEN_TOOL}: {e}");
                    Some(ExitCode::FAILURE)
                }
            }
        }
    }
}

fn is_valid_uri_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn has_uri_scheme(s: &str) -> bool {
    s.split_once(':')
        .is_some_and(|(scheme, _)| is_valid_uri_scheme(scheme))
}

fn has_authority_uri_scheme(s: &str) -> bool {
    s.split_once("://")
        .is_some_and(|(scheme, _)| is_valid_uri_scheme(scheme))
}

fn is_web_or_file_url(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("file://")
}

/// Normalizes an absolute path, dropping `.` segments and resolving symlinks before
/// collapsing `..` so symlinked directories follow POSIX parent semantics.
fn resolve_host_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::Normal(seg) => out.push(seg),
            Component::ParentDir => {
                if let Ok(canon) = std::fs::canonicalize(&out) {
                    out = canon;
                }
                if out.parent().is_some() {
                    out.pop();
                }
            }
            Component::Prefix(p) => out.push(p.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// Splits an optional trailing `:line` or `:line:col` suffix from `raw`.
fn split_line_col(raw: &str) -> (&str, Option<&str>) {
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let Some((head, tail)) = raw.rsplit_once(':') else {
        return (raw, None);
    };
    if head.is_empty() || !is_digits(tail) {
        return (raw, None);
    }
    if let Some((base, line)) = head.rsplit_once(':')
        && !base.is_empty()
        && is_digits(line)
    {
        return (base, Some(&raw[base.len()..]));
    }
    (head, Some(&raw[head.len()..]))
}

/// Resolves a CLI target: when local (`!remote`), existing paths (even with colons) and relative
/// paths are expanded against `cwd` so the daemon gets an exact path regardless of shell OSC 7.
/// When `app` is set, bare `file:line[:col]` paths are resolved as paths rather than URI schemes.
/// When `--remote` is in effect, bare paths are sent unchanged for the remote daemon to resolve.
fn resolve_cli_target(
    raw: &str,
    cwd: Option<&Path>,
    remote: bool,
    app: Option<&str>,
) -> Result<String, String> {
    if app.is_some() && raw.trim().is_empty() {
        return Err("missing target to open".into());
    }
    if remote {
        return Ok(raw.to_owned());
    }
    if let Some(app_name) = app {
        if has_authority_uri_scheme(raw) {
            return Ok(raw.to_owned());
        }
        let expand_join = |path_part: &str| -> PathBuf {
            let expanded = thurm_config::expand_home(path_part);
            if expanded.is_absolute() {
                expanded
            } else if let Some(base) = cwd {
                base.join(&expanded)
            } else {
                expanded
            }
        };
        let full = expand_join(raw);
        if full.is_absolute() {
            let resolved_full = resolve_host_path(&full);
            if resolved_full.exists() {
                let s = resolved_full
                    .to_str()
                    .ok_or_else(|| "path is not valid UTF-8".to_owned())?;
                if split_line_col(s).1.is_some() {
                    return Err(format!(
                        "cannot open literal path {s:?} in {app_name}: trailing numeric `:line` suffix is ambiguous in zed:// URLs"
                    ));
                }
                return Ok(s.to_owned());
            }
        }
        let (base_raw, suffix) = split_line_col(raw);
        let candidate = expand_join(base_raw);
        if candidate.is_absolute() {
            let mut resolved = resolve_host_path(&candidate)
                .to_str()
                .ok_or_else(|| "path is not valid UTF-8".to_owned())?
                .to_owned();
            if split_line_col(&resolved).1.is_some() {
                return Err(format!(
                    "cannot open literal path {resolved:?} in {app_name}: trailing numeric `:line` suffix is ambiguous in zed:// URLs"
                ));
            }
            if let Some(suf) = suffix {
                resolved.push_str(suf);
            }
            return Ok(resolved);
        }
        return Ok(raw.to_owned());
    }
    if is_web_or_file_url(raw) {
        return Ok(raw.to_owned());
    }
    let expanded = thurm_config::expand_home(raw);
    let candidate: PathBuf = if expanded.is_absolute() {
        expanded.clone()
    } else if let Some(base) = cwd {
        base.join(&expanded)
    } else {
        expanded.clone()
    };
    if candidate.exists() {
        return Ok(candidate.to_string_lossy().into_owned());
    }
    if has_uri_scheme(raw) {
        return Ok(raw.to_owned());
    }
    if candidate.is_absolute() {
        return Ok(candidate.to_string_lossy().into_owned());
    }
    Ok(raw.to_owned())
}

fn verbose_callback_notice(target: &str) -> Option<String> {
    let ep = thurm_remote::policy::oauth_callback_endpoint(target)?;
    Some(format!(
        "thurm open: detected OAuth callback on {}:{}",
        ep.display_host(),
        ep.port
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    c: &Client,
    pane: Option<PaneId>,
    leaf: bool,
    app: Option<&str>,
    targets: &[String],
    json_out: bool,
    remote: bool,
    verbose: bool,
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let mut stderr = std::io::stderr();
    run_with_stderr(
        c,
        pane,
        leaf,
        app,
        targets,
        json_out,
        remote,
        verbose,
        &mut stderr,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_with_stderr(
    c: &Client,
    pane: Option<PaneId>,
    leaf: bool,
    app: Option<&str>,
    targets: &[String],
    json_out: bool,
    remote: bool,
    verbose: bool,
    stderr: &mut impl std::io::Write,
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    if app.is_some() && !c.has_capability(thurm_proto::CAP_EXT_OPEN_APP) {
        return Err("the connected Thurm daemon does not support --app (update thurmd)".into());
    }
    let pane = pane.or_else(|| {
        if remote {
            None
        } else {
            std::env::var(ENV_PANE_ID).ok()?.parse::<PaneId>().ok()
        }
    });
    let cwd = (!remote).then(|| std::env::current_dir().ok()).flatten();

    let mut results: Vec<Value> = Vec::with_capacity(targets.len());
    let mut all_opened = true;

    for raw in targets {
        let target = resolve_cli_target(raw, cwd.as_deref(), remote, app)?;
        if verbose
            && app.is_none()
            && let Some(notice) = verbose_callback_notice(&target)
        {
            let _ = writeln!(stderr, "{notice}");
        }
        let mut params = json!({ "target": target });
        if let Some(p) = pane {
            params["pane"] = json!(p);
        }
        if leaf {
            params["leaf"] = json!(true);
        }
        if let Some(app_name) = app {
            params["app"] = json!(app_name);
        }
        let resp = ext::call(c, method::UI_OPEN, params)?;
        let opened = resp
            .get("opened")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| resp.as_bool().unwrap_or(false));
        if !opened {
            all_opened = false;
        }
        results.push(json!({ "target": raw, "opened": opened }));
    }

    if json_out {
        let out = if results.len() == 1 {
            results.into_iter().next().unwrap()
        } else {
            Value::Array(results)
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(ExitCode::SUCCESS);
    }

    if all_opened {
        Ok(ExitCode::SUCCESS)
    } else {
        Err("cancelled".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn parse_tool_args_handles_urls_flags_and_errors() {
        assert_eq!(
            parse_tool_args(&s(&["https://example.com"])),
            Ok(ToolAction::Open {
                pane: None,
                leaf: false,
                app: None,
                verbose: false,
                targets: s(&["https://example.com"]),
            })
        );
        assert_eq!(
            parse_tool_args(&s(&["--leaf", "-v", "-p", "42", "--", "-weird.txt"])),
            Ok(ToolAction::Open {
                pane: Some(42),
                leaf: true,
                app: None,
                verbose: true,
                targets: s(&["-weird.txt"]),
            })
        );
        assert_eq!(
            parse_tool_args(&s(&["--verbose", "--pane=7", "--app", "zed", "a", "b"])),
            Ok(ToolAction::Open {
                pane: Some(7),
                leaf: false,
                app: Some("zed".into()),
                verbose: true,
                targets: s(&["a", "b"]),
            })
        );
        assert_eq!(
            parse_tool_args(&s(&["--app=zed", "."])),
            Ok(ToolAction::Open {
                pane: None,
                leaf: false,
                app: Some("zed".into()),
                verbose: false,
                targets: s(&["."]),
            })
        );
        assert_eq!(parse_tool_args(&s(&["--help"])), Ok(ToolAction::Help));
        assert!(parse_tool_args(&s(&[])).is_err());
        assert!(parse_tool_args(&s(&["--bogus", "x"])).is_err());
        assert!(parse_tool_args(&s(&["--pane", "nope", "x"])).is_err());
        assert!(parse_tool_args(&s(&["--pane"])).is_err());
        assert!(parse_tool_args(&s(&["--app"])).is_err());
    }

    #[test]
    fn parse_zed_args_handles_paths_flags_and_unsupported_options() {
        assert_eq!(
            parse_zed_args(&s(&["."])),
            Ok(ZedAction::Open {
                pane: None,
                targets: s(&["."]),
            })
        );
        assert_eq!(
            parse_zed_args(&s(&["-p", "11", "src/main.rs:42:10", "README.md"])),
            Ok(ZedAction::Open {
                pane: Some(11),
                targets: s(&["src/main.rs:42:10", "README.md"]),
            })
        );
        assert_eq!(
            parse_zed_args(&s(&["--pane=7", "--", "-dash-file.txt"])),
            Ok(ZedAction::Open {
                pane: Some(7),
                targets: s(&["-dash-file.txt"]),
            })
        );
        assert_eq!(parse_zed_args(&s(&["-h"])), Ok(ZedAction::Help));
        assert_eq!(parse_zed_args(&s(&["--help"])), Ok(ZedAction::Help));
        assert_eq!(parse_zed_args(&s(&["-v"])), Ok(ZedAction::Version));
        assert_eq!(parse_zed_args(&s(&["--version"])), Ok(ZedAction::Version));
        assert_eq!(
            parse_zed_args(&s(&["--wait", "a.rs"])),
            Ok(ZedAction::UnsupportedFlag("--wait".into()))
        );
        assert_eq!(
            parse_zed_args(&s(&["-n", "."])),
            Ok(ZedAction::UnsupportedFlag("-n".into()))
        );
        assert_eq!(
            parse_zed_args(&s(&["-"])),
            Ok(ZedAction::UnsupportedFlag("-".into()))
        );
        assert!(parse_zed_args(&s(&[])).is_err());
        assert!(parse_zed_args(&s(&["--pane", "abc", "."])).is_err());
        assert!(parse_zed_args(&s(&["--pane"])).is_err());
    }

    #[test]
    fn resolve_cli_target_handles_urls_local_files_and_remote_mode() {
        let dir = std::env::temp_dir().join(format!("thurm-open-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let colon_file = dir.join("note:1.txt");
        std::fs::write(&colon_file, b"hi").unwrap();
        let literal_colon = dir.join("note:1");
        std::fs::write(&literal_colon, b"hi").unwrap();

        // Standard URLs stay untouched.
        assert_eq!(
            resolve_cli_target("https://example.com/a", Some(&dir), false, None).unwrap(),
            "https://example.com/a"
        );
        assert_eq!(
            resolve_cli_target("http://localhost:5173/app", Some(&dir), false, None).unwrap(),
            "http://localhost:5173/app"
        );
        assert_eq!(
            resolve_cli_target("mailto:hi@example.com", Some(&dir), false, None).unwrap(),
            "mailto:hi@example.com"
        );

        // Existing local file with a colon resolves to its path, not a URI scheme.
        assert_eq!(
            resolve_cli_target("note:1.txt", Some(&dir), false, None).unwrap(),
            colon_file.to_string_lossy()
        );

        // Non-existent relative path still resolves against cwd when local.
        assert_eq!(
            resolve_cli_target("sub/file.pdf", Some(&dir), false, None).unwrap(),
            dir.join("sub/file.pdf").to_string_lossy()
        );

        // Remote mode never resolves against the local cwd.
        assert_eq!(
            resolve_cli_target("sub/file.pdf", Some(&dir), true, None).unwrap(),
            "sub/file.pdf"
        );
        assert_eq!(
            resolve_cli_target("main.rs:42", Some(&dir), true, Some("zed")).unwrap(),
            "main.rs:42"
        );

        // App mode (`--app zed`): rejects empty targets, resolves `.`, `..`, bare `main.rs:42:10`,
        // accepts non-numeric colon filenames like `note:1.txt`, rejects ambiguous literal `note:1`,
        // and passes explicit `scheme://` through unchanged for daemon validation.
        assert_eq!(
            resolve_cli_target("", Some(&dir), false, Some("zed")).unwrap_err(),
            "missing target to open"
        );
        assert_eq!(
            resolve_cli_target("   ", Some(&dir), false, Some("zed")).unwrap_err(),
            "missing target to open"
        );
        assert_eq!(
            resolve_cli_target(".", Some(&dir), false, Some("zed")).unwrap(),
            resolve_host_path(&dir).to_string_lossy()
        );
        assert_eq!(
            resolve_cli_target("main.rs:42", Some(&dir), false, Some("zed")).unwrap(),
            format!("{}:42", resolve_host_path(&dir.join("main.rs")).display())
        );
        assert_eq!(
            resolve_cli_target("sub/../main.rs:42:10", Some(&dir), false, Some("zed")).unwrap(),
            format!(
                "{}:42:10",
                resolve_host_path(&dir.join("main.rs")).display()
            )
        );
        assert_eq!(
            resolve_cli_target("note:1.txt", Some(&dir), false, Some("zed")).unwrap(),
            resolve_host_path(&colon_file).to_string_lossy()
        );
        let ambig = resolve_cli_target("note:1", Some(&dir), false, Some("zed")).unwrap_err();
        assert!(
            ambig.contains("ambiguous in zed:// URLs") && ambig.contains("note:1"),
            "{ambig}"
        );
        // Trailing `.` or `/` or cwd ending in `:digits` resolves to a path ending in `:digits`
        // and must also be rejected as ambiguous in zed:// URLs.
        let colon_dir = dir.join("work:1");
        std::fs::create_dir_all(&colon_dir).unwrap();
        let ambig_cwd = resolve_cli_target(".", Some(&colon_dir), false, Some("zed")).unwrap_err();
        assert!(
            ambig_cwd.contains("ambiguous in zed:// URLs") && ambig_cwd.contains("work:1"),
            "{ambig_cwd}"
        );
        let ambig_slash =
            resolve_cli_target("work:1/", Some(&dir), false, Some("zed")).unwrap_err();
        assert!(
            ambig_slash.contains("ambiguous in zed:// URLs") && ambig_slash.contains("work:1"),
            "{ambig_slash}"
        );
        let ambig_dot =
            resolve_cli_target("work:1/.", Some(&dir), false, Some("zed")).unwrap_err();
        assert!(
            ambig_dot.contains("ambiguous in zed:// URLs") && ambig_dot.contains("work:1"),
            "{ambig_dot}"
        );
        let ambig_with_line =
            resolve_cli_target("work:1/.:42", Some(&dir), false, Some("zed")).unwrap_err();
        assert!(
            ambig_with_line.contains("ambiguous in zed:// URLs")
                && ambig_with_line.contains("work:1"),
            "{ambig_with_line}"
        );
        assert_eq!(
            resolve_cli_target("file:///abs/path", Some(&dir), false, Some("zed")).unwrap(),
            "file:///abs/path"
        );
        assert_eq!(
            resolve_cli_target("https://example.com", Some(&dir), false, Some("zed")).unwrap(),
            "https://example.com"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_cli_target_resolves_symlinks_before_parent_dir() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("thurm-open-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let work = base.join("work");
        let projects = base.join("projects");
        let repo = projects.join("repo");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let readme = projects.join("README");
        std::fs::write(&readme, b"hello").unwrap();
        symlink(&repo, work.join("link")).unwrap();

        let canon_projects = std::fs::canonicalize(&projects).unwrap();
        assert_eq!(
            resolve_cli_target("work/link/../README", Some(&base), false, Some("zed")).unwrap(),
            canon_projects.join("README").to_str().unwrap()
        );
        assert_eq!(
            resolve_cli_target("work/link/../newfile.rs", Some(&base), false, Some("zed")).unwrap(),
            canon_projects.join("newfile.rs").to_str().unwrap()
        );
        assert_eq!(
            resolve_cli_target("work/link/../README:42", Some(&base), false, Some("zed")).unwrap(),
            format!("{}:42", canon_projects.join("README").to_str().unwrap())
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_cli_target_rejects_non_utf8_cwd_in_app_mode() {
        use std::os::unix::ffi::OsStringExt;

        let bad_cwd = PathBuf::from(OsString::from_vec(b"/tmp/bad\xffdir".to_vec()));
        let err_dot = resolve_cli_target(".", Some(&bad_cwd), false, Some("zed")).unwrap_err();
        assert!(err_dot.contains("not valid UTF-8"), "{err_dot}");
        let err_file =
            resolve_cli_target("main.rs:42", Some(&bad_cwd), false, Some("zed")).unwrap_err();
        assert!(err_file.contains("not valid UTF-8"), "{err_file}");
    }

    #[test]
    fn find_real_zed_skips_self_hardlinks_and_fails_closed() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let base = std::env::temp_dir().join(format!("thurm-real-zed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let bin = base.join("bin");
        let shims = base.join("shims");
        let hard_dir = base.join("hard");
        let real_dir = base.join("real");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&hard_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();

        let self_bin = bin.join("thurm");
        std::fs::write(&self_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&self_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let shim_zed = shims.join("zed");
        symlink(&self_bin, &shim_zed).unwrap();

        let hard_zed = hard_dir.join("zed");
        std::fs::hard_link(&self_bin, &hard_zed).unwrap();

        let real_zed = real_dir.join("zed");
        std::fs::write(
            &real_zed,
            "#!/bin/sh\n[ \"$THURM_ZED_DELEGATING\" = \"1\" ] && exit 42 || exit 7\n",
        )
        .unwrap();
        std::fs::set_permissions(&real_zed, std::fs::Permissions::from_mode(0o755)).unwrap();

        // When PATH has shims before real_dir, shims/zed is skipped and real/zed is found.
        let path_both = std::env::join_paths([&shims, &real_dir]).unwrap();
        assert_eq!(
            find_real_zed_in(
                Some(path_both.as_os_str()),
                Some(&self_bin),
                Some(&shims),
                false,
            ),
            Some(real_zed.clone())
        );

        // Even without shims_dir set (outside Thurm), canonical self check still skips shims/zed.
        assert_eq!(
            find_real_zed_in(Some(path_both.as_os_str()), Some(&self_bin), None, false),
            Some(real_zed.clone())
        );

        // Hardlink to self_bin is skipped by (dev, ino) match.
        let path_hard_then_real = std::env::join_paths([&hard_dir, &real_dir]).unwrap();
        assert_eq!(
            find_real_zed_in(
                Some(path_hard_then_real.as_os_str()),
                Some(&self_bin),
                None,
                false,
            ),
            Some(real_zed.clone())
        );
        let path_only_hard = std::env::join_paths([&hard_dir]).unwrap();
        assert_eq!(
            find_real_zed_in(
                Some(path_only_hard.as_os_str()),
                Some(&self_bin),
                None,
                false,
            ),
            None
        );

        // THURM_ZED_DELEGATING=1 (delegating=true) fails closed to prevent dual-install loops.
        assert_eq!(
            find_real_zed_in(
                Some(path_both.as_os_str()),
                Some(&self_bin),
                Some(&shims),
                true,
            ),
            None
        );

        // delegate_real_zed passes THURM_ZED_DELEGATING=1 to the delegated child process.
        assert_eq!(delegate_real_zed(&real_zed, &[]), ExitCode::from(42));

        // Unresolvable self_exe (None or deleted/missing path) fails closed.
        assert_eq!(
            find_real_zed_in(Some(path_both.as_os_str()), None, Some(&shims), false),
            None
        );
        let missing_self = base.join("deleted-thurm");
        assert_eq!(
            find_real_zed_in(
                Some(path_both.as_os_str()),
                Some(&missing_self),
                Some(&shims),
                false,
            ),
            None
        );

        // When only shims is on PATH, returns None (never loops back to self).
        let path_only_shims = std::env::join_paths([&shims]).unwrap();
        assert_eq!(
            find_real_zed_in(
                Some(path_only_shims.as_os_str()),
                Some(&self_bin),
                Some(&shims),
                false,
            ),
            None
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_run_with_app_fails_closed_when_daemon_lacks_ext_open_app_capability() {
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use thurm_client::ConnectOptions;
        use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

        let dir = std::env::temp_dir().join(format!("thurm-open-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("old-daemon.sock");
        let ln = UnixListener::bind(&sock).unwrap();
        let saw_ext = Arc::new(AtomicBool::new(false));
        let saw_ext_srv = Arc::clone(&saw_ext);
        let srv = std::thread::spawn(move || {
            let (mut peer, _) = ln.accept().unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let result = match env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        // Omit CAP_EXT_OPEN_APP to simulate an older daemon.
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                    Request::Ext { .. } => {
                        saw_ext_srv.store(true, Ordering::SeqCst);
                        Ok(Response::Text(r#"{"opened":true}"#.into()))
                    }
                    _ => Ok(Response::Ok),
                };
                if codec::write_message(&mut peer, &ServerMessage::Response { id: env.id, result })
                    .is_err()
                {
                    break;
                }
            }
        });

        let client = Client::connect(
            ConnectOptions {
                socket: sock.clone(),
                spawn_daemon: None,
                client_name: "test",
                ui: false,
            },
            |_| {},
            || {},
        )
        .unwrap();

        let err = run(&client, None, false, Some("zed"), &s(&["/tmp"]), false, false, false).unwrap_err();
        assert!(err.to_string().contains("update thurmd"), "{err}");
        assert!(
            !saw_ext.load(Ordering::SeqCst),
            "must not send ui.open to a daemon without CAP_EXT_OPEN_APP"
        );

        drop(client);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_run_verbose_reports_detected_oauth_callback_port_to_stderr() {
        use std::os::unix::net::UnixListener;
        use thurm_client::ConnectOptions;
        use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

        let dir = std::env::temp_dir().join(format!("thurm-open-verbose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("daemon.sock");
        let ln = UnixListener::bind(&sock).unwrap();
        let srv = std::thread::spawn(move || {
            let (mut peer, _) = ln.accept().unwrap();
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut peer) {
                let result = match env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                    Request::Ext { .. } => Ok(Response::Text(r#"{"opened":true}"#.into())),
                    _ => Ok(Response::Ok),
                };
                if codec::write_message(&mut peer, &ServerMessage::Response { id: env.id, result })
                    .is_err()
                {
                    break;
                }
            }
        });

        let client = Client::connect(
            ConnectOptions {
                socket: sock.clone(),
                spawn_daemon: None,
                client_name: "test",
                ui: false,
            },
            |_| {},
            || {},
        )
        .unwrap();

        let oauth_url = "https://claude.ai/oauth/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A54321%2Fcallback";

        // Verbose on -> writes detected callback port to stderr.
        let mut stderr = Vec::new();
        let code = run_with_stderr(
            &client,
            None,
            false,
            None,
            &s(&[oauth_url]),
            false,
            false,
            true,
            &mut stderr,
        )
        .unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        let err_text = String::from_utf8(stderr).unwrap();
        assert!(
            err_text.contains("54321"),
            "expected detected callback port in stderr, got: {err_text:?}"
        );

        // Verbose off -> stderr stays silent.
        let mut quiet = Vec::new();
        let code = run_with_stderr(
            &client,
            None,
            false,
            None,
            &s(&[oauth_url]),
            false,
            false,
            false,
            &mut quiet,
        )
        .unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(quiet.is_empty(), "expected empty stderr without -v");

        // Verbose on for regular URL or direct localhost URL -> no false callback notice.
        let mut non_oauth = Vec::new();
        let code = run_with_stderr(
            &client,
            None,
            false,
            None,
            &s(&["https://example.com", "http://localhost:5173/app"]),
            false,
            false,
            true,
            &mut non_oauth,
        )
        .unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(
            non_oauth.is_empty(),
            "unexpected callback notice: {:?}",
            String::from_utf8(non_oauth)
        );

        drop(client);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
