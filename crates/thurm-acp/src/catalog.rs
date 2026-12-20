//! Built-in and custom ACP agent catalog and safe `PATH` resolution.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// npm adapter package for Claude Code.
pub const CLAUDE_ADAPTER: &str = "@agentclientprotocol/claude-agent-acp";
/// npm adapter package for Codex.
pub const CODEX_ADAPTER: &str = "@agentclientprotocol/codex-acp";

/// How an ACP agent is launched so it speaks JSON-RPC over stdio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launch {
    /// The CLI itself speaks ACP with `args`.
    Native { args: Vec<String> },
    /// An npm adapter invoked via `npx`/`bunx`/`node`.
    Npm {
        package: String,
        version: String,
        cli_env: String,
    },
    /// User-defined command from configuration.
    Command {
        program: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
}

impl Launch {
    /// Whether this adapter supports `_meta.jetbrains.air.fork` message cuts.
    pub fn supports_message_cut(&self) -> bool {
        matches!(
            self,
            Self::Npm { package, .. }
                if package == CLAUDE_ADAPTER || package == CODEX_ADAPTER
        )
    }
}

/// Origin of a catalog entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    BuiltIn,
    Custom,
}

/// A custom ACP agent configured by the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomAgent {
    pub id: String,
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Detected ACP agent descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentInfo {
    pub id: String,
    pub name: String,
    pub cli: Option<String>,
    pub cli_path: Option<PathBuf>,
    pub launch: Launch,
    pub source: Source,
    pub available: bool,
    pub supports_message_cut: bool,
}

/// Static built-in definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Builtin {
    pub id: &'static str,
    pub name: &'static str,
    pub launch: BuiltinLaunch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinLaunch {
    Native(&'static [&'static str]),
    Npm {
        package: &'static str,
        pin: &'static str,
        cli_env: &'static str,
    },
}

/// Built-in ACP agents supported by Thurm.
pub const BUILTINS: &[Builtin] = &[
    Builtin {
        id: "claude",
        name: "Claude Code",
        launch: BuiltinLaunch::Npm {
            package: CLAUDE_ADAPTER,
            pin: "0.116.0",
            cli_env: "CLAUDE_CODE_EXECUTABLE",
        },
    },
    Builtin {
        id: "codex",
        name: "Codex",
        launch: BuiltinLaunch::Npm {
            package: CODEX_ADAPTER,
            pin: "2.13.0",
            cli_env: "CODEX_PATH",
        },
    },
    Builtin {
        id: "copilot",
        name: "GitHub Copilot",
        launch: BuiltinLaunch::Native(&["--acp"]),
    },
    Builtin {
        id: "agy",
        name: "Antigravity",
        launch: BuiltinLaunch::Native(&["acp"]),
    },
];

/// Return true if `id` is a built-in agent CLI name.
pub fn is_builtin(id: &str) -> bool {
    BUILTINS.iter().any(|b| b.id == id)
}

/// Detect all built-in and custom ACP agents against `path_env`.
pub fn detect(path_env: &OsStr, custom: &[CustomAgent]) -> Vec<AgentInfo> {
    let has_runner = which("npx", path_env).is_some() || which("bunx", path_env).is_some();
    let mut out: Vec<AgentInfo> = BUILTINS
        .iter()
        .map(|b| {
            let cli_path = which(b.id, path_env);
            let (launch, available) = match b.launch {
                BuiltinLaunch::Native(args) => (
                    Launch::Native {
                        args: args.iter().map(|s| (*s).to_owned()).collect(),
                    },
                    cli_path.is_some(),
                ),
                BuiltinLaunch::Npm {
                    package,
                    pin,
                    cli_env,
                } => (
                    Launch::Npm {
                        package: package.to_owned(),
                        version: pin.to_owned(),
                        cli_env: cli_env.to_owned(),
                    },
                    cli_path.is_some() && has_runner,
                ),
            };
            let supports_message_cut = launch.supports_message_cut();
            AgentInfo {
                id: b.id.to_owned(),
                name: b.name.to_owned(),
                cli: Some(b.id.to_owned()),
                cli_path,
                launch,
                source: Source::BuiltIn,
                available,
                supports_message_cut,
            }
        })
        .collect();

    let mut seen: HashSet<String> = BUILTINS.iter().map(|b| b.id.to_owned()).collect();
    for c in custom {
        if c.id.trim().is_empty() {
            log::warn!("ignoring custom ACP agent with empty id");
            continue;
        }
        if !seen.insert(c.id.clone()) {
            log::warn!("ignoring custom ACP agent with duplicate id {:?}", c.id);
            continue;
        }
        let cli_path = resolve_program(&c.program, path_env);
        let available = cli_path.is_some();
        out.push(AgentInfo {
            id: c.id.clone(),
            name: if c.name.is_empty() {
                c.id.clone()
            } else {
                c.name.clone()
            },
            cli: None,
            cli_path,
            launch: Launch::Command {
                program: c.program.clone(),
                args: c.args.clone(),
                env: c.env.clone(),
            },
            source: Source::Custom,
            available,
            supports_message_cut: false,
        });
    }

    out
}

/// Build a [`Command`] to spawn `agent` with optional extra CLI arguments and cwd.
pub fn build_command(
    agent: &AgentInfo,
    path_env: &OsStr,
    cwd: Option<&Path>,
    extra_args: &[String],
    extra_env: &[(String, String)],
) -> Result<Command, String> {
    let mut cmd = match &agent.launch {
        Launch::Native { args } => {
            let cli = agent
                .cli_path
                .as_deref()
                .map(absolutize_path)
                .ok_or_else(|| format!("ACP agent {:?} CLI not found on PATH", agent.id))?;
            let mut c = Command::new(cli);
            c.args(args);
            c.args(extra_args);
            c
        }
        Launch::Npm {
            package,
            version,
            cli_env,
        } => {
            let runner = which("npx", path_env)
                .or_else(|| which("bunx", path_env))
                .ok_or_else(|| {
                    format!("ACP agent {:?} requires `npx` or `bunx` on PATH", agent.id)
                })?;
            let mut c = Command::new(&runner);
            let is_npx = runner
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "npx");
            if is_npx {
                c.arg("--yes");
            }
            c.arg(format!("{package}@{version}"));
            c.args(extra_args);
            if let Some(cli) = &agent.cli_path {
                c.env(cli_env, absolutize_path(cli));
            }
            c
        }
        Launch::Command { program, args, env } => {
            let resolved = resolve_program(program, path_env)
                .ok_or_else(|| format!("ACP agent {:?} program {program:?} not found", agent.id))?;
            let mut c = Command::new(resolved);
            c.args(args);
            c.args(extra_args);
            for (k, v) in env {
                c.env(k, v);
            }
            c
        }
    };

    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    Ok(cmd)
}

fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn resolve_program(program: &str, path_env: &OsStr) -> Option<PathBuf> {
    if program.is_empty() || program.contains('\0') {
        return None;
    }
    if program.contains('/') {
        let p = PathBuf::from(program);
        return is_executable(&p).then(|| absolutize_path(&p));
    }
    which(program, path_env)
}

/// Find an executable named `program` on `path_env` (ignoring empty entries and path separators).
pub fn which(program: &str, path_env: &OsStr) -> Option<PathBuf> {
    if program.is_empty() || program.contains('/') || program.contains('\0') {
        return None;
    }
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(program);
        if is_executable(&candidate) {
            return Some(absolutize_path(&candidate));
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;

    use super::*;

    fn make_exec(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, "#!/bin/sh\n").unwrap();
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
        p
    }

    #[test]
    fn detects_builtins_and_custom_agents() {
        let tmp = std::env::temp_dir().join(format!("thurm-acp-cat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        make_exec(&tmp, "claude");
        make_exec(&tmp, "copilot");
        make_exec(&tmp, "npx");
        make_exec(&tmp, "my-acp");

        let path = OsString::from(tmp.as_os_str());
        let custom = vec![CustomAgent {
            id: "my".into(),
            name: "My Agent".into(),
            program: "my-acp".into(),
            args: vec!["--stdio".into()],
            env: vec![],
        }];
        let agents = detect(&path, &custom);
        assert_eq!(agents.len(), BUILTINS.len() + 1);
        let claude = agents.iter().find(|a| a.id == "claude").unwrap();
        assert!(claude.available);
        assert!(claude.supports_message_cut);

        let codex = agents.iter().find(|a| a.id == "codex").unwrap();
        assert!(!codex.available);
        assert!(codex.supports_message_cut);

        let copilot = agents.iter().find(|a| a.id == "copilot").unwrap();
        assert!(copilot.available);
        assert!(!copilot.supports_message_cut);

        let my = agents.iter().find(|a| a.id == "my").unwrap();
        assert!(my.available);
        assert_eq!(my.source, Source::Custom);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn which_rejects_slashes() {
        let path = OsString::from("/bin:/usr/bin");
        assert!(which("/bin/sh", &path).is_none());
        assert!(which("../sh", &path).is_none());
        assert!(which("", &path).is_none());
    }

    #[test]
    fn detect_rejects_colliding_and_empty_custom_ids() {
        let tmp = std::env::temp_dir().join(format!("thurm-acp-cat-dup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        make_exec(&tmp, "my-acp");

        let path = OsString::from(tmp.as_os_str());
        let custom = vec![
            CustomAgent {
                id: "claude".into(),
                name: "Shadow Claude".into(),
                program: "my-acp".into(),
                args: vec![],
                env: vec![],
            },
            CustomAgent {
                id: "  ".into(),
                name: "Empty".into(),
                program: "my-acp".into(),
                args: vec![],
                env: vec![],
            },
            CustomAgent {
                id: "custom-a".into(),
                name: "First".into(),
                program: "my-acp".into(),
                args: vec![],
                env: vec![],
            },
            CustomAgent {
                id: "custom-a".into(),
                name: "Second".into(),
                program: "my-acp".into(),
                args: vec![],
                env: vec![],
            },
        ];
        let agents = detect(&path, &custom);
        assert_eq!(agents.len(), BUILTINS.len() + 1);
        let claude = agents.iter().find(|a| a.id == "claude").unwrap();
        assert_eq!(claude.source, Source::BuiltIn);
        assert_eq!(claude.name, "Claude Code");

        let custom_a = agents.iter().find(|a| a.id == "custom-a").unwrap();
        assert_eq!(custom_a.name, "First");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn build_command_resolves_relative_executables_before_changing_cwd() {
        let tmp = std::env::temp_dir().join(format!("thurm-acp-cat-rel-{}", std::process::id()));
        let ws = tmp.join("workspace");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&ws).unwrap();
        let exec_path = make_exec(&tmp, "rel-agent");

        // Construct a relative path from the process cwd to `exec_path`.
        let cwd = std::env::current_dir().unwrap();
        let depth = cwd.components().count().saturating_sub(1);
        let mut rel = PathBuf::new();
        for _ in 0..depth {
            rel.push("..");
        }
        rel.push(exec_path.strip_prefix("/").unwrap());
        assert!(rel.is_relative());

        let agent = AgentInfo {
            id: "rel".into(),
            name: "Rel".into(),
            cli: None,
            cli_path: Some(rel.clone()),
            launch: Launch::Native { args: vec![] },
            source: Source::Custom,
            available: true,
            supports_message_cut: false,
        };
        let cmd = build_command(&agent, OsStr::new(""), Some(&ws), &[], &[]).unwrap();
        let prog = PathBuf::from(cmd.get_program());
        assert!(prog.is_absolute(), "expected absolute program, got {prog:?}");
        assert_eq!(cmd.get_current_dir(), Some(ws.as_path()));
        assert_eq!(fs::canonicalize(&prog).unwrap(), fs::canonicalize(&exec_path).unwrap());

        let resolved = resolve_program(rel.to_str().unwrap(), OsStr::new("")).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(fs::canonicalize(&resolved).unwrap(), fs::canonicalize(&exec_path).unwrap());

        let _ = fs::remove_dir_all(&tmp);
    }
}
