//! Remote workspaces: the app attaches to `thurmd` on other machines through the system
//! `ssh`, or over the tailnet (see `specs/remote-workspaces.md`).
//!
//! - [`add`]: adding a host from one address: its transport, why it can't be reached, and
//!   whether it is a host already saved under another name.
//! - [`ssh`]: the hardened ssh invocations.
//! - [`tailnet`]: reaching a host's daemon over the tailnet, through the embedded node's dial
//!   socket or this machine's Tailscale.
//! - [`tunnel`]: one supervised tunnel per host (`ssh -N -L`, or a relay over the tailnet),
//!   reconnecting with backoff, and the state file `thurm --remote` reads.
//! - [`install`]: putting the app's exact build on a host, and upgrading its daemon in place.
//! - [`doctor`]: what a host needs (lingering, PATH, agents, hooks), and the fixes.
//! - [`handoff`]: giving a local repository to a remote agent through git.
//! - [`pairing`]: the iOS app's pairing code and its device keys on remote hosts.
//! - [`policy`]: what remote panes may do on this Mac (clipboard, links).
//! - [`forward`]: a host's ports opened on this Mac's loopback, through its daemon.
//! - [`transfer`]: files up to a host and back, on streams through its daemon.

pub mod add;
pub mod direct;
pub mod discover;
pub mod doctor;
pub mod forward;
pub mod git_safety;
pub mod handoff;
pub mod handoff_bundle;
pub mod install;
pub mod iroh;
pub mod pairing;
pub mod policy;
pub mod ssh;
pub mod tailnet;
pub mod task;
pub mod transfer;
pub mod tunnel;
pub mod wireguard;

use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use ssh::{RemoteExec, Ssh, SshAgentConfig, SshError};

/// What `thurm remote-info` prints on a host (JSON), so the app can tell whether that host
/// runs its build without a daemon connection.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ThurmInfo {
    pub build: String,
    pub protocol: u32,
    #[serde(default)]
    pub hot_upgrade_protocol: u32,
    /// The daemon socket `thurm` and `thurmd` default to there.
    pub socket: String,
    /// Rust target triple of that `thurm`.
    #[serde(default)]
    pub target: String,
    /// Its user's daemon identifier ([`thurm_config::daemon_id`]): the same daemon however the
    /// host is reached. Absent from a `thurm` that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_id: Option<String>,
}

impl ThurmInfo {
    /// This build's.
    pub fn current() -> ThurmInfo {
        ThurmInfo {
            build: thurm_proto::BUILD.to_owned(),
            protocol: thurm_proto::PROTOCOL_VERSION,
            hot_upgrade_protocol: thurm_proto::HOT_UPGRADE_PROTOCOL,
            socket: thurm_config::socket_path().display().to_string(),
            target: current_target().to_owned(),
            daemon_id: None,
        }
    }
}

/// Why `name` can't be reached over ssh: it has no ssh target, and how to give it one.
pub fn no_ssh_target(name: &str) -> String {
    format!(
        "{name} has no ssh target (it is reached over the tailnet only): add one with \
         `thurm remote edit {name} --ssh user@host`, or in Settings › Remotes › {name} › Details."
    )
}

/// ssh to `remote`'s ssh target, or why it has none.
pub fn ssh_for(remote: &thurm_config::RemoteConfig) -> Result<Ssh, String> {
    let target = remote
        .ssh_target()
        .ok_or_else(|| no_ssh_target(&remote.name))?;
    Ssh::new(target)
}

/// ssh to `remote`'s ssh target with `cfg`'s `ssh_agent` settings applied.
pub fn ssh_for_config(
    cfg: &thurm_config::Config,
    remote: &thurm_config::RemoteConfig,
) -> Result<Ssh, String> {
    ssh_for(remote).map(|ssh| ssh.with_ssh_agent(cfg.ssh_agent, cfg.ssh_agent_socket.clone()))
}

/// The Rust target this code was built for (`thurm_proto::BUILD` names the version).
pub fn current_target() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "musl"
    )) {
        "x86_64-unknown-linux-musl"
    } else if cfg!(all(
        target_os = "linux",
        target_arch = "aarch64",
        target_env = "musl"
    )) {
        "aarch64-unknown-linux-musl"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-gnu"
    } else {
        "unknown"
    }
}

/// A host as one ssh round trip sees it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct HostInfo {
    /// `uname -s`: "Linux", "Darwin".
    pub os: String,
    /// `uname -m`: "x86_64", "aarch64", "arm64".
    pub arch: String,
    /// Where Thurm installs into (the home directory).
    pub home: String,
    /// Path of `thurm` there, if any.
    pub thurm: Option<String>,
    /// Its `remote-info`; `None` for a `thurm` too old to have one.
    pub info: Option<ThurmInfo>,
    pub nix: bool,
    pub git: bool,
    /// systemd's `Linger` for the user ("yes"/"no"), when logind is there.
    pub linger: Option<String>,
    /// logind's `KillUserProcesses`, when it could be read: with it, processes started from a
    /// session (the daemon) end with it, lingering or not.
    pub kill_user_processes: Option<bool>,
}

impl HostInfo {
    /// Our release artifact for the host, when there is one.
    pub fn artifact_target(&self) -> Option<&'static str> {
        match (self.os.as_str(), self.arch.as_str()) {
            ("Linux", "x86_64" | "amd64") => Some("x86_64-unknown-linux-musl"),
            ("Linux", "aarch64" | "arm64") => Some("aarch64-unknown-linux-musl"),
            ("Darwin", "arm64" | "aarch64") => Some("aarch64-apple-darwin"),
            _ => None,
        }
    }

    /// The host runs exactly this build of `thurm`.
    pub fn runs_our_build(&self) -> bool {
        self.info
            .as_ref()
            .is_some_and(|i| i.build == thurm_proto::BUILD)
    }

    /// The host's `thurm` speaks our protocol (its daemon will accept us).
    pub fn speaks_our_protocol(&self) -> bool {
        self.info
            .as_ref()
            .is_some_and(|i| i.protocol == thurm_proto::PROTOCOL_VERSION)
    }
}

const PROBE: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; ",
    "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
    "echo \"os=$(uname -s)\"; echo \"arch=$(uname -m)\"; echo \"home=$TH\"; ",
    "command -v nix >/dev/null 2>&1 && echo nix=1; ",
    "command -v git >/dev/null 2>&1 && echo git=1; ",
    "command -v loginctl >/dev/null 2>&1 && echo \"linger=$(loginctl show-user \"$(id -un)\" -p Linger --value 2>/dev/null)\"; ",
    "command -v busctl >/dev/null 2>&1 && echo \"killuser=$(busctl get-property org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager KillUserProcesses 2>/dev/null)\"; ",
    "if command -v thurm >/dev/null 2>&1; then echo \"thurm=$(command -v thurm)\"; ",
    "echo \"info=$(thurm remote-info 2>/dev/null | head -n 1)\"; fi; true"
);

/// One ssh round trip: platform, install state and build of the host.
pub fn probe(ssh: &dyn RemoteExec) -> Result<HostInfo, SshError> {
    let out = ssh.run(PROBE, &[], None, Duration::from_secs(30))?;
    Ok(parse_probe(&out))
}

fn parse_probe(out: &str) -> HostInfo {
    let mut h = HostInfo::default();
    for line in out.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k {
            "os" => h.os = v.to_owned(),
            "arch" => h.arch = v.to_owned(),
            "home" => h.home = v.to_owned(),
            "nix" => h.nix = true,
            "git" => h.git = true,
            "linger" if !v.is_empty() => h.linger = Some(v.to_owned()),
            // `b true` / `b false`
            "killuser" if !v.is_empty() => h.kill_user_processes = Some(v.ends_with("true")),
            "thurm" if !v.is_empty() => h.thurm = Some(v.to_owned()),
            "info" => h.info = serde_json::from_str(v).ok(),
            _ => {}
        }
    }
    h
}

/// Starts the host's daemon on `socket` unless one runs there already (`thurmd` exits at
/// once when the socket answers).
/// Starts the daemon on `$1` unless one answers there (thurmd exits then). `thurmd` is looked for
/// next to `thurm`, and next to what `thurm` links to (`~/.local/bin/thurm` → the Mac app's
/// `Contents/Helpers`, including `Thurm Daemon.app/Contents/MacOS/thurmd`), then on PATH.
const START: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; ",
    "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
    "T=; P=\"$(command -v thurm)\"; ",
    "if [ -n \"$P\" ]; then R=\"$(readlink -f \"$P\" 2>/dev/null)\"; ",
    "for D in \"$(dirname \"$P\")\" \"$(dirname \"${R:-$P}\")\"; do ",
    "if [ -x \"$D/Thurm Daemon.app/Contents/MacOS/thurmd\" ]; then T=\"$D/Thurm Daemon.app/Contents/MacOS/thurmd\"; break; fi; ",
    "if [ -x \"$D/thurmd\" ]; then T=\"$D/thurmd\"; break; fi; done; fi; ",
    "[ -n \"$T\" ] || T=\"$(command -v thurmd)\"; ",
    "[ -n \"$T\" ] || { echo \"thurmd is not installed\" >&2; exit 3; }; ",
    "unset SSH_CONNECTION SSH_CLIENT SSH_TTY SSH_ORIGINAL_COMMAND; ",
    "exec \"$T\" --daemonize --socket \"$1\" </dev/null >/dev/null 2>&1"
);

pub fn start_daemon(ssh: &dyn RemoteExec, socket: &str) -> Result<(), SshError> {
    ssh.run(START, &[socket], None, Duration::from_secs(30))
        .map(|_| ())
}

const PROBE_AND_START: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; ",
    "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
    "echo \"os=$(uname -s)\"; echo \"arch=$(uname -m)\"; echo \"home=$TH\"; ",
    "command -v nix >/dev/null 2>&1 && echo nix=1; ",
    "command -v git >/dev/null 2>&1 && echo git=1; ",
    "command -v loginctl >/dev/null 2>&1 && echo \"linger=$(loginctl show-user \"$(id -un)\" -p Linger --value 2>/dev/null)\"; ",
    "command -v busctl >/dev/null 2>&1 && echo \"killuser=$(busctl get-property org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager KillUserProcesses 2>/dev/null)\"; ",
    "if command -v thurm >/dev/null 2>&1; then ",
    "P=\"$(command -v thurm)\"; echo \"thurm=$P\"; ",
    "INFO=\"$(thurm remote-info 2>/dev/null | head -n 1)\"; echo \"info=$INFO\"; ",
    "if [ -n \"$1\" ] || [ -n \"$INFO\" ]; then ",
    "T=; R=\"$(readlink -f \"$P\" 2>/dev/null)\"; ",
    "for D in \"$(dirname \"$P\")\" \"$(dirname \"${R:-$P}\")\"; do ",
    "if [ -x \"$D/Thurm Daemon.app/Contents/MacOS/thurmd\" ]; then T=\"$D/Thurm Daemon.app/Contents/MacOS/thurmd\"; break; fi; ",
    "if [ -x \"$D/thurmd\" ]; then T=\"$D/thurmd\"; break; fi; done; ",
    "[ -n \"$T\" ] || T=\"$(command -v thurmd)\"; ",
    "if [ -n \"$T\" ]; then ",
    "unset SSH_CONNECTION SSH_CLIENT SSH_TTY SSH_ORIGINAL_COMMAND; ",
    "if [ -n \"$1\" ]; then \"$T\" --daemonize --socket \"$1\" </dev/null >/dev/null 2>&1; ",
    "else \"$T\" --daemonize </dev/null >/dev/null 2>&1; fi; ",
    "echo \"daemon_start_rc=$?\"; ",
    "else echo \"thurmd is not installed\" >&2; echo \"daemon_start_rc=3\"; fi; ",
    "fi; fi; true"
);

/// Probes the host and, when `thurm` is installed (and either `configured_socket` is set or
/// `thurm remote-info` answers), ensures `thurmd` is running in one ssh round trip.
pub fn probe_and_start(
    ssh: &dyn RemoteExec,
    configured_socket: Option<&str>,
) -> Result<(HostInfo, Option<i32>), SshError> {
    let arg = configured_socket.unwrap_or("");
    let out = ssh.run(PROBE_AND_START, &[arg], None, Duration::from_secs(30))?;
    Ok(parse_probe_and_start(&out))
}

/// Like [`probe_and_start`], aborting promptly and killing the child `ssh` process when `cancel`
/// becomes `true`.
pub fn probe_and_start_cancellable(
    ssh: &Ssh,
    configured_socket: Option<&str>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(HostInfo, Option<i32>), SshError> {
    let arg = configured_socket.unwrap_or("");
    let out = ssh.run_cancellable(PROBE_AND_START, &[arg], None, Duration::from_secs(30), cancel)?;
    Ok(parse_probe_and_start(&out))
}

fn parse_probe_and_start(out: &str) -> (HostInfo, Option<i32>) {
    let host = parse_probe(out);
    let mut start_rc = None;
    for line in out.lines() {
        if let Some(v) = line.strip_prefix("daemon_start_rc=") {
            start_rc = v.trim().parse::<i32>().ok();
        }
    }
    (host, start_rc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_output_parsed() {
        let info = ThurmInfo::current();
        let out = format!(
            "os=Linux\narch=aarch64\nhome=/home/me\nnix=1\ngit=1\nlinger=no\nkilluser=b true\nthurm=/home/me/.local/bin/thurm\ninfo={}\n",
            serde_json::to_string(&info).unwrap()
        );
        let h = parse_probe(&out);
        assert_eq!(h.os, "Linux");
        assert_eq!(h.artifact_target(), Some("aarch64-unknown-linux-musl"));
        assert!(h.nix && h.git);
        assert_eq!(h.linger.as_deref(), Some("no"));
        assert_eq!(h.kill_user_processes, Some(true));
        assert!(h.runs_our_build() && h.speaks_our_protocol());
        // A thurm without `remote-info`: installed, build unknown.
        let old = parse_probe("os=Darwin\narch=arm64\nhome=/Users/me\nthurm=/x/thurm\ninfo=\n");
        assert!(old.thurm.is_some() && old.info.is_none() && !old.speaks_our_protocol());
        assert_eq!(old.artifact_target(), Some("aarch64-apple-darwin"));
        assert_eq!(
            parse_probe("os=FreeBSD\narch=amd64\n").artifact_target(),
            None
        );
    }

    /// The Mac app's install: `~/.local/bin/thurm` links into the bundle, thurmd is beside the
    /// link's target only.
    #[test]
    fn start_finds_thurmd_beside_a_linked_thurm() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let base = std::env::temp_dir().join(format!("thurm-start-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (home, helpers) = (base.join("home"), base.join("app/Helpers"));
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        std::fs::create_dir_all(&helpers).unwrap();
        let marker = base.join("started");
        for (name, body) in [
            ("thurm", "#!/bin/sh\nexit 0\n".to_owned()),
            (
                "thurmd",
                format!("#!/bin/sh\necho \"$@\" > {}\n", marker.display()),
            ),
        ] {
            let f = helpers.join(name);
            std::fs::write(&f, body).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        symlink(helpers.join("thurm"), home.join(".local/bin/thurm")).unwrap();
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", START, "thurm", "/tmp/x.sock"])
            .env("THURM_HOME", &home)
            .env("THURM_BASE_PATH", "/usr/bin:/bin")
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "--daemonize --socket /tmp/x.sock"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The Mac app's bundled daemon: `~/.local/bin/thurm` links into `Contents/Helpers`,
    /// where `thurmd` sits inside `Thurm Daemon.app/Contents/MacOS/thurmd`.
    #[test]
    fn start_finds_bundled_thurmd_beside_a_linked_thurm() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let base = std::env::temp_dir().join(format!("thurm-start-bundle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (home, helpers) = (base.join("home"), base.join("Thurm.app/Contents/Helpers"));
        let daemon_dir = helpers.join("Thurm Daemon.app/Contents/MacOS");
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        std::fs::create_dir_all(&daemon_dir).unwrap();
        let marker = base.join("started");
        let cli = helpers.join("thurm");
        std::fs::write(&cli, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let daemon = daemon_dir.join("thurmd");
        std::fs::write(
            &daemon,
            format!("#!/bin/sh\necho \"$@\" > {}\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&cli, home.join(".local/bin/thurm")).unwrap();
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", START, "thurm", "/tmp/x.sock"])
            .env("THURM_HOME", &home)
            .env("THURM_BASE_PATH", "/usr/bin:/bin")
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "--daemonize --socket /tmp/x.sock"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn start_unsets_ssh_session_env_and_preserves_auth_sock() {
        use std::os::unix::fs::PermissionsExt;
        assert!(!START.contains("SSH_AUTH_SOCK"));
        let base = std::env::temp_dir().join(format!("thurm-start-ssh-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let bin = base.join("home/.local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let marker = base.join("env");
        let daemon = bin.join("thurmd");
        std::fs::write(
            &daemon,
            format!(
                concat!(
                    "#!/bin/sh\n",
                    "{{\n",
                    "  printf 'SSH_CONNECTION=%s\\n' \"${{SSH_CONNECTION-<unset>}}\"\n",
                    "  printf 'SSH_CLIENT=%s\\n' \"${{SSH_CLIENT-<unset>}}\"\n",
                    "  printf 'SSH_TTY=%s\\n' \"${{SSH_TTY-<unset>}}\"\n",
                    "  printf 'SSH_ORIGINAL_COMMAND=%s\\n' \"${{SSH_ORIGINAL_COMMAND-<unset>}}\"\n",
                    "  printf 'SSH_AUTH_SOCK=%s\\n' \"${{SSH_AUTH_SOCK-<unset>}}\"\n",
                    "}} > {}\n",
                ),
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();

        let status = std::process::Command::new("/bin/sh")
            .args(["-c", START, "thurm", "/tmp/x.sock"])
            .env("THURM_HOME", base.join("home"))
            .env("THURM_BASE_PATH", "/usr/bin:/bin")
            .env("SSH_CONNECTION", "10.0.0.1 54321 10.0.0.2 22")
            .env("SSH_CLIENT", "10.0.0.1 54321 22")
            .env("SSH_TTY", "/dev/pts/0")
            .env("SSH_ORIGINAL_COMMAND", "thurmd")
            .env("SSH_AUTH_SOCK", "/tmp/thurm-test-agent.sock")
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            concat!(
                "SSH_CONNECTION=<unset>\n",
                "SSH_CLIENT=<unset>\n",
                "SSH_TTY=<unset>\n",
                "SSH_ORIGINAL_COMMAND=<unset>\n",
                "SSH_AUTH_SOCK=/tmp/thurm-test-agent.sock\n",
            )
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scripts_are_safe_to_quote() {
        ssh::quote(PROBE).unwrap();
        ssh::quote(START).unwrap();
        ssh::quote(PROBE_AND_START).unwrap();
        assert!(PROBE.contains(ssh::PRELUDE));
        assert!(PROBE.contains(ssh::REMOTE_PATH));
        assert!(PROBE.contains(ssh::REMOTE_BIN_DIR));
        assert!(!PROBE_AND_START.contains("SSH_AUTH_SOCK"));
    }

    #[test]
    fn probe_and_start_handles_not_installed_upgrade_socket_and_ssh_env() {
        use std::os::unix::fs::PermissionsExt;

        struct ShellExec {
            home: std::path::PathBuf,
            base_path: String,
        }
        impl RemoteExec for ShellExec {
            fn run(
                &self,
                script: &str,
                args: &[&str],
                _input: Option<&[u8]>,
                _timeout: Duration,
            ) -> Result<String, SshError> {
                let out = std::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg(script)
                    .arg("thurm")
                    .args(args)
                    .env("THURM_HOME", &self.home)
                    .env("THURM_BASE_PATH", &self.base_path)
                    .env("SSH_CONNECTION", "10.0.0.1 54321 10.0.0.2 22")
                    .env("SSH_CLIENT", "10.0.0.1 54321 22")
                    .env("SSH_TTY", "/dev/pts/0")
                    .env("SSH_ORIGINAL_COMMAND", "thurmd")
                    .env("SSH_AUTH_SOCK", "/tmp/thurm-test-agent.sock")
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            }
        }

        let base = std::env::temp_dir().join(format!("thurm-pas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let bin = home.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exec = ShellExec {
            home: home.clone(),
            base_path: "/usr/bin:/bin".into(),
        };

        // 1. NotInstalled: no `thurm` on PATH.
        let (host, rc) = probe_and_start(&exec, None).unwrap();
        assert!(host.thurm.is_none());
        assert!(host.info.is_none());
        assert_eq!(rc, None);

        // 2. UpgradeNeeded: old `thurm` without `remote-info`, no configured socket.
        let thurm_bin = bin.join("thurm");
        std::fs::write(&thurm_bin, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&thurm_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (host, rc) = probe_and_start(&exec, None).unwrap();
        assert!(host.thurm.is_some());
        assert!(host.info.is_none());
        assert_eq!(rc, None);

        // 3. Configured socket without `remote-info`, and missing `thurmd` -> rc=3 (fail-closed).
        let (host, rc) = probe_and_start(&exec, Some("/tmp/custom.sock")).unwrap();
        assert!(host.thurm.is_some());
        assert_eq!(rc, Some(3));

        // 4. Installed `thurm` + `thurmd`: forwards `--socket` iff configured, strips SSH_* env.
        let info = ThurmInfo::current();
        let info_json = serde_json::to_string(&info).unwrap();
        std::fs::write(
            &thurm_bin,
            format!("#!/bin/sh\nprintf '%s\\n' '{info_json}'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&thurm_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let marker = base.join("daemon_marker");
        let thurmd_bin = bin.join("thurmd");
        std::fs::write(
            &thurmd_bin,
            format!(
                concat!(
                    "#!/bin/sh\n",
                    "{{\n",
                    "  printf 'ARGS=%s\\n' \"$*\"\n",
                    "  printf 'SSH_CONNECTION=%s\\n' \"${{SSH_CONNECTION-<unset>}}\"\n",
                    "  printf 'SSH_CLIENT=%s\\n' \"${{SSH_CLIENT-<unset>}}\"\n",
                    "  printf 'SSH_TTY=%s\\n' \"${{SSH_TTY-<unset>}}\"\n",
                    "  printf 'SSH_ORIGINAL_COMMAND=%s\\n' \"${{SSH_ORIGINAL_COMMAND-<unset>}}\"\n",
                    "  printf 'SSH_AUTH_SOCK=%s\\n' \"${{SSH_AUTH_SOCK-<unset>}}\"\n",
                    "}} > {}\n",
                ),
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&thurmd_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (host, rc) = probe_and_start(&exec, None).unwrap();
        assert!(host.thurm.is_some());
        assert!(host.info.is_some());
        assert_eq!(rc, Some(0));
        let recorded = std::fs::read_to_string(&marker).unwrap();
        assert!(recorded.contains("ARGS=--daemonize\n"), "{recorded}");
        assert!(recorded.contains("SSH_CONNECTION=<unset>\n"), "{recorded}");
        assert!(recorded.contains("SSH_CLIENT=<unset>\n"), "{recorded}");
        assert!(recorded.contains("SSH_TTY=<unset>\n"), "{recorded}");
        assert!(
            recorded.contains("SSH_ORIGINAL_COMMAND=<unset>\n"),
            "{recorded}"
        );
        assert!(
            recorded.contains("SSH_AUTH_SOCK=/tmp/thurm-test-agent.sock\n"),
            "{recorded}"
        );

        let (_host, rc) = probe_and_start(&exec, Some("/tmp/override.sock")).unwrap();
        assert_eq!(rc, Some(0));
        let recorded = std::fs::read_to_string(&marker).unwrap();
        assert!(
            recorded.contains("ARGS=--daemonize --socket /tmp/override.sock\n"),
            "{recorded}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
