//! Per-CLI `--typed=<cli>` flag grammar translator.
//!
//! Translates interactive invocations of `claude`, `codex`, `copilot`, and
//! `agy` into an [`AcpLaunchSpec`]. Returns `None` for non-interactive flags
//! (`-p`/`--print`, `exec`), subcommands, unknown flags, or conflicting start
//! flags so the caller passes the command straight through to the real CLI.

use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::slice::Iter;

use serde::{Deserialize, Serialize};

/// How an ACP chat session should be started.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AcpStart {
    #[default]
    New,
    Continue,
    Resume {
        session_id: String,
    },
    Pick {
        query: Option<String>,
    },
}

/// Translated launch parameters for an ACP agent session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpLaunchSpec {
    pub agent: String,
    pub start: AcpStart,
    pub fork: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    pub prompt: Option<String>,
    pub add_dirs: Vec<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub forward_args: Vec<String>,
}

impl AcpLaunchSpec {
    /// Returns `true` when every option in this spec is supported by the
    /// daemon ACP launcher without rejecting or silently dropping flags.
    pub fn is_supported_by_daemon(&self) -> bool {
        !matches!(self.start, AcpStart::Continue | AcpStart::Pick { .. })
            && (!self.fork || matches!(self.start, AcpStart::Resume { .. }))
            && self.model.as_deref().is_none_or(str::is_empty)
            && self.effort.as_deref().is_none_or(str::is_empty)
            && self.mode.as_deref().is_none_or(str::is_empty)
            && self.add_dirs.is_empty()
            && self.forward_args.is_empty()
    }
}

/// Translate `cli` invoked with `args` into an [`AcpLaunchSpec`].
///
/// Returns `None` whenever the arguments ask for non-interactive behavior,
/// a subcommand, or a flag this grammar does not safely map.
pub fn parse_typed(cli: &str, args: &[String]) -> Option<AcpLaunchSpec> {
    parse_typed_in(cli, args, None)
}

/// Translate `cli` invoked with `args` relative to `base_cwd`, resolving any
/// relative `cwd` or `add_dirs` entries on the client before crossing to the daemon.
pub fn parse_typed_in(
    cli: &str,
    args: &[String],
    base_cwd: Option<&Path>,
) -> Option<AcpLaunchSpec> {
    let mut spec = match cli {
        "claude" => parse_with::<Claude>(cli, args),
        "codex" => parse_with::<Codex>(cli, args),
        "copilot" => parse_with::<Copilot>(cli, args),
        "agy" => parse_with::<Agy>(cli, args),
        _ => None,
    }?;
    if let Some(base) = base_cwd {
        if let Some(cwd) = &mut spec.cwd
            && cwd.is_relative()
        {
            *cwd = base.join(&*cwd);
        }
        for dir in &mut spec.add_dirs {
            if dir.is_relative() {
                *dir = base.join(&*dir);
            }
        }
    }
    Some(spec)
}

/// Like [`parse_typed_in`], but returns `None` when the spec uses launch options
/// the daemon cannot honor yet so callers fall back to the native CLI.
pub fn parse_typed_for_daemon(
    cli: &str,
    args: &[String],
    base_cwd: Option<&Path>,
) -> Option<AcpLaunchSpec> {
    let spec = parse_typed_in(cli, args, base_cwd)?;
    spec.is_supported_by_daemon().then_some(spec)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    Gnu,
    Go,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Takes {
    Nothing,
    One,
    Maybe,
    Many,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
    Continue,
    Resume,
    Prompt,
    Model,
    Effort,
    Mode,
    AddDir,
    Cwd,
    Fork,
    Bypass,
    Forward,
    Ignore,
}

struct Flag {
    names: &'static [&'static str],
    takes: Takes,
    does: Does,
}

const fn flag(names: &'static [&'static str], takes: Takes, does: Does) -> Flag {
    Flag { names, takes, does }
}

type Args<'a> = Peekable<Iter<'a, String>>;

trait Grammar: Default {
    const STYLE: Style;
    const FLAGS: &'static [Flag];
    const SUBCOMMANDS: &'static [&'static str];
    const BYPASS_MODE: &'static str;

    fn word(&mut self, spec: &mut AcpLaunchSpec, word: &str, saw_word: bool) -> Option<()> {
        if !saw_word && Self::SUBCOMMANDS.contains(&word) {
            return None;
        }
        if spec.prompt.is_some() {
            return None;
        }
        spec.prompt = Some(word.to_owned());
        Some(())
    }

    fn finish(self, spec: AcpLaunchSpec) -> Option<AcpLaunchSpec> {
        Some(spec)
    }
}

fn parse_with<G: Grammar>(cli: &str, args: &[String]) -> Option<AcpLaunchSpec> {
    let mut g = G::default();
    let mut spec = AcpLaunchSpec {
        agent: cli.to_owned(),
        ..AcpLaunchSpec::default()
    };
    let mut saw_word = false;
    let mut bypass = false;
    let mut it = args.iter().peekable();

    while let Some(arg) = it.next() {
        if arg == "--" {
            for word in it.by_ref() {
                g.word(&mut spec, word, saw_word)?;
                saw_word = true;
            }
            break;
        }
        match parse_flag(G::STYLE, G::FLAGS, arg, &mut it)? {
            Read::Word => {
                g.word(&mut spec, arg, saw_word)?;
                saw_word = true;
            }
            Read::Off => {}
            Read::Flag(f, values) => {
                if values.iter().any(String::is_empty) {
                    return None;
                }
                match f.does {
                    Does::Continue => set_start(&mut spec, AcpStart::Continue)?,
                    Does::Resume => set_start(&mut spec, parse_resume(values.first().cloned()))?,
                    Does::Prompt => {
                        if spec.prompt.is_some() {
                            return None;
                        }
                        spec.prompt = values.into_iter().next();
                    }
                    Does::Model => spec.model = values.into_iter().next(),
                    Does::Effort => spec.effort = values.into_iter().next(),
                    Does::Mode => {
                        if !bypass {
                            spec.mode = values.into_iter().next();
                        }
                    }
                    Does::AddDir => spec.add_dirs.extend(values.into_iter().map(PathBuf::from)),
                    Does::Cwd => spec.cwd = values.into_iter().next().map(PathBuf::from),
                    Does::Fork => spec.fork = true,
                    Does::Bypass => {
                        bypass = true;
                        spec.mode = Some(G::BYPASS_MODE.to_owned());
                    }
                    Does::Forward => push_forward(G::STYLE, f, values, &mut spec.forward_args),
                    Does::Ignore => {}
                }
            }
        }
    }

    if spec.fork && spec.start == AcpStart::New {
        return None;
    }
    g.finish(spec)
}

enum Read {
    Word,
    Off,
    Flag(&'static Flag, Vec<String>),
}

fn parse_flag(style: Style, flags: &'static [Flag], arg: &str, rest: &mut Args<'_>) -> Option<Read> {
    if arg.len() < 2 || !arg.starts_with('-') {
        return Some(Read::Word);
    }
    let (name, inline) = match arg.split_once('=') {
        Some((n, v)) if style == Style::Go || n.starts_with("--") => (n, Some(v)),
        _ => (arg, None),
    };
    let f = flags.iter().find(|f| match style {
        Style::Gnu => f.names.contains(&name),
        Style::Go => {
            let bare = name.trim_start_matches('-');
            f.names.iter().any(|k| k.trim_start_matches('-') == bare)
        }
    })?;
    let values = match (f.takes, inline) {
        (Takes::Nothing, None) => Vec::new(),
        (Takes::Nothing, Some(v)) if style == Style::Go => {
            if !parse_go_bool(v)? {
                if matches!(f.does, Does::Forward) {
                    return Some(Read::Flag(f, vec!["false".to_owned()]));
                }
                return Some(Read::Off);
            }
            Vec::new()
        }
        (Takes::Nothing, Some(_)) => return None,
        (_, Some(v)) => vec![v.to_owned()],
        (Takes::One, None) => vec![rest.next_if(|n| *n != "--")?.clone()],
        (Takes::Maybe, None) => rest
            .next_if(|n| !n.is_empty() && !n.starts_with('-'))
            .cloned()
            .into_iter()
            .collect(),
        (Takes::Many, None) => {
            let mut vs = vec![rest.next_if(|n| *n != "--")?.clone()];
            while let Some(v) = rest.next_if(|n| !(n.len() > 1 && n.starts_with('-'))) {
                vs.push(v.clone());
            }
            vs
        }
    };
    Some(Read::Flag(f, values))
}

fn parse_go_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

fn set_start(spec: &mut AcpLaunchSpec, start: AcpStart) -> Option<()> {
    if spec.start != AcpStart::New {
        return None;
    }
    spec.start = start;
    Some(())
}

fn parse_resume(val: Option<String>) -> AcpStart {
    match val {
        None => AcpStart::Pick { query: None },
        Some(id) if is_uuid(&id) => AcpStart::Resume { session_id: id },
        Some(q) => AcpStart::Pick { query: Some(q) },
    }
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn push_forward(style: Style, f: &Flag, values: Vec<String>, out: &mut Vec<String>) {
    match style {
        Style::Go if values.is_empty() => out.push(f.names[0].to_owned()),
        Style::Go => out.extend(values.into_iter().map(|v| format!("{}={v}", f.names[0]))),
        Style::Gnu => {
            out.push(f.names[0].to_owned());
            out.extend(values);
        }
    }
}

#[derive(Default)]
struct Claude;

impl Grammar for Claude {
    const STYLE: Style = Style::Gnu;
    const BYPASS_MODE: &'static str = "bypassPermissions";
    const SUBCOMMANDS: &'static [&'static str] = &[
        "agents",
        "attach",
        "auth",
        "auto-mode",
        "config",
        "doctor",
        "gateway",
        "import",
        "install",
        "kill",
        "login",
        "logout",
        "logs",
        "mcp",
        "migrate-installer",
        "plugin",
        "plugins",
        "purge",
        "respawn",
        "rm",
        "setup-token",
        "stop",
        "ultrareview",
        "update",
        "upgrade",
    ];
    const FLAGS: &'static [Flag] = &[
        flag(&["--continue", "-c"], Takes::Nothing, Does::Continue),
        flag(&["--resume", "-r"], Takes::Maybe, Does::Resume),
        flag(&["--fork-session"], Takes::Nothing, Does::Fork),
        flag(&["--model"], Takes::One, Does::Model),
        flag(&["--effort"], Takes::One, Does::Effort),
        flag(&["--permission-mode"], Takes::One, Does::Mode),
        flag(
            &["--dangerously-skip-permissions"],
            Takes::Nothing,
            Does::Bypass,
        ),
        flag(&["--add-dir"], Takes::Many, Does::AddDir),
        flag(&["--verbose"], Takes::Nothing, Does::Ignore),
    ];
}

#[derive(Default)]
struct Codex;

impl Grammar for Codex {
    const STYLE: Style = Style::Gnu;
    const BYPASS_MODE: &'static str = "full-access";
    const SUBCOMMANDS: &'static [&'static str] = &[
        "agents",
        "exec",
        "e",
        "review",
        "login",
        "logout",
        "mcp",
        "mcp-server",
        "plugin",
        "app-server",
        "remote-control",
        "app",
        "completion",
        "update",
        "doctor",
        "sandbox",
        "debug",
        "apply",
        "cloud",
        "queue",
        "archive",
        "delete",
        "migrate-rollouts",
        "migrate-nfs-db",
        "unarchive",
        "exec-server",
        "features",
        "help",
        "resume",
        "fork",
    ];
    const FLAGS: &'static [Flag] = &[
        flag(&["--resume"], Takes::Maybe, Does::Resume),
        flag(&["--model", "-m"], Takes::One, Does::Model),
        flag(&["--effort"], Takes::One, Does::Effort),
        flag(&["--ask-for-approval", "-a"], Takes::One, Does::Mode),
        flag(
            &["--dangerously-bypass-approvals-and-sandbox", "--yolo"],
            Takes::Nothing,
            Does::Bypass,
        ),
        flag(&["--cd", "-C"], Takes::One, Does::Cwd),
        flag(&["--add-dir"], Takes::Many, Does::AddDir),
    ];
}

#[derive(Default)]
struct Copilot;

impl Grammar for Copilot {
    const STYLE: Style = Style::Gnu;
    const BYPASS_MODE: &'static str = "yolo";
    const SUBCOMMANDS: &'static [&'static str] = &["login", "logout", "help", "update", "version"];
    const FLAGS: &'static [Flag] = &[
        flag(&["--continue", "-c"], Takes::Nothing, Does::Continue),
        flag(&["--resume", "-r"], Takes::Maybe, Does::Resume),
        flag(&["--model"], Takes::One, Does::Model),
        flag(&["--effort"], Takes::One, Does::Effort),
        flag(&["--mode"], Takes::One, Does::Mode),
        flag(&["--interactive", "-i"], Takes::One, Does::Prompt),
        flag(&["--yolo", "--allow-all-tools"], Takes::Nothing, Does::Bypass),
        flag(&["--add-dir"], Takes::Many, Does::AddDir),
        flag(&["--cd", "-C"], Takes::One, Does::Cwd),
    ];
}

#[derive(Default)]
struct Agy;

impl Grammar for Agy {
    const STYLE: Style = Style::Go;
    const BYPASS_MODE: &'static str = "yolo";
    const SUBCOMMANDS: &'static [&'static str] = &["acp", "login", "logout", "help", "version"];
    const FLAGS: &'static [Flag] = &[
        flag(&["--continue", "-c"], Takes::Nothing, Does::Continue),
        flag(&["--resume", "-r"], Takes::Maybe, Does::Resume),
        flag(&["--model"], Takes::One, Does::Model),
        flag(&["--effort"], Takes::One, Does::Effort),
        flag(&["--mode"], Takes::One, Does::Mode),
        flag(&["--yolo"], Takes::Nothing, Does::Bypass),
        flag(&["--add-dir"], Takes::Many, Does::AddDir),
        flag(&["--cd", "-C"], Takes::One, Does::Cwd),
        flag(&["--sandbox"], Takes::Nothing, Does::Forward),
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| (*i).to_owned()).collect()
    }

    #[test]
    fn claude_interactive_flags_and_fallbacks() {
        let uuid = "12345678-1234-1234-1234-123456789abc";
        let spec = parse_typed(
            "claude",
            &s(&[
                "--resume",
                uuid,
                "--fork-session",
                "--model",
                "opus",
                "--effort",
                "high",
                "--permission-mode",
                "plan",
                "--add-dir",
                "a",
                "b",
                "--",
                "fix the bug",
            ]),
        )
        .unwrap();
        assert_eq!(
            spec.start,
            AcpStart::Resume {
                session_id: uuid.into()
            }
        );
        assert!(spec.fork);
        assert_eq!(spec.model.as_deref(), Some("opus"));
        assert_eq!(spec.effort.as_deref(), Some("high"));
        assert_eq!(spec.mode.as_deref(), Some("plan"));
        assert_eq!(spec.add_dirs, vec![PathBuf::from("a"), PathBuf::from("b")]);
        assert_eq!(spec.prompt.as_deref(), Some("fix the bug"));

        // Bypass outranks permission-mode.
        let bypass = parse_typed(
            "claude",
            &s(&["--dangerously-skip-permissions", "--permission-mode", "plan"]),
        )
        .unwrap();
        assert_eq!(bypass.mode.as_deref(), Some("bypassPermissions"));

        // Non-interactive, subcommands, unknown flags, conflicting start flags fall through.
        assert!(parse_typed("claude", &s(&["-p", "hi"])).is_none());
        assert!(parse_typed("claude", &s(&["--print", "hi"])).is_none());
        assert!(parse_typed("claude", &s(&["doctor"])).is_none());
        assert!(parse_typed("claude", &s(&["--unknown-flag"])).is_none());
        assert!(parse_typed("claude", &s(&["-c", "--resume"])).is_none());
        assert!(parse_typed("claude", &s(&["--fork-session"])).is_none());
        assert!(parse_typed("claude", &s(&["--model", "--", "hi"])).is_none());
        assert!(parse_typed("claude", &s(&["--add-dir", "--", "hi"])).is_none());
        let sep = parse_typed("claude", &s(&["--add-dir", "dir1", "--", "hi"])).unwrap();
        assert_eq!(sep.add_dirs, vec![PathBuf::from("dir1")]);
        assert_eq!(sep.prompt.as_deref(), Some("hi"));
    }

    #[test]
    fn codex_interactive_flags_and_fallbacks() {
        let spec = parse_typed(
            "codex",
            &s(&["-m", "o3", "-C", "/tmp/repo", "--yolo", "run tests"]),
        )
        .unwrap();
        assert_eq!(spec.start, AcpStart::New);
        assert_eq!(spec.model.as_deref(), Some("o3"));
        assert_eq!(spec.cwd, Some(PathBuf::from("/tmp/repo")));
        assert_eq!(spec.mode.as_deref(), Some("full-access"));
        assert_eq!(spec.prompt.as_deref(), Some("run tests"));

        // `-c` in Codex is `--config`, not `--continue`.
        assert!(parse_typed("codex", &s(&["-c", "model=o3"])).is_none());
        assert!(parse_typed("codex", &s(&["--config", "model=o3"])).is_none());
        // Explicit sandbox policies must fall through to native `codex`.
        assert!(parse_typed("codex", &s(&["--sandbox", "read-only"])).is_none());
        assert!(parse_typed("codex", &s(&["-s", "workspace-write"])).is_none());
        assert!(parse_typed("codex", &s(&["--sandbox", "read-only", "--yolo"])).is_none());

        for sub in [
            "exec",
            "review",
            "doctor",
            "update",
            "plugin",
            "agents",
            "archive",
            "delete",
            "unarchive",
            "queue",
            "app",
            "remote-control",
            "exec-server",
            "migrate-rollouts",
            "migrate-nfs-db",
        ] {
            assert!(
                parse_typed("codex", &s(&[sub])).is_none(),
                "expected codex subcommand {sub:?} to pass through"
            );
        }
        assert!(parse_typed("codex", &s(&["--json"])).is_none());
    }

    #[test]
    fn copilot_and_agy_flags_and_fallbacks() {
        let cp = parse_typed(
            "copilot",
            &s(&["--model=gpt-5", "--mode", "plan", "--add-dir", "src"]),
        )
        .unwrap();
        assert_eq!(cp.model.as_deref(), Some("gpt-5"));
        assert_eq!(cp.mode.as_deref(), Some("plan"));
        assert_eq!(cp.add_dirs, vec![PathBuf::from("src")]);
        assert!(parse_typed("copilot", &s(&["login"])).is_none());
        assert!(parse_typed("copilot", &s(&["-p", "x"])).is_none());
        assert!(parse_typed("copilot", &s(&["--prompt", "x"])).is_none());
        let cp_i = parse_typed("copilot", &s(&["-i", "explain"])).unwrap();
        assert_eq!(cp_i.prompt.as_deref(), Some("explain"));

        let agy = parse_typed(
            "agy",
            &s(&["-model=gemini-2.5", "-sandbox=true", "-C", "/work"]),
        )
        .unwrap();
        assert_eq!(agy.model.as_deref(), Some("gemini-2.5"));
        assert_eq!(agy.cwd, Some(PathBuf::from("/work")));
        assert_eq!(agy.forward_args, vec!["--sandbox"]);

        let agy_off = parse_typed("agy", &s(&["-sandbox=false"])).unwrap();
        assert_eq!(agy_off.forward_args, vec!["--sandbox=false"]);

        assert!(parse_typed("agy", &s(&["acp"])).is_none());
        assert!(parse_typed("agy", &s(&["-bogus"])).is_none());
        assert!(parse_typed("unknown", &s(&[])).is_none());
    }

    #[test]
    fn resolves_relative_cwd_and_filters_daemon_unsupported_options() {
        let base = Path::new("/Users/dev/project");
        let spec = parse_typed_in(
            "codex",
            &s(&["-C", "../other", "--add-dir", "shared"]),
            Some(base),
        )
        .unwrap();
        assert_eq!(spec.cwd, Some(PathBuf::from("/Users/dev/project/../other")));
        assert_eq!(spec.add_dirs, vec![PathBuf::from("/Users/dev/project/shared")]);

        assert!(parse_typed_for_daemon("claude", &s(&["-c"]), Some(base)).is_none());
        assert!(parse_typed_for_daemon("claude", &s(&["--model", "opus"]), Some(base)).is_none());
        assert!(parse_typed_for_daemon("claude", &s(&["--effort", "high"]), Some(base)).is_none());
        assert!(
            parse_typed_for_daemon("claude", &s(&["--permission-mode", "plan"]), Some(base))
                .is_none()
        );
        assert!(parse_typed_for_daemon("claude", &s(&["--add-dir", "src"]), Some(base)).is_none());
        assert!(parse_typed_for_daemon("agy", &s(&["-sandbox=false"]), Some(base)).is_none());

        let uuid = "12345678-1234-1234-1234-123456789abc";
        let supported = parse_typed_for_daemon(
            "claude",
            &s(&["--resume", uuid, "--fork-session", "--", "continue here"]),
            Some(base),
        )
        .unwrap();
        assert_eq!(supported.prompt.as_deref(), Some("continue here"));
        assert!(supported.fork);
    }
}
