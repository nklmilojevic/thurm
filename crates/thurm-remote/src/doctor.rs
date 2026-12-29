//! What a host needs for remote workspaces, checked in two ssh round trips (the install
//! plan, then the rest), with the fix for each problem (`thurm remote doctor`, Thurm ›
//! Remotes…).
//!
//! A fix is either done over Thurm's own ssh connection ([`fix`]), or needs you at a
//! terminal on the host (a sudo password, a browser sign-in): [`Check::terminal`] is the
//! script to run there with a tty ([`Ssh::interactive_argv`]).

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::install::{self, Plan};
use crate::ssh::{Ssh, SshError};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Ok,
    /// Works, but something is missing (agent status, an agent).
    Warn,
    /// Remote workspaces do not work (well) until it is fixed.
    Fail,
    /// Does not apply to this host.
    Skip,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Fix {
    /// Button title: "Install", "Enable lingering".
    pub label: String,
    /// Asked before running it (it stops programs, it runs an installer from the web).
    pub confirm: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Check {
    /// Stable id for [`fix`]: "thurm", "daemon", "linger", "path", "agent.claude",
    /// "login.claude", "hooks.claude".
    pub id: String,
    pub title: String,
    pub state: State,
    pub detail: String,
    /// What Thurm can do about it over ssh.
    pub fix: Option<Fix>,
    /// A script to run in a terminal on the host instead (or when `fix` fails).
    pub terminal: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub plan: Plan,
    pub checks: Vec<Check>,
}

impl Report {
    /// Nothing left that stops remote workspaces or agent status from working.
    pub fn healthy(&self) -> bool {
        self.checks.iter().all(|c| c.state != State::Fail)
    }

    pub fn check(&self, id: &str) -> Option<&Check> {
        self.checks.iter().find(|c| c.id == id)
    }
}

/// The agents whose hooks Thurm manages, with the installer Thurm may run for them.
struct Agent {
    kind: &'static str,
    name: &'static str,
    /// Official install script (piped to `bash`), for agents that publish one.
    installer: Option<&'static str>,
}

/// What lingering off costs: the daemon ends with the last session (the fix is `loginctl
/// enable-linger`).
pub const LINGER_OFF: &str =
    "the daemon's socket goes away when your last session on the host ends";

const AGENTS: &[Agent] = &[
    Agent {
        kind: "claude",
        name: "Claude Code",
        installer: Some("https://claude.ai/install.sh"),
    },
    Agent {
        kind: "codex",
        name: "Codex",
        installer: None,
    },
    Agent {
        kind: "pi",
        name: "Pi",
        installer: None,
    },
    Agent {
        kind: "agy",
        name: "Antigravity",
        installer: None,
    },
    Agent {
        kind: "opencode",
        name: "OpenCode",
        installer: None,
    },
];

/// The clipboard tools the shims are, for the scripts below: [`thurm_proto::CLIP_TOOLS`]
/// (a test keeps the two the same).
macro_rules! clip_tools {
    () => {
        "pbcopy pbpaste xclip xsel wl-copy wl-paste"
    };
}

/// `case` patterns for a link that leads to a Thurm install, current or older: `$C` (the
/// `thurm` on PATH as found), Thurm's own install, and Nix profiles and store paths. A link to
/// anything else, even a program named `thurm`, is another program's. Thurm's own link in
/// `~/.local/bin` (the Command-line tool fix) is one too: a shim linked when it was first on
/// PATH leads there.
macro_rules! thurm_link_patterns {
    () => {
        "\"$C\"|\"$TH/.local/share/thurm/bin/thurm\"|\"$TH/.local/bin/thurm\"|\"$HOME/.nix-profile/bin/thurm\"|\"$TH/.nix-profile/bin/thurm\"|/nix/store/*/bin/thurm|/nix/var/nix/profiles/*/bin/thurm|/run/current-system/sw/bin/thurm|/etc/profiles/per-user/*/bin/thurm"
    };
}

/// Everything besides the install plan: PATH link, agents, sign-in, hooks and the skill. Agents are also
/// looked up through the login shell (npm and bun install into places a plain ssh command
/// does not have on PATH), except under `THURM_BASE_PATH` (the loopback tests).
const PROBE: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; ",
    "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
    "echo \"user=$(id -un)\"; ",
    "[ -d \"$TH/.local/bin\" ] && echo localbin=1; ",
    "L=\"$TH/.local/bin/thurm\"; { [ -L \"$L\" ] || [ -x \"$L\" ]; } && echo link=1; ",
    "command -v curl >/dev/null 2>&1 && echo curl=1; ",
    "for a in claude codex pi agy opencode; do p=\"$(command -v \"$a\" 2>/dev/null)\"; ",
    "if [ -z \"$p\" ] && [ -z \"$THURM_BASE_PATH\" ]; then p=\"$(\"${SHELL:-sh}\" -lc \"command -v $a\" </dev/null 2>/dev/null | grep ^/ | tail -n 1)\"; fi; ",
    "echo \"agent_$a=$p\"; done; ",
    "{ [ -f \"${CLAUDE_CONFIG_DIR:-$TH/.claude}/.credentials.json\" ] || [ -n \"$ANTHROPIC_API_KEY\" ]; } && echo claude_login=1; ",
    "command -v thurm >/dev/null 2>&1 && echo \"hooks=$(HOME=\"$TH\" thurm hooks status --json 2>/dev/null | head -n 1)\"; ",
    "command -v thurm >/dev/null 2>&1 && echo \"skill=$(HOME=\"$TH\" thurm skill status --json 2>/dev/null | head -n 1)\"; ",
    // No thurm found: C names none, so an empty link text (a file, not a link) matches no
    // pattern and counts as another program's.
    "C=\"$(command -v thurm 2>/dev/null)\"; B=; [ -n \"$C\" ] && B=\"$(readlink -f \"$C\" 2>/dev/null)\"; C=\"${C:-/ no thurm}\"; S=\"$TH/.local/share/thurm/shims\"; n=0; o=; z=0; zo=0; si=0; ",
    "if [ -L \"$S\" ] || { [ -e \"$S\" ] && [ ! -d \"$S\" ]; }; then si=1; else ",
    "for t in ",
    clip_tools!(),
    "; do L=\"$S/$t\"; ",
    "if [ -L \"$L\" ] && [ -n \"$B\" ] && [ \"$(readlink -f \"$L\" 2>/dev/null)\" = \"$B\" ]; then n=$((n+1)); ",
    "elif [ -e \"$L\" ] || [ -L \"$L\" ]; then case \"$(readlink \"$L\" 2>/dev/null)\" in ",
    thurm_link_patterns!(),
    ") ;; *) o=\"$o $t\";; esac; fi; done; ",
    "L=\"$S/zed\"; ",
    "if [ -L \"$L\" ] && { { [ -n \"$B\" ] && [ \"$(readlink -f \"$L\" 2>/dev/null)\" = \"$B\" ]; } || { [ -x \"$C\" ] && [ \"$L\" -ef \"$C\" ]; }; }; then z=1; ",
    "elif [ -e \"$L\" ] || [ -L \"$L\" ]; then case \"$(readlink \"$L\" 2>/dev/null)\" in ",
    thurm_link_patterns!(),
    ") ;; *) zo=1;; esac; fi; fi; ",
    "echo \"shims=$n\"; echo \"shims_other=${o# }\"; echo \"shims_invalid=$si\"; echo \"zed_shim=$z\"; [ \"$zo\" = 1 ] && echo \"zed_shim_other=1\"; ",
    "true"
);

#[derive(Default, Debug, PartialEq)]
struct Probe {
    user: String,
    local_bin: bool,
    link: bool,
    curl: bool,
    /// Agent kind → its path there.
    agents: Vec<(String, String)>,
    claude_login: bool,
    /// `thurm hooks status --json` there.
    hooks: Vec<Value>,
    /// `thurm skill status --json` there (empty from a Thurm without `thurm skill`).
    skill: Vec<Value>,
    /// How many of the clipboard tools in `~/.local/share/thurm/shims` lead to this `thurm`.
    shims: usize,
    /// The ones there that are something else: a file, or a link to another program.
    shims_other: Vec<String>,
    /// Whether `~/.local/share/thurm/shims` exists as a symlink or non-directory.
    shims_invalid: bool,
    /// Whether `~/.local/share/thurm/shims/zed` leads to this `thurm`.
    zed_shim: bool,
    /// Whether `~/.local/share/thurm/shims/zed` is another program or regular file.
    zed_shim_other: bool,
}

fn parse(out: &str) -> Probe {
    let mut p = Probe::default();
    for line in out.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k {
            "user" => p.user = v.to_owned(),
            "localbin" => p.local_bin = true,
            "link" => p.link = true,
            "curl" => p.curl = true,
            "claude_login" => p.claude_login = true,
            "shims" => p.shims = v.parse().unwrap_or(0),
            "shims_other" => p.shims_other = v.split_whitespace().map(str::to_owned).collect(),
            "shims_invalid" => p.shims_invalid = v == "1",
            "zed_shim" => p.zed_shim = v == "1",
            "zed_shim_other" => p.zed_shim_other = v == "1",
            "hooks" => {
                p.hooks = serde_json::from_str::<Vec<Value>>(v).unwrap_or_default();
            }
            "skill" => {
                p.skill = serde_json::from_str::<Vec<Value>>(v).unwrap_or_default();
            }
            _ => {
                if let Some(kind) = k.strip_prefix("agent_")
                    && !v.is_empty()
                {
                    p.agents.push((kind.to_owned(), v.to_owned()));
                }
            }
        }
    }
    p
}

/// Checks the host. `name` is the `[[remote]]` name, for messages.
pub fn run(
    ssh: &Ssh,
    name: &str,
    socket: Option<&str>,
    local_bins: Option<&Path>,
    wireguard: bool,
) -> Result<Report, SshError> {
    let agent_check = ssh_agent_check(&ssh.ssh_agent);
    if agent_check.state == State::Fail {
        return Ok(Report {
            plan: Plan::default(),
            checks: vec![agent_check],
        });
    }
    let plan = install::plan(ssh, socket, local_bins)?;
    let probe = parse(&ssh.run(PROBE, &[], None, Duration::from_secs(60))?);
    let mut checks = checks(name, &plan, &probe, wireguard);
    // Right after the daemon: the rest is moot while the app cannot connect.
    let at = checks
        .iter()
        .position(|c| c.id == "daemon")
        .map_or(0, |i| i + 1);
    checks.insert(at, tunnel_check(ssh, &plan, socket));
    checks.insert(at + 1, agent_check);
    Ok(Report { checks, plan })
}

/// Reports the configured SSH agent and resolved socket path/status.
pub fn ssh_agent_check(cfg: &crate::SshAgentConfig) -> Check {
    let label = cfg.agent.label();
    match thurm_config::resolve_ssh_agent(cfg.agent, &cfg.custom_socket) {
        Ok(path) => check(
            "ssh_agent",
            "SSH agent",
            State::Ok,
            format!("{label} ({})", path.display()),
        ),
        Err(thurm_config::SshAgentError::NotConfigured(_))
            if cfg.agent == thurm_config::SshAgent::System =>
        {
            check(
                "ssh_agent",
                "SSH agent",
                State::Ok,
                "system (using ~/.ssh/config / ssh defaults)",
            )
        }
        Err(e) => check(
            "ssh_agent",
            "SSH agent",
            if cfg.agent == thurm_config::SshAgent::System {
                State::Warn
            } else {
                State::Fail
            },
            format!("{label}: {e}"),
        ),
    }
}

/// Opens the forward the app's tunnel uses and pings the daemon through it. Some ssh servers
/// accept a Unix-socket forward and close it at once (OrbStack's built-in one), or connect as
/// root (Tailscale SSH), which older daemons refuse: everything else checks out, and the app
/// still never connects. Starts the daemon when it is not running, as connecting would.
fn tunnel_check(ssh: &Ssh, plan: &Plan, socket: Option<&str>) -> Check {
    let mut c = check(
        "tunnel",
        "Tunnel",
        State::Ok,
        "forwards the daemon's socket",
    );
    let remote = socket
        .map(str::to_owned)
        .or_else(|| plan.host.info.as_ref().map(|i| i.socket.clone()));
    let (true, Some(remote)) = (plan.host.thurm.is_some(), remote) else {
        c.state = State::Skip;
        c.detail = "needs Thurm".into();
        return c;
    };
    if !plan.daemon.as_ref().is_some_and(|d| d.running)
        && let Err(e) = crate::start_daemon(ssh, &remote)
    {
        c.state = State::Fail;
        c.detail = format!("the daemon does not start: {e}");
        return c;
    }
    match try_forward(ssh, &remote) {
        Ok(()) => {}
        Err(Forward::Failed(e)) => {
            c.state = State::Fail;
            c.detail = e;
        }
        Err(Forward::NoAnswer(e)) => {
            c.state = State::Fail;
            // Only when the daemon answers on the host is the forward itself to blame.
            c.detail = if daemon_answers(ssh, &remote) {
                format!(
                    "the daemon answers on the host but not through the forward ({e}): the host's \
                     ssh server cannot forward Unix sockets (OrbStack's built-in one cannot; \
                     connect to the host's OpenSSH instead), or opens them as root (Tailscale \
                     SSH), which a daemon that only accepts your own user refuses (upgrade it)"
                )
            } else {
                format!("the daemon does not answer on {remote} ({e})")
            };
        }
    }
    c
}

/// `thurm daemon status` on the host, for the daemon on `socket`.
const DAEMON_STATUS: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; ",
    "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
    "THURM_SOCKET=\"$1\" thurm daemon status --json 2>/dev/null | head -n 1"
);

fn daemon_answers(ssh: &Ssh, socket: &str) -> bool {
    ssh.run(DAEMON_STATUS, &[socket], None, Duration::from_secs(30))
        .ok()
        .and_then(|out| serde_json::from_str::<Value>(out.trim()).ok())
        .and_then(|v| v.get("running").and_then(Value::as_bool))
        .unwrap_or(false)
}

enum Forward {
    /// ssh would not set the forward up.
    Failed(String),
    /// The forward is there, the daemon does not answer through it.
    NoAnswer(String),
}

fn try_forward(ssh: &Ssh, remote: &str) -> Result<(), Forward> {
    use std::process::Stdio;
    let local = thurm_config::remote_dir().join(format!("doctor-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&local);
    let mut child = ssh
        .try_tunnel_command(&local, remote)
        .map_err(Forward::Failed)?
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Forward::Failed(format!("cannot run ssh: {e}")))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let result = loop {
        if let Ok(Some(_)) = child.try_wait() {
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut e, &mut err);
            }
            let last = last_line(&err).unwrap_or("ssh exited").to_owned();
            break Err(Forward::Failed(format!(
                "ssh could not forward the daemon's socket: {last}"
            )));
        }
        if local.exists() {
            break match crate::tunnel::ping(&local, Duration::from_secs(5)) {
                Ok(_) | Err(crate::tunnel::PingError::Protocol(_)) => Ok(()),
                Err(crate::tunnel::PingError::Unreachable(e)) => Err(Forward::NoAnswer(e)),
            };
        }
        if std::time::Instant::now() > deadline {
            break Err(Forward::Failed("timed out opening the forward".into()));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&local);
    result
}

fn check(id: &str, title: &str, state: State, detail: impl Into<String>) -> Check {
    Check {
        id: id.to_owned(),
        title: title.to_owned(),
        state,
        detail: detail.into(),
        fix: None,
        terminal: None,
    }
}

fn offer(label: &str) -> Option<Fix> {
    Some(Fix {
        label: label.to_owned(),
        confirm: None,
    })
}

fn checks(name: &str, plan: &Plan, probe: &Probe, wireguard: bool) -> Vec<Check> {
    let host = &plan.host;
    let mut out = Vec::new();

    // Thurm itself.
    let mut c = check("thurm", "Thurm", State::Ok, "");
    if plan.installed {
        c.detail = format!("{} is installed", thurm_proto::BUILD);
    } else {
        c.state = State::Fail;
        c.detail = match &host.info {
            Some(i) => format!(
                "{name} has {}; this Mac runs {}",
                i.build,
                thurm_proto::BUILD
            ),
            None if host.thurm.is_some() => format!("{name} has an older Thurm"),
            None => "not installed".into(),
        };
        match plan.methods.first() {
            Some(m) => {
                c.fix = offer("Install");
                c.detail.push_str(&format!(" ({})", m.label()));
            }
            None => {
                if let Some(p) = &plan.problem {
                    c.detail.push_str(&format!(": {p}"));
                }
            }
        }
    }
    out.push(c);
    // The checks below need a `thurm` there, of any build.
    let thurm_there = host.thurm.is_some();

    // Its daemon.
    let mut c = check("daemon", "Daemon", State::Ok, "starts when Thurm connects");
    match &plan.daemon {
        _ if !thurm_there => {
            c.state = State::Skip;
            c.detail = "needs Thurm".into();
        }
        Some(d) if d.running => {
            let ours = d
                .build
                .as_deref()
                .is_some_and(|b| install::same_build(thurm_proto::BUILD, b));
            if ours {
                c.detail = "running".into();
            } else if !plan.installed {
                // Installing Thurm replaces it (see `fix("thurm")`).
                c.state = State::Warn;
                c.detail = format!(
                    "runs {}; replaced when this build is installed",
                    d.build.as_deref().unwrap_or("another build")
                );
            } else {
                c.state = State::Fail;
                c.detail = format!(
                    "runs {} (this Mac: {})",
                    d.build.as_deref().unwrap_or("another build"),
                    thurm_proto::BUILD
                );
                c.fix = Some(Fix {
                    label: if d.hot_upgrade {
                        "Upgrade".into()
                    } else {
                        "Restart".into()
                    },
                    confirm: (!d.hot_upgrade).then(|| {
                        format!(
                            "The daemon on {name} is too old to be replaced in place: restarting it \
                             stops the programs running in its panes."
                        )
                    }),
                });
            }
        }
        _ => {}
    }
    out.push(c);

    // Lingering (systemd): without it logind removes the daemon's socket at logout.
    let valid_user = valid_username(&probe.user).then_some(probe.user.as_str());
    let linger_user = valid_user.unwrap_or("$(id -un)");
    let display_user = valid_user.unwrap_or("your user");
    let mut c = check("linger", "Lingering", State::Ok, "on");
    match host.linger.as_deref() {
        None => {
            c.state = State::Skip;
            c.detail = "no systemd-logind".into();
        }
        Some("yes") => {}
        Some(_) => {
            c.state = State::Fail;
            c.detail = format!("off: {LINGER_OFF}");
            c.fix = offer("Enable");
            c.terminal = Some(format!("sudo loginctl enable-linger -- \"{linger_user}\""));
        }
    }
    out.push(c);
    if host.kill_user_processes == Some(true) {
        // Lingering keeps the user manager, not what a session started: the daemon still
        // ends with the last ssh session.
        let mut k = check("kill_user_processes", "Session cleanup", State::Fail, "");
        // No command offered: KillExcludeUsers is a list, and adding a line would replace the
        // exclusions already there.
        k.detail = format!(
            "logind kills your processes when your last session ends (KillUserProcesses=yes): \
             the daemon and its shells with them. Have {display_user} added to KillExcludeUsers in \
             /etc/systemd/logind.conf, keeping the users listed there"
        );
        out.push(k);
    }

    // `thurm` on PATH in plain ssh sessions (`ssh host thurm …`).
    let own_install = host
        .thurm
        .as_deref()
        .is_some_and(|p| p.contains(crate::ssh::REMOTE_BIN_DIR));
    let mut c = check("path", "Command-line tool", State::Ok, "~/.local/bin/thurm");
    if !thurm_there || !own_install {
        c.state = State::Skip;
        c.detail = if thurm_there {
            "installed by the host's package manager".into()
        } else {
            "needs Thurm".into()
        };
    } else if !probe.link {
        c.state = State::Warn;
        c.detail = if probe.local_bin {
            "not linked into ~/.local/bin".into()
        } else {
            "no ~/.local/bin: `thurm` is not on PATH there".into()
        };
        c.fix = offer("Link");
    }
    out.push(c);

    // Agents, their sign-in and their hooks.
    for agent in AGENTS {
        let path = probe
            .agents
            .iter()
            .find(|(k, _)| k == agent.kind)
            .map(|(_, p)| p.clone());
        let mut c = check(&format!("agent.{}", agent.kind), agent.name, State::Ok, "");
        match &path {
            Some(p) => c.detail = p.clone(),
            None => {
                c.detail = "not installed".into();
                c.state = State::Skip;
                if let Some(url) = agent.installer {
                    c.state = State::Warn;
                    let script = format!("curl -fsSL {url} | bash");
                    if probe.curl {
                        c.fix = Some(Fix {
                            label: "Install".into(),
                            confirm: Some(format!("Run {url} on {name}?")),
                        });
                    } else {
                        c.detail = "not installed (and no curl to install it)".into();
                    }
                    c.terminal = Some(script);
                }
            }
        }
        let found = path.is_some();
        out.push(c);
        if !found {
            continue;
        }

        if agent.kind == "claude" {
            let mut c = check(
                "login.claude",
                "Claude Code sign-in",
                State::Ok,
                "signed in",
            );
            if host.os == "Darwin" {
                c.state = State::Skip;
                c.detail = "kept in the host's keychain".into();
            } else if !probe.claude_login {
                c.state = State::Warn;
                c.detail = "not signed in: run it once there and sign in".into();
                c.terminal = Some(sign_in_script(path.as_deref().unwrap_or("claude")));
            }
            out.push(c);
        }

        let status = probe
            .hooks
            .iter()
            .find(|h| h.get("agent").and_then(Value::as_str) == Some(agent.kind));
        let count = |k: &str| status.and_then(|h| h.get(k)).and_then(Value::as_u64);
        let mut c = check(
            &format!("hooks.{}", agent.kind),
            &format!("{} hooks", agent.name),
            State::Ok,
            "installed",
        );
        match (count("installed"), count("total")) {
            _ if !thurm_there => {
                c.state = State::Skip;
                c.detail = "needs Thurm".into();
            }
            (Some(n), Some(t)) if n == t => {}
            (n, t) => {
                c.state = State::Fail;
                c.detail = match (n, t) {
                    (Some(0), _) | (None, _) => {
                        "not installed: agent status (Working, Needs input) is guessed".into()
                    }
                    (Some(n), Some(t)) => format!("{n} of {t} installed"),
                    _ => "unknown".into(),
                };
                c.fix = offer("Install");
            }
        }
        out.push(c);
    }

    // The skill that teaches agents to drive Thurm there: for the agents found above, or ones
    // `thurm skill status` found.
    let skill_target = probe
        .skill
        .iter()
        .any(|s| s.get("present").and_then(Value::as_bool) == Some(true));
    if !probe.agents.is_empty() || skill_target {
        let field = |s: &Value, k: &str| s.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let missing: Vec<String> = probe
            .skill
            .iter()
            .filter(|s| s.get("present").and_then(Value::as_bool) == Some(true))
            .filter(|s| !matches!(field(s, "state").as_str(), "current" | "other"))
            .map(|s| field(s, "name"))
            .collect();
        let mut c = check("skill", "Agent skill", State::Ok, "installed");
        if !thurm_there {
            c.state = State::Skip;
            c.detail = "needs Thurm".into();
        } else if probe.skill.is_empty() {
            c.state = State::Skip;
            c.detail = "needs a newer Thurm".into();
        } else if !missing.is_empty() {
            c.state = State::Warn;
            c.detail = format!(
                "not installed for {}: agents there don't know the thurm CLI",
                missing.join("; ")
            );
            c.fix = offer("Install");
        }
        out.push(c);
    }

    // Clipboard tools in panes there (opt-in): pbcopy, xclip and the rest reach this Mac's
    // clipboard on a host without a display (see the daemon's `clip_shims`).
    let tools = thurm_proto::CLIP_TOOLS.join(", ");
    let mut c = check(
        "clipboard",
        "Clipboard tools",
        State::Ok,
        format!("{tools} reach this Mac's clipboard"),
    );
    if !thurm_there {
        c.state = State::Skip;
        c.detail = "needs Thurm".into();
    } else if !matches!(host.os.as_str(), "Linux" | "Darwin") {
        c.state = State::Skip;
        c.detail = "not supported on this host".into();
    } else if !plan.installed {
        // An older `thurm` does not act as the tools it would be linked as.
        c.state = State::Skip;
        c.detail = "needs this build of Thurm".into();
    } else if let Some(build) = plan
        .daemon
        .as_ref()
        .filter(|d| d.running)
        .map(|d| d.build.as_deref().unwrap_or("another build"))
        .filter(|b| !install::same_build(thurm_proto::BUILD, b))
    {
        // An older daemon starts panes without the tools on PATH, installed or not.
        c.state = State::Skip;
        c.detail = format!("the daemon there runs {build}: upgrade it first (Daemon above)");
    } else if probe.shims_invalid {
        c.state = State::Warn;
        c.detail = format!(
            "~/{} is not a directory; remove it to install the clipboard tools",
            thurm_proto::CLIP_SHIMS_DIR
        );
    } else if !probe.shims_other.is_empty() {
        // Not Thurm's to replace: the fix would refuse too.
        c.state = State::Warn;
        c.detail = format!(
            "{} in ~/{} are other programs; remove them to install the clipboard tools",
            probe.shims_other.join(", "),
            thurm_proto::CLIP_SHIMS_DIR
        );
    } else if probe.shims < thurm_proto::CLIP_TOOLS.len() {
        c.state = State::Warn;
        c.detail = format!("not installed: {tools} in panes there do not reach this Mac");
        c.fix = Some(Fix {
            label: "Install".into(),
            confirm: Some(format!(
                "Programs in new panes on {name} will copy to and paste from this Mac's \
                 clipboard through {tools}, as the clipboard settings for {name} allow: in \
                 bash, zsh and fish with Thurm's shell integration, and in panes that run a \
                 command."
            )),
        });
    }
    out.push(c);

    // Zed CLI shim in panes there (opt-in): `zed PATH` opens remote folders and files in this Mac's Zed.
    let mut c = check(
        "zed",
        "Zed CLI shim",
        State::Ok,
        "zed opens folders and files in this Mac's Zed in headless panes (without DISPLAY or \
         WAYLAND_DISPLAY), in bash, zsh and fish with Thurm's shell integration, and in panes \
         that run a command",
    );
    if wireguard {
        c.state = State::Skip;
        c.detail =
            "not supported on WireGuard remotes (Zed's ssh cannot use Thurm's built-in WireGuard tunnel)"
                .into();
    } else if !thurm_there {
        c.state = State::Skip;
        c.detail = "needs Thurm".into();
    } else if !matches!(host.os.as_str(), "Linux" | "Darwin") {
        c.state = State::Skip;
        c.detail = "not supported on this host".into();
    } else if !plan.installed {
        c.state = State::Skip;
        c.detail = "needs this build of Thurm".into();
    } else if let Some(build) = plan
        .daemon
        .as_ref()
        .filter(|d| d.running)
        .map(|d| d.build.as_deref().unwrap_or("another build"))
        .filter(|b| !install::same_build(thurm_proto::BUILD, b))
    {
        c.state = State::Skip;
        c.detail = format!("the daemon there runs {build}: upgrade it first (Daemon above)");
    } else if probe.shims_invalid {
        c.state = State::Warn;
        c.detail = format!(
            "~/{} is not a directory; remove it to install the Zed shim",
            thurm_proto::CLIP_SHIMS_DIR
        );
    } else if probe.zed_shim_other {
        c.state = State::Warn;
        c.detail = format!(
            "{} in ~/{} is another program; remove it to install the Zed shim",
            thurm_proto::ZED_TOOL,
            thurm_proto::CLIP_SHIMS_DIR
        );
    } else if !probe.zed_shim {
        c.state = State::Warn;
        c.detail = "not installed: `zed PATH` in panes there does not open in this Mac's Zed".into();
        c.fix = Some(Fix {
            label: "Install".into(),
            confirm: Some(format!(
                "`zed PATH` in new headless panes on {name} (without DISPLAY or WAYLAND_DISPLAY) \
                 will open remote folders and files in this Mac's Zed over SSH: in bash, zsh and \
                 fish with Thurm's shell integration, and in panes that run a command."
            )),
        });
    }
    out.push(c);
    out
}

#[derive(Debug)]
pub enum FixError {
    Ssh(SshError),
    Failed(String),
    /// A check with no fix Thurm can run (or none needed).
    NoFix(String),
}

impl std::fmt::Display for FixError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FixError::Ssh(e) => write!(f, "{e}"),
            FixError::Failed(e) | FixError::NoFix(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for FixError {}

impl From<SshError> for FixError {
    fn from(e: SshError) -> Self {
        FixError::Ssh(e)
    }
}

impl From<install::InstallError> for FixError {
    fn from(e: install::InstallError) -> Self {
        FixError::Failed(e.to_string())
    }
}

const LINK: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; ",
    "B=\"$TH/.local/share/thurm/bin/thurm\"; L=\"$TH/.local/bin/thurm\"; ",
    "[ -x \"$B\" ] || { echo \"Thurm is not installed\" >&2; exit 3; }; ",
    "[ ! -e \"$L\" ] || [ -L \"$L\" ] || { echo \"$L is another file\" >&2; exit 3; }; ",
    "mkdir -p \"$TH/.local/bin\" && ln -sfn \"$B\" \"$L\""
);

/// Links the clipboard tools to `thurm` in the shims directory. Replaces only links to a Thurm
/// install (`thurm_link_patterns`); anything else there is refused before a link changes.
const SHIMS: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; ",
    "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
    "B=\"$(command -v thurm)\" || { echo \"Thurm is not installed\" >&2; exit 3; }; C=\"$B\"; ",
    "R=\"$(readlink -f \"$B\")\"; S=\"$TH/.local/share/thurm/shims\"; ",
    "if [ -L \"$S\" ] || { [ -e \"$S\" ] && [ ! -d \"$S\" ]; }; then echo \"$S is not a directory; remove it to install the clipboard tools\" >&2; exit 3; fi; ",
    "for t in ",
    clip_tools!(),
    "; do ",
    // A link that leads to this thurm, as the probe counts it (a relative one too), is ours.
    "if [ -L \"$S/$t\" ] && [ -n \"$R\" ] && [ \"$(readlink -f \"$S/$t\" 2>/dev/null)\" = \"$R\" ]; then :; ",
    "elif [ -e \"$S/$t\" ] || [ -L \"$S/$t\" ]; then case \"$(readlink \"$S/$t\" 2>/dev/null)\" in ",
    thurm_link_patterns!(),
    ") ;; *) echo \"$S/$t is another program; remove it to install the clipboard tools\" >&2; exit 3;; esac; fi; done; ",
    "mkdir -p \"$S\" || exit 1; ",
    "for t in ",
    clip_tools!(),
    "; do ln -sfn \"$B\" \"$S/$t\" || exit 1; done"
);

/// Links `zed` to `thurm` in the shims directory. Replaces only links to a Thurm install
/// (`thurm_link_patterns`); anything else there is refused before any link changes.
const ZED_SHIM: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; ",
    "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
    "B=\"$(command -v thurm)\" || { echo \"Thurm is not installed\" >&2; exit 3; }; C=\"$B\"; ",
    "R=\"$(readlink -f \"$B\" 2>/dev/null)\"; S=\"$TH/.local/share/thurm/shims\"; L=\"$S/zed\"; ",
    "if [ -L \"$S\" ] || { [ -e \"$S\" ] && [ ! -d \"$S\" ]; }; then echo \"$S is not a directory; remove it to install the Zed shim\" >&2; exit 3; fi; ",
    "if [ -L \"$L\" ] && { { [ -n \"$R\" ] && [ \"$(readlink -f \"$L\" 2>/dev/null)\" = \"$R\" ]; } || [ \"$L\" -ef \"$B\" ]; }; then :; ",
    "elif [ -e \"$L\" ] || [ -L \"$L\" ]; then case \"$(readlink \"$L\" 2>/dev/null)\" in ",
    thurm_link_patterns!(),
    ") ;; *) echo \"$L is another program; remove it to install the Zed shim\" >&2; exit 3;; esac; fi; ",
    "mkdir -p \"$S\" || exit 1; ",
    "ln -sfn \"$B\" \"$L\" || exit 1"
);

/// Without a password prompt: logind lets you linger yourself on most distributions, else
/// sudo when it needs none.
const LINGER: &str = concat!(
    "U=\"$(id -un)\"; ",
    "loginctl enable-linger \"$U\" 2>/dev/null || sudo -n loginctl enable-linger \"$U\" 2>/dev/null; ",
    "[ \"$(loginctl show-user \"$U\" -p Linger --value 2>/dev/null)\" = yes ] || ",
    "{ echo \"enabling lingering needs your password there\" >&2; exit 3; }"
);

const HOOKS: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; ",
    "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
    "HOME=\"$TH\" thurm hooks install --agent \"$1\""
);

const SKILL: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; ",
    "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
    "HOME=\"$TH\" thurm skill setup"
);

/// Downloaded first, so a failed download fails the fix (`curl | bash` would report the
/// status of a `bash` that read nothing).
const AGENT_INSTALL: &str = concat!(
    "T=\"$(mktemp)\" || exit 1; ",
    "if curl -fsSL \"$1\" -o \"$T\"; then bash \"$T\"; S=$?; else S=$?; fi; ",
    "rm -f \"$T\"; exit $S"
);

/// Runs the fix for check `id` over ssh and returns what it printed. `allow_restart`
/// confirms restarting a daemon too old to be replaced in place.
pub fn fix(
    ssh: &Ssh,
    socket: Option<&str>,
    local_bins: Option<&Path>,
    id: &str,
    allow_restart: bool,
) -> Result<String, FixError> {
    match id {
        "thurm" => {
            let plan = install::plan(ssh, socket, local_bins)?;
            if plan.installed {
                return Ok("Thurm is installed already".into());
            }
            let method = *plan.methods.first().ok_or_else(|| {
                FixError::NoFix(
                    plan.problem
                        .clone()
                        .unwrap_or_else(|| "no way to install Thurm there".into()),
                )
            })?;
            let info = install::install(ssh, &plan.host, method, local_bins)?;
            let mut msg = format!("installed Thurm {}", info.build);
            // A daemon of another build answers nobody now: replace it too when that keeps
            // its panes.
            let plan = install::plan(ssh, socket, local_bins)?;
            if let Some(d) = plan.daemon.as_ref().filter(|d| d.running && d.hot_upgrade) {
                let out = install::upgrade_daemon(ssh, socket, Some(d), false)
                    .map_err(|e| FixError::Failed(e.to_string()))?;
                msg.push_str(&format!("; {out}"));
            }
            Ok(msg)
        }
        "daemon" => {
            let plan = install::plan(ssh, socket, local_bins)?;
            install::upgrade_daemon(ssh, socket, plan.daemon.as_ref(), allow_restart)
                .map_err(|e| FixError::Failed(e.to_string()))
        }
        "linger" => ssh
            .run(LINGER, &[], None, Duration::from_secs(30))
            .map(|_| "lingering is on".into())
            .map_err(|e| match e {
                SshError::Remote { stderr, .. } => FixError::Failed(stderr.trim().to_owned()),
                e => FixError::Ssh(e),
            }),
        "path" => {
            ssh.run(LINK, &[], None, Duration::from_secs(30))?;
            Ok("linked ~/.local/bin/thurm".into())
        }
        "skill" => {
            let out = ssh.run(SKILL, &[], None, Duration::from_secs(30))?;
            Ok(out.trim().to_owned())
        }
        "clipboard" => ssh
            .run(SHIMS, &[], None, Duration::from_secs(30))
            .map(|_| "linked; new panes there have them".into())
            .map_err(|e| match e {
                SshError::Remote { stderr, .. } => FixError::Failed(stderr.trim().to_owned()),
                e => FixError::Ssh(e),
            }),
        "zed" => ssh
            .run(ZED_SHIM, &[], None, Duration::from_secs(30))
            .map(|_| "linked; new panes there have zed".into())
            .map_err(|e| match e {
                SshError::Remote { stderr, .. } => FixError::Failed(stderr.trim().to_owned()),
                e => FixError::Ssh(e),
            }),
        _ => {
            if let Some(kind) = id.strip_prefix("hooks.") {
                let agent = AGENTS
                    .iter()
                    .find(|a| a.kind == kind)
                    .ok_or_else(|| FixError::NoFix(format!("unknown agent {kind:?}")))?;
                let out = ssh.run(HOOKS, &[agent.kind], None, Duration::from_secs(60))?;
                return Ok(out.trim().to_owned());
            }
            if let Some(kind) = id.strip_prefix("agent.") {
                let url = AGENTS
                    .iter()
                    .find(|a| a.kind == kind)
                    .and_then(|a| a.installer)
                    .ok_or_else(|| FixError::NoFix(format!("Thurm cannot install {kind}")))?;
                let out = ssh.run(AGENT_INSTALL, &[url], None, Duration::from_secs(600))?;
                return Ok(last_line(&out).unwrap_or("installed").to_owned());
            }
            Err(FixError::NoFix(format!("no fix for {id:?}")))
        }
    }
}

/// Strictly validates POSIX usernames (`^[a-zA-Z0-9._][a-zA-Z0-9._-]*$`, `<= 256` bytes)
/// before interpolating into shell commands or user-facing sudo instructions.
fn valid_username(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 256
        && !u.starts_with('-')
        && u.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `exec` of the agent at `path` there. A path with characters a double-quoted word would
/// expand (or that [`crate::ssh::quote`] refuses) is looked up on PATH instead.
fn sign_in_script(path: &str) -> String {
    let plain = !path.is_empty()
        && path
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || " /._+-@".contains(ch));
    if plain {
        format!("exec \"{path}\"")
    } else {
        concat!(
            "TH=\"${THURM_HOME:-$HOME}\"; ",
            "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
            "exec claude"
        )
        .to_owned()
    }
}

/// The last line with text: an installer's closing message (ANSI colors and all).
fn last_line(out: &str) -> Option<&str> {
    out.lines().map(str::trim).rfind(|l| !l.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostInfo;
    use crate::install::{DaemonState, Method};
    use crate::ssh::{PRELUDE, REMOTE_PATH};

    fn plan(installed: bool) -> Plan {
        Plan {
            host: HostInfo {
                os: "Linux".into(),
                arch: "aarch64".into(),
                home: "/home/me".into(),
                thurm: installed.then(|| "/home/me/.local/share/thurm/bin/thurm".into()),
                linger: Some("no".into()),
                ..Default::default()
            },
            methods: vec![Method::Download],
            problem: None,
            installed,
            daemon: installed.then_some(DaemonState {
                running: true,
                protocol: Some(thurm_proto::PROTOCOL_VERSION),
                build: Some(thurm_proto::BUILD.into()),
                hot_upgrade: true,
            }),
        }
    }

    fn state(r: &[Check], id: &str) -> State {
        r.iter().find(|c| c.id == id).map(|c| c.state).unwrap()
    }

    #[test]
    fn a_fresh_host_needs_everything() {
        let p = parse("user=me\ncurl=1\nagent_claude=\nagent_codex=\n");
        let c = checks("pi", &plan(false), &p, false);
        assert_eq!(state(&c, "thurm"), State::Fail);
        assert!(c[0].fix.is_some());
        assert_eq!(state(&c, "daemon"), State::Skip);
        assert_eq!(state(&c, "linger"), State::Fail);
        let linger = c.iter().find(|c| c.id == "linger").unwrap();
        assert_eq!(
            linger.terminal.as_deref(),
            Some("sudo loginctl enable-linger -- \"me\"")
        );
        assert_eq!(state(&c, "path"), State::Skip);
        assert_eq!(state(&c, "agent.claude"), State::Warn);
        assert_eq!(state(&c, "agent.codex"), State::Skip);
        // No agent, so nothing about its sign-in, hooks or skill.
        assert!(
            !c.iter().any(|c| c.id.starts_with("hooks.")
                || c.id.starts_with("login.")
                || c.id == "skill")
        );
    }

    #[test]
    fn a_host_with_claude_but_no_hooks() {
        let out = concat!(
            "user=me\nlocalbin=1\ncurl=1\nagent_claude=/home/me/.local/bin/claude\nagent_codex=\n",
            "hooks=[{\"agent\":\"claude\",\"installed\":0,\"total\":6,\"present\":false},",
            "{\"agent\":\"codex\",\"installed\":0,\"total\":3,\"present\":false}]\n"
        );
        let p = parse(out);
        assert!(p.local_bin && !p.link);
        let c = checks("pi", &plan(true), &p, false);
        assert_eq!(state(&c, "thurm"), State::Ok);
        assert_eq!(state(&c, "daemon"), State::Ok);
        assert_eq!(state(&c, "path"), State::Warn);
        assert_eq!(state(&c, "agent.claude"), State::Ok);
        assert_eq!(state(&c, "login.claude"), State::Warn);
        assert_eq!(state(&c, "hooks.claude"), State::Fail);
        assert!(!c.iter().any(|c| c.id == "hooks.codex"));
        // Its Thurm predates `thurm skill`.
        assert_eq!(state(&c, "skill"), State::Skip);
        let report = Report {
            plan: plan(true),
            checks: c,
        };
        assert!(!report.healthy());
    }

    #[test]
    fn a_ready_host() {
        let out = concat!(
            "user=me\nlocalbin=1\nlink=1\nagent_claude=/usr/bin/claude\nclaude_login=1\n",
            "hooks=[{\"agent\":\"claude\",\"installed\":6,\"total\":6}]\nshims=6\nzed_shim=1\n"
        );
        let mut pl = plan(true);
        pl.host.linger = Some("yes".into());
        let r = Report {
            checks: checks("pi", &pl, &parse(out), false),
            plan: pl,
        };
        assert!(r.healthy(), "{:#?}", r.checks);
        assert!(r.checks.iter().all(|c| c.fix.is_none()));
    }

    #[test]
    fn clipboard_tools_are_offered_on_linux_and_macos_hosts() {
        let c = checks("pi", &plan(true), &parse("user=me\nshims=0\n"), false);
        let clip = c.iter().find(|c| c.id == "clipboard").unwrap();
        assert_eq!(clip.state, State::Warn);
        let fix = clip.fix.as_ref().unwrap();
        assert!(fix.confirm.is_some(), "asked before installing");
        // Some links missing: offered again.
        let c = checks("pi", &plan(true), &parse("shims=5\n"), false);
        assert_eq!(state(&c, "clipboard"), State::Warn);
        let c = checks("pi", &plan(true), &parse("shims=6\n"), false);
        assert_eq!(state(&c, "clipboard"), State::Ok);
        // This thurm installed, but an older daemon still runs: its panes would not have them.
        let mut old = plan(true);
        old.daemon.as_mut().unwrap().build = Some("0.0.1+1.abcdef0".into());
        for shims in ["shims=0\n", "shims=6\n"] {
            let c = checks("pi", &old, &parse(shims), false);
            let clip = c.iter().find(|c| c.id == "clipboard").unwrap();
            assert_eq!(clip.state, State::Skip, "{shims}");
            assert!(
                clip.fix.is_none(),
                "not offered until the daemon is upgraded"
            );
            assert!(clip.detail.contains("upgrade it first"), "{}", clip.detail);
        }
        // A daemon that is not running starts as this build.
        old.daemon.as_mut().unwrap().running = false;
        assert_eq!(
            state(&checks("pi", &old, &parse("shims=0\n"), false), "clipboard"),
            State::Warn
        );
        assert_eq!(
            state(&checks("pi", &plan(false), &parse(""), false), "clipboard"),
            State::Skip
        );
        let mut mac = plan(true);
        mac.host.os = "Darwin".into();
        let c = checks("mac", &mac, &parse("shims=0\n"), false);
        let clip = c.iter().find(|c| c.id == "clipboard").unwrap();
        assert_eq!(clip.state, State::Warn);
        assert!(clip.fix.as_ref().is_some_and(|f| f.confirm.is_some()));
        assert_eq!(
            state(&checks("mac", &mac, &parse("shims=5\n"), false), "clipboard"),
            State::Warn
        );
        assert_eq!(
            state(&checks("mac", &mac, &parse("shims=6\n"), false), "clipboard"),
            State::Ok
        );
        let mut bsd = plan(true);
        bsd.host.os = "FreeBSD".into();
        let c = checks("bsd", &bsd, &parse(""), false);
        let clip = c.iter().find(|c| c.id == "clipboard").unwrap();
        assert_eq!(clip.state, State::Skip);
        assert_eq!(clip.detail, "not supported on this host");
    }

    #[test]
    fn symlinked_shims_directory_is_rejected() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let th = std::env::temp_dir().join(format!("thurm-shims-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&th);
        let bin = th.join(crate::ssh::REMOTE_BIN_DIR);
        std::fs::create_dir_all(&bin).unwrap();
        let thurm = bin.join("thurm");
        std::fs::write(&thurm, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&thurm, std::fs::Permissions::from_mode(0o755)).unwrap();

        let shims = th.join(thurm_proto::CLIP_SHIMS_DIR);
        std::fs::create_dir_all(shims.parent().unwrap()).unwrap();
        let real_target = th.join("target-dir");
        std::fs::create_dir_all(&real_target).unwrap();
        for t in thurm_proto::CLIP_TOOLS {
            symlink(&thurm, real_target.join(t)).unwrap();
        }
        symlink(&real_target, &shims).unwrap();

        let probed = parse(&String::from_utf8_lossy(&run_script(PROBE, &th).stdout));
        assert_eq!(probed.shims, 0, "must not follow symlinked shims dir");
        assert!(probed.shims_other.is_empty());
        assert!(probed.shims_invalid, "PROBE must report symlinked shims dir as invalid");
        let checked = checks("pi", &plan(true), &probed, false);
        let zed = checked.iter().find(|c| c.id == "zed").unwrap();
        assert_eq!(zed.state, State::Warn);
        assert!(zed.fix.is_none(), "must not offer Install when shims dir is a symlink");
        assert!(zed.detail.contains("not a directory"), "{}", zed.detail);

        let out = run_script(SHIMS, &th);
        assert!(!out.status.success(), "SHIMS must reject symlinked dir");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("not a directory"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(shims.is_symlink());

        // A regular file at the shims path is also rejected by both PROBE and SHIMS.
        std::fs::remove_file(&shims).unwrap();
        std::fs::write(&shims, "not a dir").unwrap();
        let probed = parse(&String::from_utf8_lossy(&run_script(PROBE, &th).stdout));
        assert_eq!(probed.shims, 0);
        assert!(probed.shims_other.is_empty());
        assert!(probed.shims_invalid, "PROBE must report regular file shims path as invalid");
        let checked = checks("pi", &plan(true), &probed, false);
        let zed = checked.iter().find(|c| c.id == "zed").unwrap();
        assert_eq!(zed.state, State::Warn);
        assert!(zed.fix.is_none());
        let out = run_script(SHIMS, &th);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("not a directory"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let _ = std::fs::remove_dir_all(&th);
    }

    #[test]
    fn other_programs_among_the_clipboard_tools_are_left_alone() {
        let p = parse("shims=4\nshims_other=xclip wl-paste\n");
        assert_eq!(p.shims_other, ["xclip", "wl-paste"]);
        let c = checks("pi", &plan(true), &p, false);
        let clip = c.iter().find(|c| c.id == "clipboard").unwrap();
        assert_eq!(clip.state, State::Warn);
        assert!(clip.detail.contains("xclip, wl-paste"), "{}", clip.detail);
        assert!(clip.fix.is_none(), "the fix would refuse them");
        assert!(parse("shims_other=\n").shims_other.is_empty());
    }

    /// Runs `script` as the doctor would over ssh, with `th` as the home directory.
    fn run_script(script: &str, th: &Path) -> std::process::Output {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .env("THURM_HOME", th)
            .env("THURM_BASE_PATH", "/usr/bin:/bin")
            .output()
            .unwrap()
    }

    /// With no thurm to be found, a file among the tools is still another program's.
    #[test]
    fn the_probe_without_thurm_still_reports_other_programs() {
        let th = std::env::temp_dir().join(format!("thurm-shims-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&th);
        let shims = th.join(thurm_proto::CLIP_SHIMS_DIR);
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::write(shims.join("xclip"), "mine").unwrap();
        // The system's own directories only: no thurm there, nor in the empty home.
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(PROBE)
            .env("THURM_HOME", &th)
            .env("THURM_BASE_PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let p = parse(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(p.shims, 0);
        assert_eq!(p.shims_other, ["xclip"]);
        let _ = std::fs::remove_dir_all(th);
    }

    #[test]
    fn the_shim_scripts_count_and_link_only_thurm() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let th = std::env::temp_dir().join(format!("thurm-shims-doctor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&th);
        let bin = th.join(crate::ssh::REMOTE_BIN_DIR);
        std::fs::create_dir_all(&bin).unwrap();
        let thurm = bin.join("thurm");
        std::fs::write(&thurm, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&thurm, std::fs::Permissions::from_mode(0o755)).unwrap();
        let shims = th.join(thurm_proto::CLIP_SHIMS_DIR);
        std::fs::create_dir_all(&shims).unwrap();
        let probe = || parse(&String::from_utf8_lossy(&run_script(PROBE, &th).stdout));

        // Six links, none to this thurm: older installs' (dangling now), and other programs,
        // one of them named thurm.
        symlink(th.join(".nix-profile/bin/thurm"), shims.join("pbcopy")).unwrap();
        symlink(
            "/nix/store/0000-thurm-0.1.0/bin/thurm",
            shims.join("pbpaste"),
        )
        .unwrap();
        symlink("/bin/sh", shims.join("xclip")).unwrap();
        symlink("/opt/other/bin/thurm", shims.join("xsel")).unwrap();
        symlink("/bin/sh", shims.join("wl-copy")).unwrap();
        std::fs::write(shims.join("wl-paste"), "mine").unwrap();
        let p = probe();
        assert_eq!(
            p.shims, 0,
            "links that do not lead to this thurm are not installed"
        );
        assert_eq!(p.shims_other, ["xclip", "xsel", "wl-copy", "wl-paste"]);

        let out = run_script(SHIMS, &th);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("another program"));
        assert_eq!(
            std::fs::read_link(shims.join("xclip")).unwrap(),
            Path::new("/bin/sh"),
            "another program's link is kept"
        );
        assert_eq!(
            std::fs::read_link(shims.join("xsel")).unwrap(),
            Path::new("/opt/other/bin/thurm"),
            "another program named thurm is kept too"
        );
        assert_eq!(
            std::fs::read_link(shims.join("pbcopy")).unwrap(),
            th.join(".nix-profile/bin/thurm"),
            "nothing changes while anything is refused"
        );

        for t in ["xclip", "xsel", "wl-copy", "wl-paste"] {
            std::fs::remove_file(shims.join(t)).unwrap();
        }
        // A link to Thurm's own ~/.local/bin/thurm, made when that was first on PATH, is
        // Thurm's: not another program's, and replaced by the fix.
        symlink(th.join(".local/bin/thurm"), shims.join("xsel")).unwrap();
        assert!(probe().shims_other.is_empty(), "{:?}", probe().shims_other);
        // A relative link to this thurm counts as installed, and does not stop the fix for
        // the ones missing.
        symlink("../bin/thurm", shims.join("xclip")).unwrap();
        assert_eq!(probe().shims, 1);
        assert!(probe().shims_other.is_empty());
        let out = run_script(SHIMS, &th);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let p = probe();
        assert_eq!(
            p.shims,
            thurm_proto::CLIP_TOOLS.len(),
            "older thurm links replaced"
        );
        assert!(p.shims_other.is_empty());
        let _ = std::fs::remove_dir_all(&th);
    }

    #[test]
    fn a_host_without_the_skill() {
        let out = concat!(
            "user=me\nlocalbin=1\nlink=1\nagent_claude=/usr/bin/claude\nclaude_login=1\n",
            "hooks=[{\"agent\":\"claude\",\"installed\":6,\"total\":6}]\n",
            "skill=[{\"agent\":\"claude\",\"name\":\"Claude Code\",\"state\":\"missing\",\"present\":true},",
            "{\"agent\":\"agents\",\"name\":\"Codex, OpenCode, Pi\",\"state\":\"missing\",\"present\":false}]\n"
        );
        let c = checks("pi", &plan(true), &parse(out), false);
        let s = c.iter().find(|c| c.id == "skill").unwrap();
        assert_eq!(s.state, State::Warn);
        assert!(s.detail.contains("Claude Code") && !s.detail.contains("Codex"));
        assert!(s.fix.is_some());

        // A skill of the user's own by that name is left alone.
        let out = out.replace(
            "\"state\":\"missing\",\"present\":true",
            "\"state\":\"other\",\"present\":true",
        );
        let c = checks("pi", &plan(true), &parse(&out), false);
        assert_eq!(state(&c, "skill"), State::Ok);
    }

    #[test]
    fn a_host_with_only_opencode_or_pi_gets_the_skill_check() {
        let out = concat!(
            "user=me\nlocalbin=1\nlink=1\nagent_claude=\nagent_codex=\n",
            "skill=[{\"agent\":\"claude\",\"name\":\"Claude Code\",\"state\":\"missing\",\"present\":false},",
            "{\"agent\":\"agents\",\"name\":\"Codex, OpenCode, Pi\",\"state\":\"missing\",\"present\":true}]\n"
        );
        let c = checks("pi", &plan(true), &parse(out), false);
        let s = c.iter().find(|c| c.id == "skill").unwrap();
        assert_eq!(s.state, State::Warn);
        assert!(s.detail.contains("OpenCode") && !s.detail.contains("Claude"));
        assert!(s.fix.is_some());
    }

    #[test]
    fn an_old_daemon_asks_before_restarting() {
        let mut pl = plan(true);
        pl.daemon = Some(DaemonState {
            running: true,
            protocol: Some(1),
            build: Some("0.0.1".into()),
            hot_upgrade: false,
        });
        let c = checks("pi", &pl, &Probe::default(), false);
        let d = c.iter().find(|c| c.id == "daemon").unwrap();
        assert_eq!(d.state, State::Fail);
        let f = d.fix.as_ref().unwrap();
        assert_eq!(f.label, "Restart");
        assert!(f.confirm.is_some());
    }

    #[test]
    fn sign_in_scripts_keep_the_path_one_word() {
        assert_eq!(
            sign_in_script("/home/me/.local/bin/claude"),
            "exec \"/home/me/.local/bin/claude\""
        );
        assert_eq!(
            sign_in_script("/home/my name/bin/claude"),
            "exec \"/home/my name/bin/claude\""
        );
        // Anything a shell would expand inside double quotes: looked up on PATH instead.
        for bad in [
            "/x/$(rm -rf ~)/claude",
            "/x/`id`/claude",
            "/x/\"q/claude",
            "/x/'q/claude",
            "",
        ] {
            let s = sign_in_script(bad);
            assert!(
                s.ends_with("exec claude") && s.contains(REMOTE_PATH),
                "{bad}: {s}"
            );
        }
        for p in ["/home/my name/bin/claude", "/x/$(id)/claude"] {
            crate::ssh::quote(&sign_in_script(p)).unwrap();
        }
        crate::ssh::quote(DAEMON_STATUS).unwrap();
    }

    #[test]
    fn installers_are_quoted_by_their_last_words() {
        assert_eq!(
            last_line("Installing…\n✔ Claude Code installed\n\n  \n"),
            Some("✔ Claude Code installed")
        );
        assert_eq!(last_line("\n \n"), None);
    }

    #[test]
    fn a_failed_installer_download_fails() {
        let dir = std::env::temp_dir().join(format!("thurm-installer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("install.sh");
        std::fs::write(&script, "echo installed\n").unwrap();
        let run = |url: &str| {
            std::process::Command::new("sh")
                .args(["-c", AGENT_INSTALL, "thurm", url])
                .output()
                .unwrap()
        };
        let ok = run(&format!("file://{}", script.display()));
        assert!(ok.status.success());
        assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), "installed");
        let missing = run(&format!("file://{}", dir.join("nothing.sh").display()));
        assert!(
            !missing.status.success(),
            "a download that failed must not look installed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scripts_are_safe_to_quote() {
        for s in [PROBE, LINK, LINGER, HOOKS, AGENT_INSTALL, SHIMS, ZED_SHIM] {
            crate::ssh::quote(s).unwrap_or_else(|e| panic!("{e}"));
        }
        assert!(PROBE.contains(PRELUDE) && PROBE.contains(REMOTE_PATH));
        assert!(HOOKS.contains(REMOTE_PATH));
        assert!(SHIMS.contains(REMOTE_PATH));
        assert!(ZED_SHIM.contains(REMOTE_PATH));
        assert_eq!(
            clip_tools!(),
            thurm_proto::CLIP_TOOLS.join(" "),
            "one list of tools"
        );
        for t in thurm_proto::CLIP_TOOLS {
            assert!(PROBE.contains(t) && SHIMS.contains(t), "{t}");
        }
        assert!(PROBE.contains(thurm_proto::CLIP_SHIMS_DIR));
        assert!(SHIMS.contains(thurm_proto::CLIP_SHIMS_DIR));
        assert!(ZED_SHIM.contains(thurm_proto::CLIP_SHIMS_DIR));
    }

    #[test]
    fn zed_shim_check_and_install_script_respect_guards_and_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        // Check states: missing -> Warn with Install confirm, installed -> Ok, other -> Warn no fix,
        // old daemon / unsupported OS / missing Thurm / WireGuard -> Skip.
        let c = checks("devbox", &plan(true), &parse("user=me\nzed_shim=0\n"), false);
        let zed = c.iter().find(|c| c.id == "zed").unwrap();
        assert_eq!(zed.title, "Zed CLI shim");
        assert_eq!(zed.state, State::Warn);
        let confirm = zed.fix.as_ref().and_then(|f| f.confirm.as_deref()).unwrap();
        assert!(
            confirm.contains("devbox")
                && confirm.contains("DISPLAY")
                && confirm.contains("shell integration"),
            "{confirm}"
        );

        let c = checks("devbox", &plan(true), &parse("zed_shim=1\n"), false);
        let zed = c.iter().find(|c| c.id == "zed").unwrap();
        assert_eq!(zed.state, State::Ok);
        assert!(zed.fix.is_none());
        assert!(
            zed.detail.contains("DISPLAY") && zed.detail.contains("shell integration"),
            "{}",
            zed.detail
        );

        // WireGuard remotes skip the Zed shim check regardless of whether the shim is missing or installed.
        for probe_out in ["user=me\nzed_shim=0\n", "user=me\nzed_shim=1\n"] {
            let c = checks("wgbox", &plan(true), &parse(probe_out), true);
            let zed = c.iter().find(|c| c.id == "zed").unwrap();
            assert_eq!(zed.state, State::Skip, "{probe_out}");
            assert!(zed.fix.is_none(), "{probe_out}");
            assert!(zed.detail.contains("WireGuard"), "{}", zed.detail);
        }

        let c = checks(
            "devbox",
            &plan(true),
            &parse("zed_shim=0\nzed_shim_other=1\n"),
            false,
        );
        let zed = c.iter().find(|c| c.id == "zed").unwrap();
        assert_eq!(zed.state, State::Warn);
        assert!(zed.fix.is_none());
        assert!(zed.detail.contains("another program"), "{}", zed.detail);

        assert_eq!(
            state(&checks("devbox", &plan(false), &parse(""), false), "zed"),
            State::Skip
        );
        let mut old = plan(true);
        old.daemon.as_mut().unwrap().build = Some("0.0.1+1.abcdef0".into());
        assert_eq!(
            state(&checks("devbox", &old, &parse("zed_shim=0\n"), false), "zed"),
            State::Skip
        );
        let mut bsd = plan(true);
        bsd.host.os = "FreeBSD".into();
        assert_eq!(
            state(&checks("bsd", &bsd, &parse(""), false), "zed"),
            State::Skip
        );

        // Real script tests: symlinked shims dir, foreign zed binary, older thurm link, install.
        let th = std::env::temp_dir().join(format!("thurm-zed-shim-doctor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&th);
        let bin = th.join(crate::ssh::REMOTE_BIN_DIR);
        std::fs::create_dir_all(&bin).unwrap();
        let thurm = bin.join("thurm");
        std::fs::write(&thurm, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&thurm, std::fs::Permissions::from_mode(0o755)).unwrap();

        let shims = th.join(thurm_proto::CLIP_SHIMS_DIR);
        std::fs::create_dir_all(shims.parent().unwrap()).unwrap();
        let probe = || parse(&String::from_utf8_lossy(&run_script(PROBE, &th).stdout));

        // 1. Symlinked shims directory is rejected and reported as shims_invalid=1.
        let target_dir = th.join("real-shims");
        std::fs::create_dir_all(&target_dir).unwrap();
        symlink(&thurm, target_dir.join("zed")).unwrap();
        symlink(&target_dir, &shims).unwrap();
        let p = probe();
        assert!(!p.zed_shim);
        assert!(!p.zed_shim_other);
        assert!(p.shims_invalid);
        let c = checks("devbox", &plan(true), &p, false);
        let zed = c.iter().find(|c| c.id == "zed").unwrap();
        assert_eq!(zed.state, State::Warn);
        assert!(zed.fix.is_none());
        let out = run_script(ZED_SHIM, &th);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("not a directory"));
        std::fs::remove_file(&shims).unwrap();

        // 2. Non-Thurm `zed` file is detected and refused.
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::write(shims.join("zed"), "foreign").unwrap();
        let p = probe();
        assert!(!p.zed_shim);
        assert!(p.zed_shim_other);
        let out = run_script(ZED_SHIM, &th);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("another program"));
        assert_eq!(std::fs::read_to_string(shims.join("zed")).unwrap(), "foreign");

        // 3. Link to another program named `thurm` is also refused.
        std::fs::remove_file(shims.join("zed")).unwrap();
        symlink("/opt/other/bin/thurm", shims.join("zed")).unwrap();
        assert!(probe().zed_shim_other);
        assert!(!run_script(ZED_SHIM, &th).status.success());

        // 3b. When `readlink -f` is unavailable/failing, foreign symlinks are still refused,
        // while a valid installed `zed -> thurm` symlink is recognized via `[ "$L" -ef "$C" ]`.
        assert!(ZED_SHIM.contains("[ -n \"$R\" ] &&"));
        assert!(SHIMS.contains("[ -n \"$R\" ] &&"));
        let fake_bin = th.join("fake-bin");
        std::fs::create_dir_all(&fake_bin).unwrap();
        let fake_readlink = fake_bin.join("readlink");
        std::fs::write(
            &fake_readlink,
            "#!/bin/sh\nif [ \"$1\" = \"-f\" ]; then exit 1; fi\nexec /usr/bin/readlink \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_readlink, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake_path = format!("{}:/usr/bin:/bin", fake_bin.display());
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(ZED_SHIM)
            .env("THURM_HOME", &th)
            .env("THURM_BASE_PATH", &fake_path)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "ZED_SHIM must refuse foreign symlink when readlink -f fails"
        );
        assert_eq!(
            std::fs::read_link(shims.join("zed")).unwrap(),
            Path::new("/opt/other/bin/thurm")
        );
        let p_foreign = parse(&String::from_utf8_lossy(
            &std::process::Command::new("sh")
                .arg("-c")
                .arg(PROBE)
                .env("THURM_HOME", &th)
                .env("THURM_BASE_PATH", &fake_path)
                .output()
                .unwrap()
                .stdout,
        ));
        assert!(!p_foreign.zed_shim);
        assert!(p_foreign.zed_shim_other);

        // Installed `zed -> thurm` symlink is recognized without `readlink -f`.
        std::fs::remove_file(shims.join("zed")).unwrap();
        symlink(&thurm, shims.join("zed")).unwrap();
        let p_installed = parse(&String::from_utf8_lossy(
            &std::process::Command::new("sh")
                .arg("-c")
                .arg(PROBE)
                .env("THURM_HOME", &th)
                .env("THURM_BASE_PATH", &fake_path)
                .output()
                .unwrap()
                .stdout,
        ));
        assert!(
            p_installed.zed_shim,
            "PROBE must recognize installed zed symlink without readlink -f"
        );
        assert!(!p_installed.zed_shim_other);
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(ZED_SHIM)
            .env("THURM_HOME", &th)
            .env("THURM_BASE_PATH", &fake_path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ZED_SHIM must accept existing zed -> thurm symlink without readlink -f: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // 4. Older Thurm link is replaced cleanly by ZED_SHIM, and PROBE reports zed_shim=1.
        std::fs::remove_file(shims.join("zed")).unwrap();
        symlink(th.join(".nix-profile/bin/thurm"), shims.join("zed")).unwrap();
        let p = probe();
        assert!(!p.zed_shim);
        assert!(!p.zed_shim_other);
        let out = run_script(ZED_SHIM, &th);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let p = probe();
        assert!(p.zed_shim);
        assert!(!p.zed_shim_other);
        // Clipboard shims were not touched.
        assert_eq!(p.shims, 0);

        let _ = std::fs::remove_dir_all(&th);
    }

    #[test]
    fn linger_terminal_rejects_malicious_usernames_and_is_always_quotable() {
        let too_long = "a".repeat(257);
        for bad in [
            "",
            "me; rm -rf /",
            "$(id)",
            "`id`",
            "-flag",
            "a'b",
            "a b",
            "a\\b",
            &too_long,
        ] {
            let mut pl = plan(true);
            pl.host.kill_user_processes = Some(true);
            let p = Probe {
                user: bad.to_owned(),
                ..Default::default()
            };
            let c = checks("pi", &pl, &p, false);
            let linger = c.iter().find(|x| x.id == "linger").unwrap();
            let cmd = linger.terminal.as_deref().unwrap();
            assert_eq!(
                cmd, "sudo loginctl enable-linger -- \"$(id -un)\"",
                "bad user {bad:?}"
            );
            crate::ssh::quote(cmd).unwrap();

            let kill = c.iter().find(|x| x.id == "kill_user_processes").unwrap();
            assert!(
                kill.detail.contains("Have your user added"),
                "unvalidated user leaked into detail for {bad:?}: {}",
                kill.detail
            );
        }

        for good in ["me", "alice_1.test-host", "_service", "A0"] {
            let mut pl = plan(true);
            pl.host.kill_user_processes = Some(true);
            let p = Probe {
                user: good.to_owned(),
                ..Default::default()
            };
            let c = checks("pi", &pl, &p, false);
            let cmd = c
                .iter()
                .find(|x| x.id == "linger")
                .unwrap()
                .terminal
                .as_deref()
                .unwrap();
            assert_eq!(cmd, format!("sudo loginctl enable-linger -- \"{good}\""));
            crate::ssh::quote(cmd).unwrap();
            let kill = c.iter().find(|x| x.id == "kill_user_processes").unwrap();
            assert!(kill.detail.contains(&format!("Have {good} added")));
        }
    }

    #[test]
    fn doctor_run_surfaces_missing_custom_ssh_agent_before_dialing_ssh() {
        let ssh = Ssh::new("never-dialed.invalid")
            .unwrap()
            .with_ssh_agent(
                thurm_config::SshAgent::Custom,
                "/tmp/nonexistent-thurm-doctor-agent.sock",
            );
        let report = run(&ssh, "devbox", None, None, false).unwrap();
        assert_eq!(state(&report.checks, "ssh_agent"), State::Fail);
        assert!(!report.healthy());
    }

    #[test]
    fn opencode_probe_detection_missing_hooks_installed_hooks_and_fix_command() {
        use std::os::unix::fs::PermissionsExt;

        // 1. Not installed -> Skip, and no hooks.opencode check.
        let p_none = parse("user=me\nagent_opencode=\n");
        let c_none = checks("box", &plan(true), &p_none, false);
        assert_eq!(state(&c_none, "agent.opencode"), State::Skip);
        assert!(!c_none.iter().any(|c| c.id == "hooks.opencode"));

        // 2. Installed without hooks -> agent.opencode Ok, hooks.opencode Fail with Install fix.
        let out_missing = concat!(
            "user=me\nlocalbin=1\nlink=1\nagent_opencode=/home/me/.opencode/bin/opencode\n",
            "hooks=[{\"agent\":\"claude\",\"installed\":0,\"total\":6,\"present\":false},",
            "{\"agent\":\"opencode\",\"installed\":0,\"total\":6,\"present\":true}]\n",
            "skill=[{\"agent\":\"agents\",\"name\":\"Codex, OpenCode, Pi\",\"state\":\"missing\",\"present\":true}]\n"
        );
        let c_missing = checks("box", &plan(true), &parse(out_missing), false);
        assert_eq!(state(&c_missing, "agent.opencode"), State::Ok);
        let oc_agent = c_missing.iter().find(|c| c.id == "agent.opencode").unwrap();
        assert_eq!(oc_agent.detail, "/home/me/.opencode/bin/opencode");
        let oc_hooks = c_missing.iter().find(|c| c.id == "hooks.opencode").unwrap();
        assert_eq!(oc_hooks.title, "OpenCode hooks");
        assert_eq!(oc_hooks.state, State::Fail);
        assert!(oc_hooks.detail.contains("not installed"), "{}", oc_hooks.detail);
        assert_eq!(oc_hooks.fix.as_ref().map(|f| f.label.as_str()), Some("Install"));
        assert_eq!(state(&c_missing, "skill"), State::Warn);
        assert!(
            !Report {
                plan: plan(true),
                checks: c_missing,
            }
            .healthy()
        );

        // 3. Partial hooks -> Fail with "n of t installed".
        let out_partial = concat!(
            "user=me\nagent_opencode=/usr/local/bin/opencode\n",
            "hooks=[{\"agent\":\"opencode\",\"installed\":2,\"total\":6,\"present\":true}]\n"
        );
        let c_partial = checks("box", &plan(true), &parse(out_partial), false);
        let oc_partial = c_partial.iter().find(|c| c.id == "hooks.opencode").unwrap();
        assert_eq!(oc_partial.state, State::Fail);
        assert_eq!(oc_partial.detail, "2 of 6 installed");
        assert!(oc_partial.fix.is_some());

        // 4. Installed with all hooks -> Ok, no fix, healthy.
        let out_ok = concat!(
            "user=me\nlocalbin=1\nlink=1\nagent_opencode=/usr/local/bin/opencode\n",
            "hooks=[{\"agent\":\"opencode\",\"installed\":6,\"total\":6,\"present\":true}]\n",
            "skill=[{\"agent\":\"agents\",\"name\":\"Codex, OpenCode, Pi\",\"state\":\"current\",\"present\":true}]\n",
            "shims=6\n"
        );
        let mut pl = plan(true);
        pl.host.linger = Some("yes".into());
        let r_ok = Report {
            checks: checks("box", &pl, &parse(out_ok), false),
            plan: pl,
        };
        assert_eq!(state(&r_ok.checks, "agent.opencode"), State::Ok);
        let oc_hooks_ok = r_ok.checks.iter().find(|c| c.id == "hooks.opencode").unwrap();
        assert_eq!(oc_hooks_ok.state, State::Ok);
        assert!(oc_hooks_ok.fix.is_none());
        assert_eq!(state(&r_ok.checks, "skill"), State::Ok);
        assert!(r_ok.healthy(), "{:#?}", r_ok.checks);

        // 5. Real PROBE and HOOKS scripts detect `opencode` and invoke `thurm hooks install --agent opencode`.
        let th = std::env::temp_dir().join(format!("thurm-opencode-doctor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&th);
        let bin = th.join(crate::ssh::REMOTE_BIN_DIR);
        let local_bin = th.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&local_bin).unwrap();

        let thurm_bin = bin.join("thurm");
        std::fs::write(
            &thurm_bin,
            "#!/bin/sh\n\
             if [ \"$1\" = \"hooks\" ] && [ \"$2\" = \"status\" ]; then\n\
               echo '[{\"agent\":\"opencode\",\"installed\":0,\"total\":6,\"present\":true}]'\n\
             elif [ \"$1\" = \"hooks\" ] && [ \"$2\" = \"install\" ] && [ \"$3\" = \"--agent\" ]; then\n\
               echo \"installed:$4\"\n\
             elif [ \"$1\" = \"skill\" ] && [ \"$2\" = \"status\" ]; then\n\
               echo '[{\"agent\":\"agents\",\"name\":\"Codex, OpenCode, Pi\",\"state\":\"missing\",\"present\":true}]'\n\
             fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&thurm_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let opencode_bin = local_bin.join("opencode");
        std::fs::write(&opencode_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&opencode_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let probe_out = run_script(PROBE, &th);
        assert!(probe_out.status.success());
        let probed = parse(&String::from_utf8_lossy(&probe_out.stdout));
        assert!(
            probed
                .agents
                .iter()
                .any(|(k, p)| k == "opencode" && p == opencode_bin.to_str().unwrap()),
            "PROBE must find opencode binary: {:?}",
            probed.agents
        );

        let fix_out = std::process::Command::new("sh")
            .args(["-c", HOOKS, "thurm", "opencode"])
            .env("THURM_HOME", &th)
            .env("THURM_BASE_PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(fix_out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&fix_out.stdout).trim(),
            "installed:opencode"
        );

        let _ = std::fs::remove_dir_all(&th);
    }
}
