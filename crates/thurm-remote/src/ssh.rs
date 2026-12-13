//! Running the system `ssh`: the generated config, the hardened options every invocation
//! carries, remote commands and the tunnel command line.
//!
//! Remote commands are `sh -c '<script>' <name> '<arg>'...`, a line every login shell (sh,
//! bash, zsh, fish) parses the same way as long as the script and the arguments contain no
//! single quote and no backslash, which [`quote`] enforces.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Where Thurm installs itself on a remote host, relative to its home.
pub const REMOTE_BIN_DIR: &str = ".local/share/thurm/bin";

/// Prepended to `PATH` in every remote script: Thurm's own install first, then the places a
/// non-interactive ssh session tends to miss (user bins, Nix profiles). `THURM_BASE_PATH`
/// replaces everything after Thurm's own directories (the loopback tests use it to keep this
/// machine's own `thurm` out of the "remote" host).
pub const REMOTE_PATH: &str = "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH";

/// Start of every remote script. `THURM_HOME` (set by the loopback tests through sshd's
/// `SetEnv`) stands in for the home directory Thurm installs into.
pub const PRELUDE: &str = "TH=\"${THURM_HOME:-$HOME}\"";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshError {
    /// ssh could not run or authenticate; needs the user (host key, key, 2FA...).
    Attention(String),
    /// Network trouble, worth retrying.
    Transient(String),
    /// The remote command ran and failed.
    Remote { code: i32, stderr: String },
}

impl std::fmt::Display for SshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SshError::Attention(m) | SshError::Transient(m) => f.write_str(m),
            SshError::Remote { code, stderr } => {
                write!(f, "remote command failed ({code}): {}", stderr.trim())
            }
        }
    }
}

impl std::error::Error for SshError {}

/// Runs remote scripts: the system `ssh` ([`Ssh`]) on the desktop, an in-process ssh session's
/// exec channels in the iOS app.
pub trait RemoteExec {
    /// Runs `script` remotely (see [`remote_command`]) and returns its stdout. `input` is
    /// written to its stdin.
    fn run(
        &self,
        script: &str,
        args: &[&str],
        input: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<String, SshError>;
}

impl RemoteExec for Ssh {
    fn run(
        &self,
        script: &str,
        args: &[&str],
        input: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<String, SshError> {
        Ssh::run(self, script, args, input, timeout)
    }
}

/// The remote command line for `script` with `args`: `sh -c '<script>' thurm '<arg>'...`.
pub fn remote_command(script: &str, args: &[&str]) -> Result<String, String> {
    let mut line = format!("sh -c {} thurm", quote(script)?);
    for a in args {
        line.push(' ');
        line.push_str(&quote(a)?);
    }
    Ok(line)
}

/// Configured SSH agent selection for [`Ssh`] invocations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshAgentConfig {
    pub agent: thurm_config::SshAgent,
    pub custom_socket: String,
}

/// Formats `-o IdentityAgent="..."` for OpenSSH, validating against injection characters and
/// escaping `%` as `%%` so OpenSSH does not expand `%` tokens in the socket path.
pub fn format_identity_agent_option(path: &Path) -> Result<String, String> {
    let raw = path
        .to_str()
        .ok_or_else(|| "SSH agent socket path is not valid UTF-8".to_owned())?;
    thurm_config::validate_concrete_socket_str(raw)?;
    let escaped = raw.replace('%', "%%");
    Ok(format!("IdentityAgent=\"{escaped}\""))
}

/// How to run ssh for one `[[remote]]` host.
#[derive(Debug, Clone)]
pub struct Ssh {
    /// The destination as given in the config (alias, `user@host` or `ssh://user@host:port`).
    pub target: String,
    /// `-F` file: includes the user's and the system's config, adds nothing.
    pub config: PathBuf,
    /// `ssh` executable.
    pub program: PathBuf,
    /// Extra options placed before the hardening (tests: identity, known hosts, port).
    pub extra: Vec<String>,
    /// Configured SSH agent override (`System` leaves `$SSH_AUTH_SOCK` / `~/.ssh/config` intact).
    pub ssh_agent: SshAgentConfig,
}

impl Ssh {
    pub fn new(target: &str) -> Result<Ssh, String> {
        validate_target(target)?;
        Ok(Ssh {
            target: target.to_owned(),
            config: generated_config_path(),
            program: PathBuf::from(std::env::var_os("THURM_SSH").unwrap_or_else(|| "ssh".into())),
            extra: std::env::var("THURM_SSH_OPTIONS")
                .ok()
                .map(|s| s.split_whitespace().map(str::to_owned).collect())
                .unwrap_or_default(),
            ssh_agent: SshAgentConfig::default(),
        })
    }

    /// Configures the SSH agent selector (`System` preserves OpenSSH defaults).
    pub fn with_ssh_agent(
        mut self,
        agent: thurm_config::SshAgent,
        custom_socket: impl Into<String>,
    ) -> Self {
        self.ssh_agent = SshAgentConfig {
            agent,
            custom_socket: custom_socket.into(),
        };
        self
    }

    /// Options every invocation carries. Explicit `-o` options win over the config files
    /// (ssh takes the first value it sees), so these hold whatever the user's Host blocks say.
    ///
    /// Fails closed when a non-`System` SSH agent is selected and its socket cannot be resolved
    /// or verified.
    pub fn try_base_args(&self) -> Result<Vec<String>, String> {
        self.try_base_args_with_connect_timeout(15)
    }

    fn try_base_args_with_connect_timeout(
        &self,
        connect_timeout_secs: u64,
    ) -> Result<Vec<String>, String> {
        let mut a = vec!["-F".to_owned(), self.config.display().to_string()];
        a.extend(self.extra.iter().cloned());
        if self.ssh_agent.agent != thurm_config::SshAgent::System {
            let sock = thurm_config::resolve_ssh_agent(
                self.ssh_agent.agent,
                &self.ssh_agent.custom_socket,
            )
            .map_err(|e| e.to_string())?;
            a.push("-o".into());
            a.push(format_identity_agent_option(&sock)?);
        }
        let connect_timeout = format!("ConnectTimeout={}", connect_timeout_secs.max(1));
        for o in [
            "BatchMode=yes",
            "ForwardAgent=no",
            "ForwardX11=no",
            "ForwardX11Trusted=no",
            "PermitLocalCommand=no",
            "ControlMaster=no",
            "ControlPath=none",
            // A Host block's `RemoteCommand` (`tmux new -A`) can't be combined with the
            // commands Thurm runs ("Cannot execute command-line and remote command").
            "RemoteCommand=none",
            "ServerAliveInterval=10",
            "ServerAliveCountMax=2",
            connect_timeout.as_str(),
        ] {
            a.push("-o".into());
            a.push(o.into());
        }
        Ok(a)
    }

    /// `ssh ... -T host sh -c '<script>' thurm '<arg>'...`, no forwarding of any kind.
    pub fn command(&self, script: &str, args: &[&str]) -> Result<Command, String> {
        let line = remote_command(script, args)?;
        let mut cmd = Command::new(&self.program);
        cmd.args(self.try_base_args()?)
            // A command connection forwards nothing, not even what the user's config asks for.
            .args(["-o", "ClearAllForwardings=yes", "-T"])
            .arg(&self.target)
            .arg(line);
        Ok(cmd)
    }

    /// `ssh … -t host sh -c '<script>' thurm` as an argument vector, for running `script` in a
    /// terminal on this machine (a sudo password, a browser sign-in). Forwards nothing either.
    pub fn interactive_argv(&self, script: &str) -> Result<Vec<String>, String> {
        let mut argv = vec![self.program.display().to_string()];
        argv.extend(self.try_base_args()?);
        argv.extend(["-o", "ClearAllForwardings=yes", "-t"].map(str::to_owned));
        argv.push(self.target.clone());
        argv.push(format!("sh -c {} thurm", quote(script)?));
        Ok(argv)
    }

    /// Runs `script` remotely and returns its stdout. `input` is written to its stdin.
    pub fn run(
        &self,
        script: &str,
        args: &[&str],
        input: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<String, SshError> {
        let mut cmd = self
            .command(script, args)
            .map_err(|e| SshError::Attention(e.to_string()))?;
        run_command(&mut cmd, input, timeout)
    }

    /// Like [`Ssh::run`], aborting promptly and killing the child `ssh` process when `cancel`
    /// becomes `true`.
    pub fn run_cancellable(
        &self,
        script: &str,
        args: &[&str],
        input: Option<&[u8]>,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<String, SshError> {
        let mut cmd = self
            .command(script, args)
            .map_err(|e| SshError::Attention(e.to_string()))?;
        run_command_cancellable(&mut cmd, input, timeout, Some(cancel))
    }

    /// The tunnel: forwards `local` (a Unix socket on this machine) to `remote` (the daemon's
    /// socket there) and nothing else. `ClearAllForwardings` is not used: it drops the `-L`
    /// given on the command line too (checked with OpenSSH 10.5), so [`check_forwards`]
    /// refuses hosts whose config adds remote or dynamic forwards instead. The host's own
    /// `LocalForward`s still come along; without `ExitOnForwardFailure` a port one of them
    /// can't bind is a warning, not a tunnel that fails forever (the tunnel is up once its
    /// socket answers).
    pub fn try_tunnel_command(&self, local: &Path, remote: &str) -> Result<Command, String> {
        self.try_tunnel_command_with_timeout(local, remote, None)
    }

    /// Like [`Ssh::try_tunnel_command`], optionally overriding OpenSSH's `ConnectTimeout`
    /// (which bounds TCP connect and SSH banner exchange before userauth/agent signing).
    pub fn try_tunnel_command_with_timeout(
        &self,
        local: &Path,
        remote: &str,
        connect_timeout_secs: Option<u64>,
    ) -> Result<Command, String> {
        self.try_tunnel_command_inner(local, remote, connect_timeout_secs, true)
    }

    /// Temporary administrative SSH tunnel command for short-lived pairing/status/revocation
    /// sessions. Places `StreamLocalBindUnlink=no` and `ExitOnForwardFailure=no` BEFORE `-F` and
    /// `self.extra` so OpenSSH's first-match-wins precedence ensures:
    /// - an inherited Unix-socket `LocalForward` from the host's SSH config never unlinks a live
    ///   workspace tunnel's listener (the caller removes its own fresh temporary local socket path
    ///   before invoking SSH), and
    /// - an occupied inherited `LocalForward` never aborts the admin tunnel when `Host` config or
    ///   extra options set `ExitOnForwardFailure yes`.
    pub fn try_admin_tunnel_command(&self, local: &Path, remote: &str) -> Result<Command, String> {
        self.try_tunnel_command_inner(local, remote, None, false)
    }

    fn try_tunnel_command_inner(
        &self,
        local: &Path,
        remote: &str,
        connect_timeout_secs: Option<u64>,
        stream_local_bind_unlink: bool,
    ) -> Result<Command, String> {
        let mut cmd = Command::new(&self.program);
        if !stream_local_bind_unlink {
            cmd.args([
                "-o",
                "StreamLocalBindUnlink=no",
                "-o",
                "ExitOnForwardFailure=no",
            ]);
        }
        cmd.args(self.try_base_args_with_connect_timeout(connect_timeout_secs.unwrap_or(15))?)
            .args(["-N", "-T"]);
        if stream_local_bind_unlink {
            cmd.args(["-o", "StreamLocalBindUnlink=yes"]);
        }
        cmd.args([
            "-o",
            "StreamLocalBindMask=0177",
            // Behind the extra options (`THURM_SSH_OPTIONS`), which ssh reads first: a
            // `Compression=yes` there wins.
            "-o",
            "Compression=no",
            "-L",
        ])
        .arg(format!("{}:{remote}", local.display()))
        .arg(&self.target);
        Ok(cmd)
    }

    /// On-demand SSH agent reverse-forward command (`-R remote_sock:local_sock`), keeping
    /// `ForwardAgent=no` so only this explicit socket forward lends the agent.
    pub fn agent_forward_command(
        &self,
        remote_sock: &str,
        local_sock: &Path,
    ) -> Result<Command, String> {
        validate_remote_forward_socket(remote_sock)?;
        let local_str = local_sock
            .to_str()
            .ok_or_else(|| "local SSH agent socket path is not valid UTF-8".to_owned())?;
        thurm_config::validate_concrete_socket_str(local_str)?;
        if local_str.contains(':') {
            return Err("local SSH agent socket path must not contain ':'".into());
        }
        // OpenSSH passes `-R` through `vdollar_percent_expand()`, so `%` in the local socket
        // path must be escaped as `%%` (while `$`, `\`, and unsafe scalars are rejected above).
        let escaped_local = local_str.replace('%', "%%");
        let mut cmd = Command::new(&self.program);
        cmd.args(self.try_base_args()?)
            .args([
                "-N",
                "-T",
                "-o",
                "StreamLocalBindUnlink=yes",
                "-o",
                "StreamLocalBindMask=0177",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "Compression=no",
                "-R",
            ])
            .arg(format!("{remote_sock}:{escaped_local}"))
            .arg(&self.target);
        Ok(cmd)
    }

    /// The effective client config for the host (`ssh -G`), for [`check_forwards`].
    pub fn effective_config(&self) -> Result<String, SshError> {
        self.effective_config_inner(None)
    }

    /// Like [`Ssh::effective_config`], aborting promptly when `cancel` becomes `true`.
    pub fn effective_config_cancellable(&self, cancel: &AtomicBool) -> Result<String, SshError> {
        self.effective_config_inner(Some(cancel))
    }

    fn effective_config_inner(&self, cancel: Option<&AtomicBool>) -> Result<String, SshError> {
        if self.config == generated_config_path() {
            prepare_dir().map_err(|e| SshError::Attention(format!("ssh config: {e}")))?;
        }
        let args = self.try_base_args().map_err(SshError::Attention)?;
        let mut cmd = Command::new(&self.program);
        cmd.args(args).arg("-G").arg("--").arg(&self.target);
        run_command_cancellable(&mut cmd, None, Duration::from_secs(10), cancel)
    }

    /// `GIT_SSH_COMMAND` for git talking to this host with the same hardening.
    pub fn try_git_ssh_command(&self) -> Result<String, String> {
        let mut parts = vec![shell_word(&self.program.display().to_string())];
        parts.extend(self.try_base_args()?.iter().map(|a| shell_word(a)));
        parts.push("-o".into());
        parts.push("ClearAllForwardings=yes".into());
        Ok(parts.join(" "))
    }

    /// A git URL for `path` (absolute) on this host.
    pub fn git_url(&self, path: &str) -> String {
        if let Some(rest) = self.target.strip_prefix("ssh://") {
            let authority = rest.split('/').next().unwrap_or(rest);
            format!("ssh://{authority}{path}")
        } else {
            format!("{}:{path}", self.target)
        }
    }
}

/// Validates a remote Unix socket path before passing it to OpenSSH `-R`: strict ASCII
/// path allowlist (`/._-+@` + alphanumerics), no `..` or `.` components, and no `%`/`$`/`\`.
pub fn validate_remote_forward_socket(path: &str) -> Result<(), String> {
    if !path.starts_with('/') {
        return Err(format!(
            "remote SSH agent socket path {path:?} must be absolute"
        ));
    }
    if !path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | '@'))
    {
        return Err(format!(
            "remote SSH agent socket path {path:?} contains disallowed characters"
        ));
    }
    let mut comps = Path::new(path).components();
    if comps.next() != Some(Component::RootDir) {
        return Err(format!(
            "remote SSH agent socket path {path:?} must be absolute"
        ));
    }
    let mut has_file = false;
    for comp in comps {
        match comp {
            Component::Normal(_) => has_file = true,
            _ => {
                return Err(format!(
                    "remote SSH agent socket path {path:?} must not contain '.' or '..' components"
                ));
            }
        }
    }
    if !has_file {
        return Err(format!(
            "remote SSH agent socket path {path:?} must point to a socket file"
        ));
    }
    Ok(())
}

/// Rejects destinations ssh would take as an option, or that are not one word.
pub fn validate_target(target: &str) -> Result<(), String> {
    if target.is_empty() {
        return Err("empty ssh target".into());
    }
    if target.starts_with('-') {
        return Err(format!("ssh target {target:?} must not start with '-'"));
    }
    if target
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\'' || c == '\\')
    {
        return Err(format!(
            "ssh target {target:?} contains unsupported characters"
        ));
    }
    Ok(())
}

/// Forwardings the host's config would add to the tunnel. A remote (`-R`) or dynamic
/// (`-D`) forward would let the remote host reach into this Mac, so such hosts are refused.
pub fn check_forwards(effective: &str) -> Result<(), String> {
    let bad: Vec<&str> = effective
        .lines()
        .filter(|l| {
            let key = l
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            key == "remoteforward" || key == "dynamicforward"
        })
        .collect();
    if bad.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the ssh config for this host sets up forwards Thurm does not allow ({}); \
             remove RemoteForward/DynamicForward from its Host block",
            bad.join(", ")
        ))
    }
}

/// `'…'`, refusing what could break out of single quotes in any login shell.
pub fn quote(s: &str) -> Result<String, String> {
    if s.contains('\'') || s.contains('\\') || s.contains('\0') {
        return Err(format!(
            "cannot pass {s:?} to a remote shell (quotes and backslashes are not supported)"
        ));
    }
    Ok(format!("'{s}'"))
}

/// A word for a POSIX shell (`GIT_SSH_COMMAND` is run by `sh`).
fn shell_word(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// `<remote dir>/ssh_config`.
pub fn generated_config_path() -> PathBuf {
    thurm_config::remote_dir().join("ssh_config")
}

/// The config every Thurm ssh reads (`-F`): the user's and the system's, nothing of its own,
/// so Host blocks, ProxyJump and the 1Password `IdentityAgent` apply as usual.
pub fn generated_config() -> String {
    let home = dirs_home();
    format!(
        "# Written by Thurm for its ssh connections to remote workspaces.\n\
         Include \"{}/.ssh/config\"\n\
         Include /etc/ssh/ssh_config\n",
        home.display()
    )
}

/// Creates the remote directory (0700) and the generated ssh config.
pub fn prepare_dir() -> std::io::Result<PathBuf> {
    prepare_dir_in(&thurm_config::remote_dir())
}

/// Like [`prepare_dir`], rooted at `dir`.
pub fn prepare_dir_in(dir: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let path = dir.join("ssh_config");
    let want = generated_config();
    if std::fs::read_to_string(&path).ok().as_deref() != Some(want.as_str()) {
        std::fs::write(&path, want)?;
    }
    Ok(dir.to_path_buf())
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Runs a prepared ssh command with a deadline; stdout on success.
pub fn run_command(
    cmd: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<String, SshError> {
    run_command_cancellable(cmd, input, timeout, None)
}

fn kill_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        if pid > 1 && pid <= libc::pid_t::MAX as u32 {
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_command_cancellable(
    cmd: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<String, SshError> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(SshError::Transient("cancelled".into()));
    }
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| SshError::Attention(format!("cannot run ssh: {e}")))?;
    let stdin = child.stdin.take();
    let data = input.map(<[u8]>::to_vec);
    let writer = std::thread::spawn(move || {
        if let (Some(mut w), Some(d)) = (stdin, data) {
            let _ = w.write_all(&d);
        }
    });
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let out_t = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out.read_to_end(&mut v);
        v
    });
    let err_t = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err.read_to_end(&mut v);
        v
    });
    let deadline = Instant::now() + timeout;
    let mut poll_delay = Duration::from_millis(1);
    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            kill_process_group(&mut child);
            let _ = writer.join();
            let _ = out_t.join();
            let _ = err_t.join();
            return Err(SshError::Transient("cancelled".into()));
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                let Some(rem) = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|d| !d.is_zero())
                else {
                    kill_process_group(&mut child);
                    let _ = writer.join();
                    let _ = out_t.join();
                    let _ = err_t.join();
                    return Err(SshError::Transient(format!(
                        "ssh did not finish within {} s",
                        timeout.as_secs()
                    )));
                };
                std::thread::sleep(poll_delay.min(rem));
                poll_delay = match poll_delay.as_millis() {
                    1 => Duration::from_millis(2),
                    2 => Duration::from_millis(5),
                    _ => Duration::from_millis(10),
                };
            }
            Err(e) => {
                kill_process_group(&mut child);
                let _ = writer.join();
                let _ = out_t.join();
                let _ = err_t.join();
                return Err(SshError::Transient(e.to_string()));
            }
        }
    };
    let _ = writer.join();
    let stdout = String::from_utf8_lossy(&out_t.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
    match status.code() {
        Some(0) => Ok(stdout),
        Some(255) => Err(classify(&stderr)),
        Some(code) => Err(SshError::Remote { code, stderr }),
        None => Err(SshError::Transient("ssh was killed".into())),
    }
}

/// ssh's own failure (exit 255): does it need the user, or will it pass?
pub fn classify(stderr: &str) -> SshError {
    let text = last_lines(stderr, 4);
    let lower = stderr.to_ascii_lowercase();
    let attention = [
        "permission denied",
        "host key verification failed",
        "no matching host key",
        "remote host identification has changed",
        "passphrase",
        "password",
        "verification code",
        "bad configuration option",
        "bad local forwarding",
        "unsupported channel type",
        "administratively prohibited",
        "too many authentication failures",
        "tailscale ssh requires an additional check",
        "no such identity",
        "check the ssh config",
        "cannot execute command-line and remote command",
    ];
    let message = if text.is_empty() {
        "ssh failed without saying why".to_owned()
    } else {
        text
    };
    if attention.iter().any(|a| lower.contains(a)) {
        let hint = if lower.contains("host key verification failed")
            || lower.contains("identification has changed")
        {
            "\nConnect once with `ssh <host>` in a terminal to check and add the host key."
        } else if lower.contains("unsupported channel type")
            || lower.contains("administratively prohibited")
        {
            "\nThe ssh server refused to forward a Unix socket (Tailscale SSH before 1.98 cannot; \
             use a regular sshd over the tailnet, and AllowStreamLocalForwarding yes)."
        } else if lower.contains("permission denied") || lower.contains("passphrase") {
            "\nThurm connects without prompting (BatchMode): use a key in an agent (the \
             1Password SSH agent works), then retry."
        } else {
            ""
        };
        SshError::Attention(format!("{message}{hint}"))
    } else {
        SshError::Transient(message)
    }
}

fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("Warning: Permanently added"))
        .collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_command_line_quotes_safely() {
        let ssh = Ssh {
            target: "devbox".into(),
            config: "/c".into(),
            program: "ssh".into(),
            extra: vec![],
            ssh_agent: SshAgentConfig::default(),
        };
        let cmd = ssh.command("echo \"$1\"", &["a b"]).unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.last().unwrap(), "sh -c 'echo \"$1\"' thurm 'a b'");
        assert!(args.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
        assert!(args.windows(2).any(|w| w == ["-o", "ForwardAgent=no"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["-o", "ClearAllForwardings=yes"])
        );
        assert!(
            !args.iter().any(|a| a.starts_with("IdentityAgent=")),
            "system default must not override ~/.ssh/config IdentityAgent"
        );
        assert!(ssh.command("echo 'x'", &[]).is_err());
        assert!(ssh.command("true", &["a\\b"]).is_err());
    }

    #[test]
    fn tunnel_forwards_one_socket_without_agent_or_x11() {
        let ssh = Ssh {
            target: "me@box".into(),
            config: "/c".into(),
            program: "ssh".into(),
            extra: vec![],
            ssh_agent: SshAgentConfig::default(),
        };
        let args: Vec<String> = ssh
            .try_tunnel_command(Path::new("/l.sock"), "/r.sock")
            .unwrap()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let i = args.iter().position(|a| a == "-L").unwrap();
        assert_eq!(args[i + 1], "/l.sock:/r.sock");
        assert_eq!(args.last().unwrap(), "me@box");
        assert_eq!(args.iter().filter(|a| *a == "-L").count(), 1);
        assert!(
            !args
                .iter()
                .any(|a| a == "-R" || a == "-D" || a == "-A" || a == "-X")
        );
        for o in [
            "BatchMode=yes",
            "ForwardAgent=no",
            "ForwardX11=no",
            "RemoteCommand=none",
        ] {
            assert!(args.windows(2).any(|w| w[0] == "-o" && w[1] == o), "{o}");
        }
        // A LocalForward of the user's that can't bind must not take the tunnel down.
        assert!(!args.iter().any(|a| a.starts_with("ExitOnForwardFailure")));
        // First value wins in ssh: the hardening comes before the destination.
        assert!(args.iter().position(|a| a == "BatchMode=yes").unwrap() < args.len() - 1);
    }

    #[test]
    fn tunnel_disables_compression_unless_extra_options_override() {
        let args = |extra: Vec<String>| -> Vec<String> {
            let ssh = Ssh {
                target: "me@box".into(),
                config: "/c".into(),
                program: "ssh".into(),
                extra,
                ssh_agent: SshAgentConfig::default(),
            };
            ssh.try_tunnel_command(Path::new("/l.sock"), "/r.sock")
                .unwrap()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        assert!(
            args(vec![])
                .windows(2)
                .any(|w| w == ["-o", "Compression=no"])
        );
        // ssh takes the first value: the user's option, placed before this one, wins.
        let user = args(vec!["-o".into(), "Compression=yes".into()]);
        let first = user.iter().position(|a| a == "Compression=yes").unwrap();
        let ours = user.iter().position(|a| a == "Compression=no").unwrap();
        assert!(first < ours);
    }

    #[test]
    fn targets_validated() {
        assert!(validate_target("devbox").is_ok());
        assert!(validate_target("me@devbox.tail1234.ts.net").is_ok());
        assert!(validate_target("ssh://me@devbox:2222").is_ok());
        assert!(validate_target("-oProxyCommand=evil").is_err());
        assert!(validate_target("a b").is_err());
        assert!(validate_target("").is_err());
    }

    #[test]
    fn git_urls() {
        let mut ssh = Ssh::new("me@box").unwrap();
        assert_eq!(ssh.git_url("/home/me/m.git"), "me@box:/home/me/m.git");
        ssh.target = "ssh://me@box:2222".into();
        assert_eq!(
            ssh.git_url("/home/me/m.git"),
            "ssh://me@box:2222/home/me/m.git"
        );
        ssh.program = "/usr/bin/ssh".into();
        assert!(ssh.try_git_ssh_command().unwrap().starts_with("/usr/bin/ssh -F "));
    }

    #[test]
    fn identity_agent_escapes_percent_quotes_and_rejects_bad_paths() {
        assert_eq!(
            format_identity_agent_option(Path::new("/tmp/100%/agent sock.sock")).unwrap(),
            "IdentityAgent=\"/tmp/100%%/agent sock.sock\""
        );
        for bad in [
            "/tmp/bad\"quote.sock",
            "/tmp/bad\nline.sock",
            "/tmp/${AWS_SECRET_ACCESS_KEY}/agent.sock",
            "/tmp/$HOME/agent.sock",
            "/tmp/back\\slash.sock",
            "relative.sock",
        ] {
            assert!(
                format_identity_agent_option(Path::new(bad)).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn custom_ssh_agent_wires_identity_agent_and_agent_forward_command() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let dir = PathBuf::from(format!("/tmp/thurm-ssh-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock = dir.join("100%agent.sock");
        let _listener = UnixListener::bind(&sock).unwrap();
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();

        let ssh = Ssh::new("me@box")
            .unwrap()
            .with_ssh_agent(thurm_config::SshAgent::Custom, sock.to_string_lossy().into_owned());
        let args = ssh.try_base_args().unwrap();
        let expected = format!("IdentityAgent=\"{}\"", sock.display().to_string().replace('%', "%%"));
        assert!(args.windows(2).any(|w| w == ["-o", expected.as_str()]), "{args:?}");

        let fwd = ssh
            .agent_forward_command("/home/me/.cache/thurm/agent/abc.sock", &sock)
            .unwrap();
        let fargs: Vec<String> = fwd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(fargs.windows(2).any(|w| w == ["-o", "ForwardAgent=no"]));
        assert!(fargs.windows(2).any(|w| w == ["-o", "ExitOnForwardFailure=yes"]));
        assert!(fargs.windows(2).any(|w| w == ["-o", "StreamLocalBindMask=0177"]));
        assert!(fargs.windows(2).any(|w| w == ["-o", "StreamLocalBindUnlink=yes"]));
        let expected_local = sock.display().to_string().replace('%', "%%");
        assert!(
            fargs
                .windows(2)
                .any(|w| w[0] == "-R" && w[1] == format!("/home/me/.cache/thurm/agent/abc.sock:{expected_local}")),
            "{fargs:?}"
        );

        // Reject ${VAR}, %, \, spaces, and .. in remote socket path.
        for bad_remote in [
            "/tmp/${AWS_SECRET_ACCESS_KEY}/abc.sock",
            "/tmp/100%/abc.sock",
            "/tmp/a\\b/abc.sock",
            "/tmp/../abc.sock",
            "/tmp/with space/abc.sock",
        ] {
            assert!(
                ssh.agent_forward_command(bad_remote, &sock).is_err(),
                "expected rejection for {bad_remote:?}"
            );
        }

        // Verify with real `ssh -G` when `ssh` is on PATH: 1Password spaces, `%` escaping in
        // both IdentityAgent and `-R`, and single-quote-safe `try_git_ssh_command()`.
        if thurm_config::which("ssh").is_some() {
            let group_dir = dir.join("Group Containers");
            std::fs::create_dir(&group_dir).unwrap();
            std::fs::set_permissions(&group_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            let space_sock = group_dir.join("100%agent.sock");
            let _ls = UnixListener::bind(&space_sock).unwrap();
            std::fs::set_permissions(&space_sock, std::fs::Permissions::from_mode(0o600)).unwrap();

            let empty_cfg = dir.join("empty_ssh_config");
            std::fs::write(&empty_cfg, "").unwrap();
            let mut real_ssh = Ssh::new("me@box")
                .unwrap()
                .with_ssh_agent(thurm_config::SshAgent::Custom, space_sock.to_string_lossy().into_owned());
            real_ssh.config = empty_cfg;

            let eff = real_ssh.effective_config().unwrap();
            let id_line = eff
                .lines()
                .find(|l| l.starts_with("identityagent "))
                .expect("identityagent in ssh -G output");
            assert_eq!(id_line, format!("identityagent {}", space_sock.display()));

            let fwd_g = real_ssh
                .agent_forward_command("/home/me/.cache/thurm/agent/abc.sock", &space_sock)
                .unwrap();
            // Strip `-N` and `-T` and pass `-G` to parse the `-R` line with OpenSSH itself.
            let mut g_args: Vec<String> = fwd_g
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .filter(|a| a != "-N" && a != "-T")
                .collect();
            let target = g_args.pop().unwrap();
            g_args.push("-G".into());
            g_args.push(target);
            let out = Command::new("ssh").args(&g_args).output().unwrap();
            assert!(
                out.status.success(),
                "ssh -G failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let g_stdout = String::from_utf8_lossy(&out.stdout);
            let rf_line = g_stdout
                .lines()
                .find(|l| l.starts_with("remoteforward "))
                .expect("remoteforward in ssh -G output");
            assert_eq!(
                rf_line,
                format!(
                    "remoteforward /home/me/.cache/thurm/agent/abc.sock {}",
                    space_sock.display()
                )
            );

            // `try_git_ssh_command()` with an `IdentityAgent` containing spaces & `%` must parse
            // cleanly when invoked through `sh -c`.
            let git_ssh = real_ssh.try_git_ssh_command().unwrap();
            let sh_out = Command::new("sh")
                .arg("-c")
                .arg(format!("{git_ssh} -G me@box"))
                .output()
                .unwrap();
            assert!(
                sh_out.status.success(),
                "GIT_SSH_COMMAND failed: {}",
                String::from_utf8_lossy(&sh_out.stderr)
            );
            let sh_stdout = String::from_utf8_lossy(&sh_out.stdout);
            assert!(
                sh_stdout
                    .lines()
                    .any(|l| l == format!("identityagent {}", space_sock.display())),
                "{sh_stdout}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forwards_in_user_config_are_refused() {
        assert!(check_forwards("user me\nhostname box\nlocalforward 8080 [x]:80\n").is_ok());
        assert!(check_forwards("user me\nremoteforward 2222 [localhost]:22\n").is_err());
        assert!(check_forwards("dynamicforward 1080\n").is_err());
    }

    #[test]
    fn ssh_failures_classified() {
        assert!(matches!(
            classify("me@box: Permission denied (publickey)."),
            SshError::Attention(m) if m.contains("BatchMode")
        ));
        assert!(matches!(
            classify("Host key verification failed."),
            SshError::Attention(m) if m.contains("ssh <host>")
        ));
        assert!(matches!(
            classify("ssh: connect to host box port 22: Connection refused"),
            SshError::Transient(_)
        ));
        assert!(matches!(
            classify("channel 2: open failed: unknown channel type: unsupported channel type"),
            SshError::Attention(m) if m.contains("Tailscale")
        ));
        assert!(matches!(
            classify("ssh: Could not resolve hostname devbox: nodename nor servname provided, or not known"),
            SshError::Transient(_)
        ));
    }

    #[test]
    fn admin_tunnel_disables_stream_local_bind_unlink_while_workspace_tunnel_keeps_it() {
        let dir = std::env::temp_dir().join(format!("tp-adm-ssh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("ssh_config");
        std::fs::write(
            &cfg,
            "Host box\n  HostName 127.0.0.1\n  User me\n  StreamLocalBindUnlink yes\n  ExitOnForwardFailure yes\n  LocalForward /tmp/live-workspace-fwd.sock /tmp/remote-fwd.sock\n",
        )
        .unwrap();

        let mut ssh = Ssh::new("box").unwrap();
        ssh.config = cfg;
        ssh.extra = vec![
            "-o".into(),
            "StreamLocalBindUnlink=yes".into(),
            "-o".into(),
            "ExitOnForwardFailure=yes".into(),
        ];
        let local = Path::new("/tmp/admin-probe.sock");
        let remote = "/run/user/1000/thurm.sock";

        let admin_cmd = ssh.try_admin_tunnel_command(local, remote).unwrap();
        let admin_args: Vec<String> = admin_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let unlink_no_idx = admin_args
            .iter()
            .position(|a| a == "StreamLocalBindUnlink=no")
            .expect("admin tunnel must set StreamLocalBindUnlink=no");
        let exit_no_idx = admin_args
            .iter()
            .position(|a| a == "ExitOnForwardFailure=no")
            .expect("admin tunnel must set ExitOnForwardFailure=no");
        let extra_unlink_yes_idx = admin_args
            .iter()
            .position(|a| a == "StreamLocalBindUnlink=yes")
            .expect("extra options remain present after early overrides");
        let extra_exit_yes_idx = admin_args
            .iter()
            .position(|a| a == "ExitOnForwardFailure=yes")
            .expect("extra options remain present after early overrides");
        assert!(
            unlink_no_idx < extra_unlink_yes_idx,
            "StreamLocalBindUnlink=no must precede extra options: {admin_args:?}"
        );
        assert!(
            exit_no_idx < extra_exit_yes_idx,
            "ExitOnForwardFailure=no must precede extra options: {admin_args:?}"
        );

        // Verify OpenSSH's own option parser resolves both to `no` despite config + extra options.
        if Command::new("ssh").arg("-V").output().is_ok() {
            let mut g_args = admin_args.clone();
            g_args.insert(0, "-G".into());
            let out = Command::new("ssh").args(&g_args).output().unwrap();
            assert!(
                out.status.success(),
                "ssh -G failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.lines().any(|l| l == "streamlocalbindunlink no"),
                "expected streamlocalbindunlink no in ssh -G output:\n{stdout}"
            );
            assert!(
                stdout.lines().any(|l| l == "exitonforwardfailure no"),
                "expected exitonforwardfailure no in ssh -G output:\n{stdout}"
            );
        }

        // Workspace tunnel keeps its existing behavior (`StreamLocalBindUnlink=yes` and no forced
        // `ExitOnForwardFailure=no`).
        let workspace_cmd = ssh.try_tunnel_command(local, remote).unwrap();
        let workspace_args: Vec<String> = workspace_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            workspace_args
                .iter()
                .any(|a| a == "StreamLocalBindUnlink=yes"),
            "workspace tunnel must keep StreamLocalBindUnlink=yes: {workspace_args:?}"
        );
        assert!(
            !workspace_args
                .iter()
                .any(|a| a == "ExitOnForwardFailure=no"),
            "workspace tunnel must not force ExitOnForwardFailure=no: {workspace_args:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
