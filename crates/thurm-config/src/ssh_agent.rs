//! SSH agent selection and safe Unix socket resolution.

#[cfg(unix)]
use std::path::{Path, PathBuf};

#[cfg(unix)]
use crate::schema::SshAgent;

/// Returns `true` if `c` is a control, line-separator, invisible format, `$`, `\`, or `"` scalar
/// that must never appear in a configured or resolved SSH agent socket path (preventing OpenSSH
/// `${ENV_VAR}` expansion, backslash escapes, and option/line injection).
fn is_unsafe_path_scalar(c: char) -> bool {
    c.is_control()
        || matches!(c, '"' | '$' | '\\')
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0001}'
                | '\u{E0020}'..='\u{E007F}'
        )
}

/// Validates a configured `ssh_agent_socket` string purely (side-effect free, safe on `wasm32`).
///
/// Empty string is allowed (meaning unset). Non-empty values must be an absolute path (`/…`) or
/// start with `~/`, and must not contain NUL, `\r`, `\n`, quotes (`"`), control scalars, or
/// invisible/format scalars.
pub fn validate_ssh_agent_socket_str(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Ok(());
    }
    if path.chars().any(is_unsafe_path_scalar) {
        return Err("ssh_agent_socket contains unsafe control, quote, or format characters".into());
    }
    if !path.starts_with('/') && !path.starts_with("~/") {
        return Err(format!(
            "ssh_agent_socket {path:?} must be an absolute path or start with '~/'"
        ));
    }
    if path == "~/" || path == "/" {
        return Err(format!(
            "ssh_agent_socket {path:?} must point to a socket file, not a root directory"
        ));
    }
    if let Some(rest) = path.strip_prefix("~/")
        && rest.starts_with('/')
    {
        return Err(format!(
            "ssh_agent_socket {path:?} must not contain leading '/' after '~/'"
        ));
    }
    Ok(())
}

/// Validates a resolved/concrete Unix socket path string (must be non-empty, absolute, and free of
/// unsafe characters).
pub fn validate_concrete_socket_str(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("SSH agent socket path is empty".into());
    }
    if path.chars().any(is_unsafe_path_scalar) {
        return Err("SSH agent socket path contains unsafe control, quote, or format characters".into());
    }
    if !path.starts_with('/') {
        return Err(format!(
            "SSH agent socket path {path:?} must be an absolute path"
        ));
    }
    Ok(())
}

/// Environment snapshot used to resolve SSH agent candidate paths deterministically.
#[cfg(unix)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshAgentEnv {
    pub home: Option<PathBuf>,
    pub xdg_runtime_dir: Option<PathBuf>,
    pub ssh_auth_sock: Option<String>,
}

#[cfg(unix)]
impl SshAgentEnv {
    /// Reads `HOME`, `XDG_RUNTIME_DIR`, and `SSH_AUTH_SOCK` from the current process environment.
    /// Non-absolute `XDG_RUNTIME_DIR` values are ignored per the XDG Base Directory spec.
    pub fn from_process() -> Self {
        Self {
            home: dirs::home_dir().or_else(|| std::env::var_os("HOME").map(PathBuf::from)),
            xdg_runtime_dir: std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.is_absolute()),
            ssh_auth_sock: std::env::var("SSH_AUTH_SOCK")
                .ok()
                .filter(|v| !v.is_empty()),
        }
    }
}

/// Error returned when resolving or verifying an SSH agent Unix socket.
#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SshAgentError {
    /// No socket is configured (`system` with unset `SSH_AUTH_SOCK`, or `custom` with empty path).
    NotConfigured(String),
    /// The socket path itself failed syntax/character validation.
    InvalidPath(String),
    /// No candidate socket exists on disk.
    NotFound {
        candidate: Option<PathBuf>,
        message: String,
    },
    /// A file/socket exists at the path, but failed type, ownership, or permission verification.
    Unsafe { path: PathBuf, reason: String },
}

#[cfg(unix)]
impl std::fmt::Display for SshAgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured(msg) | Self::InvalidPath(msg) => f.write_str(msg),
            Self::NotFound { message, .. } => f.write_str(message),
            Self::Unsafe { path, reason } => {
                write!(f, "SSH agent socket {} is unsafe: {reason}", path.display())
            }
        }
    }
}

#[cfg(unix)]
impl std::error::Error for SshAgentError {}

/// Expands `custom_socket` against `env.home` (when starting with `~/`), validating both input
/// and expanded path.
#[cfg(unix)]
pub fn expand_custom_socket_with_env(
    custom_socket: &str,
    env: &SshAgentEnv,
) -> Result<PathBuf, SshAgentError> {
    if custom_socket.is_empty() {
        return Err(SshAgentError::NotConfigured(
            "ssh_agent is set to \"custom\", but ssh_agent_socket is empty".into(),
        ));
    }
    validate_ssh_agent_socket_str(custom_socket).map_err(SshAgentError::InvalidPath)?;
    let expanded = if let Some(rest) = custom_socket.strip_prefix("~/") {
        let home = env.home.as_ref().ok_or_else(|| {
            SshAgentError::InvalidPath("cannot expand '~/' in ssh_agent_socket: HOME is unset".into())
        })?;
        home.join(rest)
    } else {
        PathBuf::from(custom_socket)
    };
    let s = expanded
        .to_str()
        .ok_or_else(|| SshAgentError::InvalidPath("ssh_agent_socket is not valid UTF-8".into()))?;
    validate_concrete_socket_str(s).map_err(SshAgentError::InvalidPath)?;
    Ok(expanded)
}

/// Ordered candidate socket paths for `agent` under `env`.
#[cfg(unix)]
pub fn ssh_agent_candidates(
    agent: SshAgent,
    custom_socket: &str,
    env: &SshAgentEnv,
) -> Result<Vec<PathBuf>, SshAgentError> {
    let mut out = Vec::new();
    let push_valid = |out: &mut Vec<PathBuf>, p: PathBuf| -> Result<(), SshAgentError> {
        let s = p.to_str().ok_or_else(|| {
            SshAgentError::InvalidPath("candidate SSH agent path is not valid UTF-8".into())
        })?;
        validate_concrete_socket_str(s).map_err(SshAgentError::InvalidPath)?;
        out.push(p);
        Ok(())
    };
    match agent {
        SshAgent::System => {
            if let Some(sock) = &env.ssh_auth_sock {
                push_valid(&mut out, PathBuf::from(sock))?;
            }
        }
        SshAgent::OnePassword => {
            if let Some(home) = &env.home {
                #[cfg(target_os = "macos")]
                push_valid(
                    &mut out,
                    home.join("Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock"),
                )?;
                #[cfg(not(target_os = "macos"))]
                push_valid(&mut out, home.join(".1password/agent.sock"))?;
            }
        }
        SshAgent::Secretive => {
            #[cfg(target_os = "macos")]
            if let Some(home) = &env.home {
                push_valid(
                    &mut out,
                    home.join("Library/Containers/com.maxgoedjen.Secretive.SecretAgent/Data/socket.ssh"),
                )?;
            }
        }
        SshAgent::Bitwarden => {
            if let Some(home) = &env.home {
                #[cfg(target_os = "macos")]
                push_valid(
                    &mut out,
                    home.join("Library/Containers/com.bitwarden.desktop/Data/.bitwarden-ssh-agent.sock"),
                )?;
                push_valid(&mut out, home.join(".bitwarden-ssh-agent.sock"))?;
            }
        }
        SshAgent::YubikeyAgent => {
            #[cfg(target_os = "macos")]
            {
                push_valid(&mut out, PathBuf::from("/opt/homebrew/var/run/yubikey-agent.sock"))?;
                push_valid(&mut out, PathBuf::from("/usr/local/var/run/yubikey-agent.sock"))?;
            }
            if let Some(xdg) = env.xdg_runtime_dir.as_ref().filter(|p| p.is_absolute()) {
                push_valid(&mut out, xdg.join("yubikey-agent/yubikey-agent.sock"))?;
                push_valid(&mut out, xdg.join("yubikey-agent.sock"))?;
            }
        }
        SshAgent::GpgAgent => {
            if let Some(xdg) = env.xdg_runtime_dir.as_ref().filter(|p| p.is_absolute()) {
                push_valid(&mut out, xdg.join("gnupg/S.gpg-agent.ssh"))?;
            }
            if let Some(home) = &env.home {
                push_valid(&mut out, home.join(".gnupg/S.gpg-agent.ssh"))?;
            }
        }
        SshAgent::Custom => {
            out.push(expand_custom_socket_with_env(custom_socket, env)?);
        }
    }
    Ok(out)
}

/// Verifies that `path` exists, traverses only safe ancestor directories and symlinks owned by
/// the current user or root, and resolves to a Unix domain socket owned by the current effective
/// UID with safe permissions.
#[cfg(unix)]
pub fn verify_ssh_agent_socket(path: &Path) -> Result<PathBuf, SshAgentError> {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::path::Component;

    const MAX_SYMLINK_HOPS: usize = 32;

    let raw_str = path.to_str().ok_or_else(|| {
        SshAgentError::InvalidPath("SSH agent socket path is not valid UTF-8".into())
    })?;
    validate_concrete_socket_str(raw_str).map_err(SshAgentError::InvalidPath)?;

    let euid = unsafe { libc::geteuid() };
    let mut pending: VecDeque<OsString> = VecDeque::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => pending.push_back(OsString::from("..")),
            Component::Normal(s) => pending.push_back(s.to_os_string()),
            Component::Prefix(_) => {
                return Err(SshAgentError::InvalidPath(
                    "SSH agent socket path contains unsupported prefix".into(),
                ));
            }
        }
    }

    let mut cur = PathBuf::from("/");
    let mut hops = 0usize;
    while let Some(comp) = pending.pop_front() {
        if comp == "." {
            continue;
        }
        if comp == ".." {
            cur.pop();
            continue;
        }
        cur.push(&comp);
        let lmeta = match std::fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(SshAgentError::NotFound {
                    candidate: Some(path.to_path_buf()),
                    message: format!("SSH agent socket not found at {}", path.display()),
                });
            }
            Err(e) => {
                return Err(SshAgentError::Unsafe {
                    path: cur,
                    reason: format!("cannot inspect path component: {e}"),
                });
            }
        };

        if lmeta.file_type().is_symlink() {
            // Allow symlinks owned by the current user or root (e.g. macOS /tmp -> private/tmp).
            if lmeta.uid() != euid && lmeta.uid() != 0 {
                return Err(SshAgentError::Unsafe {
                    path: cur,
                    reason: format!(
                        "symlink is owned by uid {}, expected current uid {euid} or root",
                        lmeta.uid()
                    ),
                });
            }
            hops += 1;
            if hops > MAX_SYMLINK_HOPS {
                return Err(SshAgentError::Unsafe {
                    path: cur,
                    reason: "too many symlink hops".into(),
                });
            }
            let target = std::fs::read_link(&cur).map_err(|e| SshAgentError::Unsafe {
                path: cur.clone(),
                reason: format!("cannot read symlink: {e}"),
            })?;
            let target_str = target.to_str().ok_or_else(|| {
                SshAgentError::InvalidPath("symlink target is not valid UTF-8".into())
            })?;
            if target_str.is_empty() || target_str.chars().any(is_unsafe_path_scalar) {
                return Err(SshAgentError::InvalidPath(
                    "symlink target contains unsafe characters".into(),
                ));
            }
            let is_abs = target.is_absolute();
            if is_abs {
                cur = PathBuf::from("/");
            } else {
                cur.pop();
            }
            let mut target_comps = Vec::new();
            for tc in target.components() {
                match tc {
                    Component::RootDir | Component::CurDir => {}
                    Component::ParentDir => target_comps.push(OsString::from("..")),
                    Component::Normal(s) => target_comps.push(s.to_os_string()),
                    Component::Prefix(_) => {
                        return Err(SshAgentError::InvalidPath(
                            "symlink target contains unsupported prefix".into(),
                        ));
                    }
                }
            }
            for tc in target_comps.into_iter().rev() {
                pending.push_front(tc);
            }
            continue;
        }

        if !pending.is_empty() {
            if !lmeta.file_type().is_dir() {
                return Err(SshAgentError::Unsafe {
                    path: cur,
                    reason: "ancestor path component is not a directory".into(),
                });
            }
            if lmeta.uid() != euid && lmeta.uid() != 0 {
                return Err(SshAgentError::Unsafe {
                    path: cur,
                    reason: format!(
                        "ancestor directory is owned by uid {}, expected current uid {euid} or root",
                        lmeta.uid()
                    ),
                });
            }
            let mode = lmeta.permissions().mode() & 0o7777;
            // Reject world-writable ancestor directories lacking the sticky bit (0o1000), while
            // still permitting sticky shared dirs (/tmp 0o1777) and group-writable dirs (/opt/homebrew/var 0o775).
            if (mode & 0o002) != 0 && (mode & 0o1000) == 0 {
                return Err(SshAgentError::Unsafe {
                    path: cur,
                    reason: format!(
                        "ancestor directory has world-writable non-sticky permissions ({mode:04o})"
                    ),
                });
            }
        }
    }

    let resolved = cur;
    let resolved_str = resolved.to_str().ok_or_else(|| {
        SshAgentError::InvalidPath("resolved SSH agent socket path is not valid UTF-8".into())
    })?;
    validate_concrete_socket_str(resolved_str).map_err(SshAgentError::InvalidPath)?;

    let meta = std::fs::symlink_metadata(&resolved).map_err(|e| SshAgentError::Unsafe {
        path: resolved.clone(),
        reason: format!("cannot inspect resolved socket: {e}"),
    })?;

    if !meta.file_type().is_socket() {
        return Err(SshAgentError::Unsafe {
            path: resolved,
            reason: "path is not a Unix domain socket".into(),
        });
    }
    if meta.uid() != euid {
        return Err(SshAgentError::Unsafe {
            path: resolved,
            reason: format!(
                "socket is owned by uid {}, expected current uid {euid}",
                meta.uid()
            ),
        });
    }

    let mode = meta.permissions().mode() & 0o7777;
    // Connecting to a Unix domain socket requires write permission on the socket (and search
    // permission on parent directories). Normal sockets are 0o600, whereas macOS `launchd`
    // creates `Listeners` with 0o666 inside a strictly private 0o700 user-owned directory.
    // Reject group/world write bits unless the immediate parent directory is a real directory
    // owned by `euid` with `0o077 == 0` (no group or world read/write/traverse).
    if mode & 0o022 != 0 {
        let parent_private = resolved
            .parent()
            .and_then(|p| std::fs::symlink_metadata(p).ok())
            .is_some_and(|pm| {
                pm.file_type().is_dir()
                    && pm.uid() == euid
                    && (pm.permissions().mode() & 0o077 == 0)
            });
        if !parent_private {
            return Err(SshAgentError::Unsafe {
                path: resolved,
                reason: format!(
                    "socket permissions ({mode:04o}) allow group or world write in a non-private directory"
                ),
            });
        }
    }

    Ok(resolved)
}

/// Resolves and verifies the active SSH agent Unix socket using the current process environment.
#[cfg(unix)]
pub fn resolve_ssh_agent(agent: SshAgent, custom_socket: &str) -> Result<PathBuf, SshAgentError> {
    resolve_ssh_agent_with_env(agent, custom_socket, &SshAgentEnv::from_process())
}

/// Resolves and verifies the active SSH agent Unix socket using `env`.
#[cfg(unix)]
pub fn resolve_ssh_agent_with_env(
    agent: SshAgent,
    custom_socket: &str,
    env: &SshAgentEnv,
) -> Result<PathBuf, SshAgentError> {
    let candidates = ssh_agent_candidates(agent, custom_socket, env)?;
    if candidates.is_empty() {
        return match agent {
            SshAgent::System => Err(SshAgentError::NotConfigured(
                "SSH_AUTH_SOCK is not set; configure `ssh_agent` or start an SSH agent".into(),
            )),
            _ => Err(SshAgentError::NotFound {
                candidate: None,
                message: format!(
                    "{} has no standard SSH agent socket path on this platform",
                    agent.label()
                ),
            }),
        };
    }

    let mut first_missing: Option<PathBuf> = None;
    for candidate in candidates {
        match verify_ssh_agent_socket(&candidate) {
            Ok(resolved) => return Ok(resolved),
            Err(SshAgentError::NotFound { candidate: c, .. }) => {
                if first_missing.is_none() {
                    first_missing = c.or(Some(candidate));
                }
            }
            // Fail closed on unsafe/invalid sockets instead of silently falling back.
            Err(e) => return Err(e),
        }
    }

    let message = match &first_missing {
        Some(p) => format!(
            "{} SSH agent socket not found at {}",
            agent.label(),
            p.display()
        ),
        None => format!("{} SSH agent socket not found", agent.label()),
    };
    Err(SshAgentError::NotFound {
        candidate: first_missing,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_str_validation_rejects_injection_and_relative_paths() {
        assert!(validate_ssh_agent_socket_str("").is_ok());
        assert!(validate_ssh_agent_socket_str("/tmp/agent.sock").is_ok());
        assert!(validate_ssh_agent_socket_str("~/Library/Group Containers/agent.sock").is_ok());

        for bad in [
            "relative.sock",
            "./agent.sock",
            "../agent.sock",
            "~",
            "~/",
            "~//agent.sock",
            "/",
            "~other/agent.sock",
            "/tmp/${AWS_SECRET_ACCESS_KEY}/agent.sock",
            "/tmp/$HOME/agent.sock",
            "/tmp/a\\b.sock",
            "/tmp/a\"b.sock",
            "/tmp/a\nb.sock",
            "/tmp/a\rb.sock",
            "/tmp/a\0b.sock",
            "/tmp/a\u{0007}b.sock",
            "/tmp/a\u{200B}b.sock",
            "/tmp/a\u{2028}b.sock",
            "/tmp/a\u{0600}b.sock",
            "/tmp/a\u{FEFF}b.sock",
        ] {
            assert!(
                validate_ssh_agent_socket_str(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[cfg(unix)]
    mod unix_tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        fn test_dir(name: &str) -> PathBuf {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Keep socket paths well under macOS SUN_LEN (104 bytes) by avoiding long temp_dir().
            let dir = PathBuf::from(format!("/tmp/ta-{name}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::canonicalize(dir).unwrap()
        }

        #[test]
        fn provider_candidates_cover_all_seven_modes() {
            let env = SshAgentEnv {
                home: Some(PathBuf::from("/home/alice")),
                xdg_runtime_dir: Some(PathBuf::from("/run/user/1000")),
                ssh_auth_sock: Some("/tmp/sys.sock".into()),
            };

            assert_eq!(
                ssh_agent_candidates(SshAgent::System, "", &env).unwrap(),
                vec![PathBuf::from("/tmp/sys.sock")]
            );
            let one_pw = ssh_agent_candidates(SshAgent::OnePassword, "", &env).unwrap();
            assert_eq!(one_pw.len(), 1);
            #[cfg(target_os = "macos")]
            assert_eq!(
                one_pw[0],
                PathBuf::from("/home/alice/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock")
            );
            #[cfg(not(target_os = "macos"))]
            assert_eq!(one_pw[0], PathBuf::from("/home/alice/.1password/agent.sock"));

            let sec = ssh_agent_candidates(SshAgent::Secretive, "", &env).unwrap();
            #[cfg(target_os = "macos")]
            assert_eq!(
                sec,
                vec![PathBuf::from(
                    "/home/alice/Library/Containers/com.maxgoedjen.Secretive.SecretAgent/Data/socket.ssh"
                )]
            );
            #[cfg(not(target_os = "macos"))]
            assert!(sec.is_empty());

            let bw = ssh_agent_candidates(SshAgent::Bitwarden, "", &env).unwrap();
            #[cfg(target_os = "macos")]
            assert_eq!(
                bw,
                vec![
                    PathBuf::from(
                        "/home/alice/Library/Containers/com.bitwarden.desktop/Data/.bitwarden-ssh-agent.sock"
                    ),
                    PathBuf::from("/home/alice/.bitwarden-ssh-agent.sock"),
                ]
            );
            #[cfg(not(target_os = "macos"))]
            assert_eq!(bw, vec![PathBuf::from("/home/alice/.bitwarden-ssh-agent.sock")]);

            let yk = ssh_agent_candidates(SshAgent::YubikeyAgent, "", &env).unwrap();
            assert!(yk.contains(&PathBuf::from("/run/user/1000/yubikey-agent/yubikey-agent.sock")));
            assert!(yk.contains(&PathBuf::from("/run/user/1000/yubikey-agent.sock")));
            #[cfg(target_os = "macos")]
            assert_eq!(
                yk[0],
                PathBuf::from("/opt/homebrew/var/run/yubikey-agent.sock")
            );

            // Non-absolute XDG_RUNTIME_DIR must be ignored cleanly per XDG spec.
            let rel_xdg = SshAgentEnv {
                home: Some(PathBuf::from("/home/alice")),
                xdg_runtime_dir: Some(PathBuf::from("relative/runtime")),
                ssh_auth_sock: None,
            };
            assert_eq!(
                ssh_agent_candidates(SshAgent::GpgAgent, "", &rel_xdg).unwrap(),
                vec![PathBuf::from("/home/alice/.gnupg/S.gpg-agent.ssh")]
            );
            let yk_rel = ssh_agent_candidates(SshAgent::YubikeyAgent, "", &rel_xdg).unwrap();
            assert!(!yk_rel.iter().any(|p| p.starts_with("relative/runtime")));

            assert_eq!(
                ssh_agent_candidates(SshAgent::GpgAgent, "", &env).unwrap(),
                vec![
                    PathBuf::from("/run/user/1000/gnupg/S.gpg-agent.ssh"),
                    PathBuf::from("/home/alice/.gnupg/S.gpg-agent.ssh"),
                ]
            );

            assert_eq!(
                ssh_agent_candidates(SshAgent::Custom, "~/my/agent.sock", &env).unwrap(),
                vec![PathBuf::from("/home/alice/my/agent.sock")]
            );
            assert!(matches!(
                ssh_agent_candidates(SshAgent::Custom, "", &env),
                Err(SshAgentError::NotConfigured(_))
            ));
        }

        #[test]
        fn verify_accepts_private_socket_and_launchd_private_dir_socket() {
            let root = test_dir("safe");
            let priv_dir = root.join("private");
            std::fs::create_dir(&priv_dir).unwrap();
            std::fs::set_permissions(&priv_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

            let sock_600 = priv_dir.join("agent-600.sock");
            let _l1 = UnixListener::bind(&sock_600).unwrap();
            std::fs::set_permissions(&sock_600, std::fs::Permissions::from_mode(0o600)).unwrap();
            let resolved = verify_ssh_agent_socket(&sock_600).unwrap();
            assert_eq!(resolved, sock_600);

            // macOS launchd style: 0o666 socket inside a 0o700 user-owned directory.
            let sock_666 = priv_dir.join("Listeners");
            let _l2 = UnixListener::bind(&sock_666).unwrap();
            std::fs::set_permissions(&sock_666, std::fs::Permissions::from_mode(0o666)).unwrap();
            assert_eq!(verify_ssh_agent_socket(&sock_666).unwrap(), sock_666);

            // User-owned symlink to a valid socket passes and resolves to target.
            let link = priv_dir.join("link.sock");
            std::os::unix::fs::symlink(&sock_600, &link).unwrap();
            assert_eq!(verify_ssh_agent_socket(&link).unwrap(), sock_600);

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn verify_rejects_regular_files_missing_and_world_writable_in_open_dir() {
            let root = test_dir("unsafe");
            let open_dir = root.join("open");
            std::fs::create_dir(&open_dir).unwrap();
            std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

            // Missing socket.
            assert!(matches!(
                verify_ssh_agent_socket(&open_dir.join("missing.sock")),
                Err(SshAgentError::NotFound { .. })
            ));

            // Regular file is rejected.
            let regular = open_dir.join("not-a-socket");
            std::fs::write(&regular, b"hello").unwrap();
            assert!(matches!(
                verify_ssh_agent_socket(&regular),
                Err(SshAgentError::Unsafe { .. })
            ));

            // Symlink to regular file is rejected.
            let link_to_file = open_dir.join("link-to-file");
            std::os::unix::fs::symlink(&regular, &link_to_file).unwrap();
            assert!(matches!(
                verify_ssh_agent_socket(&link_to_file),
                Err(SshAgentError::Unsafe { .. })
            ));

            // World-writable socket in non-private 0o755 directory is rejected.
            let bad_sock = open_dir.join("world.sock");
            let _l = UnixListener::bind(&bad_sock).unwrap();
            std::fs::set_permissions(&bad_sock, std::fs::Permissions::from_mode(0o666)).unwrap();
            assert!(matches!(
                verify_ssh_agent_socket(&bad_sock),
                Err(SshAgentError::Unsafe { .. })
            ));

            // Group-writable socket in non-private 0o755 directory is also rejected.
            std::fs::set_permissions(&bad_sock, std::fs::Permissions::from_mode(0o620)).unwrap();
            assert!(matches!(
                verify_ssh_agent_socket(&bad_sock),
                Err(SshAgentError::Unsafe { .. })
            ));

            // Owner-only 0o600 socket even in 0o755 directory is safe.
            std::fs::set_permissions(&bad_sock, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(verify_ssh_agent_socket(&bad_sock).unwrap(), bad_sock);

            // Sanity: current uid matches `unsafe { libc::getuid() }`.
            let meta = std::fs::metadata(&bad_sock).unwrap();
            assert_eq!(
                std::os::unix::fs::MetadataExt::uid(&meta),
                unsafe { libc::getuid() }
            );

            // World-writable non-sticky ancestor directory (0o777) must be rejected even if the
            // socket inside a child dir is 0o600.
            let world_anc = root.join("world_anc");
            let child_priv = world_anc.join("priv");
            std::fs::create_dir_all(&child_priv).unwrap();
            std::fs::set_permissions(&child_priv, std::fs::Permissions::from_mode(0o700)).unwrap();
            let nested_sock = child_priv.join("nested.sock");
            let _ln = UnixListener::bind(&nested_sock).unwrap();
            std::fs::set_permissions(&nested_sock, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::set_permissions(&world_anc, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(matches!(
                verify_ssh_agent_socket(&nested_sock),
                Err(SshAgentError::Unsafe { .. })
            ));
            // Restoring sticky bit (0o1777) permits traversal just like /tmp.
            std::fs::set_permissions(&world_anc, std::fs::Permissions::from_mode(0o1777)).unwrap();
            assert_eq!(verify_ssh_agent_socket(&nested_sock).unwrap(), nested_sock);

            // Symlink loop must fail closed with bounded hops.
            let loop_a = root.join("loop_a");
            let loop_b = root.join("loop_b");
            std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
            std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
            assert!(matches!(
                verify_ssh_agent_socket(&loop_a),
                Err(SshAgentError::Unsafe { .. })
            ));

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn resolve_with_env_falls_back_when_missing_but_fails_closed_on_unsafe_primary() {
            let root = test_dir("fallback");
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
            let home = root.join("home");
            std::fs::create_dir_all(&home).unwrap();
            let env = SshAgentEnv {
                home: Some(home.clone()),
                xdg_runtime_dir: Some(root.join("xdg")),
                ssh_auth_sock: None,
            };

            // gpg_agent falls back from missing XDG_RUNTIME_DIR socket to ~/.gnupg/S.gpg-agent.ssh.
            let gnupg = home.join(".gnupg");
            std::fs::create_dir_all(&gnupg).unwrap();
            std::fs::set_permissions(&gnupg, std::fs::Permissions::from_mode(0o700)).unwrap();
            let fallback_sock = gnupg.join("S.gpg-agent.ssh");
            let _l = UnixListener::bind(&fallback_sock).unwrap();
            std::fs::set_permissions(&fallback_sock, std::fs::Permissions::from_mode(0o600))
                .unwrap();

            assert_eq!(
                resolve_ssh_agent_with_env(SshAgent::GpgAgent, "", &env).unwrap(),
                fallback_sock
            );

            // If primary exists as a regular file (unsafe), fail closed instead of falling back!
            let primary_dir = root.join("xdg/gnupg");
            std::fs::create_dir_all(&primary_dir).unwrap();
            std::fs::write(primary_dir.join("S.gpg-agent.ssh"), b"bogus").unwrap();
            assert!(matches!(
                resolve_ssh_agent_with_env(SshAgent::GpgAgent, "", &env),
                Err(SshAgentError::Unsafe { .. })
            ));

            // System with no SSH_AUTH_SOCK returns NotConfigured.
            assert!(matches!(
                resolve_ssh_agent_with_env(SshAgent::System, "", &env),
                Err(SshAgentError::NotConfigured(_))
            ));

            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
