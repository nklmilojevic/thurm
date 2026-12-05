//! `thurm open`: open a URL or file in the Thurm app showing this pane (including over a remote
//! connection, with automatic `localhost` port forwarding). Run under the name `thurm-open` (a
//! single-word `$BROWSER` wrapper), `thurm` acts as `thurm open`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::{Value, json};
use thurm_client::Client;
use thurm_proto::ext::method;
use thurm_proto::{ENV_PANE_ID, PaneId};

use crate::ext;

pub const OPEN_TOOL: &str = "thurm-open";

#[derive(Debug, PartialEq, Eq)]
enum ToolAction {
    Open {
        pane: Option<PaneId>,
        leaf: bool,
        targets: Vec<String>,
    },
    Help,
}

fn parse_tool_args(args: &[String]) -> Result<ToolAction, String> {
    let mut pane: Option<PaneId> = None;
    let mut leaf = false;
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
            "usage: {OPEN_TOOL} [--leaf] [--pane ID] [--] URL|FILE..."
        ));
    }

    Ok(ToolAction::Open {
        pane,
        leaf,
        targets,
    })
}

/// `thurm` invoked via a `thurm-open` symlink (for `BROWSER=thurm-open`): `None` when `argv0`
/// is not `thurm-open`.
pub fn run_as_tool(argv0: &OsStr, args: &[OsString]) -> Option<ExitCode> {
    let name = Path::new(argv0).file_name()?.to_str()?;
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
            println!("usage: {OPEN_TOOL} [--leaf] [--pane ID] [--] URL|FILE...");
            Some(ExitCode::SUCCESS)
        }
        ToolAction::Open {
            pane,
            leaf,
            targets,
        } => {
            let result = (|| -> Result<ExitCode, Box<dyn std::error::Error>> {
                let c = crate::connect(false)?;
                run(&c, pane, leaf, &targets, false, false)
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

fn has_uri_scheme(s: &str) -> bool {
    let Some((scheme, _)) = s.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn is_web_or_file_url(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("file://")
}

/// Resolves a CLI target: when local (`!remote`), existing paths (even with colons) and relative
/// paths are expanded against `cwd` so the daemon gets an exact path regardless of shell OSC 7.
/// When `--remote` is in effect, bare paths are sent unchanged for the remote daemon to resolve.
fn resolve_cli_target(raw: &str, cwd: Option<&Path>, remote: bool) -> String {
    if remote || is_web_or_file_url(raw) {
        return raw.to_owned();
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
        return candidate.to_string_lossy().into_owned();
    }
    if has_uri_scheme(raw) {
        return raw.to_owned();
    }
    if candidate.is_absolute() {
        return candidate.to_string_lossy().into_owned();
    }
    raw.to_owned()
}

pub fn run(
    c: &Client,
    pane: Option<PaneId>,
    leaf: bool,
    targets: &[String],
    json_out: bool,
    remote: bool,
) -> Result<ExitCode, Box<dyn std::error::Error>> {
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
        let target = resolve_cli_target(raw, cwd.as_deref(), remote);
        let mut params = json!({ "target": target });
        if let Some(p) = pane {
            params["pane"] = json!(p);
        }
        if leaf {
            params["leaf"] = json!(true);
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
                targets: s(&["https://example.com"]),
            })
        );
        assert_eq!(
            parse_tool_args(&s(&["--leaf", "-p", "42", "--", "-weird.txt"])),
            Ok(ToolAction::Open {
                pane: Some(42),
                leaf: true,
                targets: s(&["-weird.txt"]),
            })
        );
        assert_eq!(
            parse_tool_args(&s(&["--pane=7", "a", "b"])),
            Ok(ToolAction::Open {
                pane: Some(7),
                leaf: false,
                targets: s(&["a", "b"]),
            })
        );
        assert_eq!(parse_tool_args(&s(&["--help"])), Ok(ToolAction::Help));
        assert!(parse_tool_args(&s(&[])).is_err());
        assert!(parse_tool_args(&s(&["--bogus", "x"])).is_err());
        assert!(parse_tool_args(&s(&["--pane", "nope", "x"])).is_err());
        assert!(parse_tool_args(&s(&["--pane"])).is_err());
    }

    #[test]
    fn resolve_cli_target_handles_urls_local_files_and_remote_mode() {
        let dir = std::env::temp_dir().join(format!("thurm-open-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let colon_file = dir.join("note:1.txt");
        std::fs::write(&colon_file, b"hi").unwrap();

        // Standard URLs stay untouched.
        assert_eq!(
            resolve_cli_target("https://example.com/a", Some(&dir), false),
            "https://example.com/a"
        );
        assert_eq!(
            resolve_cli_target("http://localhost:5173/app", Some(&dir), false),
            "http://localhost:5173/app"
        );
        assert_eq!(
            resolve_cli_target("mailto:hi@example.com", Some(&dir), false),
            "mailto:hi@example.com"
        );

        // Existing local file with a colon resolves to its path, not a URI scheme.
        assert_eq!(
            resolve_cli_target("note:1.txt", Some(&dir), false),
            colon_file.to_string_lossy()
        );

        // Non-existent relative path still resolves against cwd when local.
        assert_eq!(
            resolve_cli_target("sub/file.pdf", Some(&dir), false),
            dir.join("sub/file.pdf").to_string_lossy()
        );

        // Remote mode never resolves against the local cwd.
        assert_eq!(
            resolve_cli_target("sub/file.pdf", Some(&dir), true),
            "sub/file.pdf"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
