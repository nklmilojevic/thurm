//! Desktop resolution for `mode = "direct"` hosts (`thurm-direct`):
//! - parses `RemoteConfig.host` via [`crate::add::parse_direct_address`]
//! - runs `ssh -G -- <target>` with bounded timeout and rejects `ProxyJump`/`ProxyCommand`
//! - normalizes loopback and Tailscale addresses
//! - verifies pinned `host_keys` or `known_hosts` via `ssh-keygen -F` (no RSA, no certs,
//!   fail-closed `@revoked`)
//! - loads private identity files (`O_NOFOLLOW`, `0o077 == 0`, `<= 64 KiB`, zeroized)
//! - resolves and validates SSH agent sockets via [`thurm_config::verify_ssh_agent_socket`]
//!   (propagating `Unsafe` / `InvalidPath` fail-closed).

use std::ffi::CString;
use std::fmt;
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use sha2::{Digest as _, Sha256};
use thurm_config::{
    Config, DirectTransport, RemoteConfig, RemoteMode, SshAgent, SshAgentEnv, SshAgentError,
    resolve_ssh_agent_with_env, validate_host_key_fingerprint, validate_remote_user,
    verify_ssh_agent_socket,
};
use zeroize::{Zeroize as _, Zeroizing};

use crate::add::parse_direct_address;
use crate::ssh::{generated_config_path, prepare_dir, run_command};
use crate::wireguard::{WireGuardSpec, wireguard_spec_from_config};

const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SUBPROCESS_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_IDENTITY_FILE_BYTES: usize = 64 * 1024;

/// Redacted, zeroized byte buffer for sensitive private key material.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn expose(&self) -> &[u8] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretBytes([REDACTED])")
    }
}

/// How server host keys are trusted for a resolved direct host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyTrustStatus {
    /// Explicit `SHA256:...` pins from `RemoteConfig.host_keys`.
    Pinned(Vec<String>),
    /// Plain `ssh-ed25519` or `ecdsa-sha2-nistp256/384/521` `SHA256:...` fingerprints found in
    /// `known_hosts`.
    KnownHosts(Vec<String>),
    /// Zero matching non-revoked supported keys found.
    Unknown,
    /// A matching `@revoked` entry was found in `known_hosts` (MUST fail closed).
    Revoked,
    /// Matching entry/entries exist, but only unsupported types (`ssh-rsa`, certificates, etc.).
    UnsupportedAlgorithmOnly,
}

/// Resolved desktop direct connection parameters ready for `thurm-direct` / `thurm-cli`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDirectTarget {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub host_keys: Vec<String>,
    pub transport: DirectTransport,
    pub mosh_server: Option<String>,
    pub mosh_ports: Option<String>,
    pub allow_tailscale_ssh: bool,
    pub ssh_compression: Option<bool>,
    pub wireguard: Option<WireGuardSpec>,
    pub identity_files: Vec<PathBuf>,
    pub identity_agent: Option<PathBuf>,
    pub known_hosts_status: HostKeyTrustStatus,
    pub is_loopback: bool,
    pub is_tailscale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectResolveError {
    InvalidConfig(String),
    InvalidAddress(String),
    UnsupportedProxyConfig(String),
    SshConfigLookupFailed(String),
    HostKeyRevoked { lookup: String },
    UnsafeAgentSocket(String),
    UnsafeIdentityFile(String),
    IdentityFileReadFailed(String),
    WireGuard(String),
    Other(String),
}

impl fmt::Display for DirectResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(m)
            | Self::InvalidAddress(m)
            | Self::UnsupportedProxyConfig(m)
            | Self::SshConfigLookupFailed(m)
            | Self::UnsafeAgentSocket(m)
            | Self::UnsafeIdentityFile(m)
            | Self::IdentityFileReadFailed(m)
            | Self::WireGuard(m)
            | Self::Other(m) => f.write_str(m),
            Self::HostKeyRevoked { lookup } => {
                write!(f, "host key for {lookup} is marked @revoked in known_hosts")
            }
        }
    }
}

impl std::error::Error for DirectResolveError {}

/// Overrides used when resolving a direct target (primarily for deterministic tests).
#[derive(Clone, Debug)]
pub struct ResolveOptions {
    pub ssh_program: PathBuf,
    pub ssh_keygen_program: PathBuf,
    pub ssh_config: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub agent_env: SshAgentEnv,
}

impl Default for ResolveOptions {
    fn default() -> Self {
        Self {
            ssh_program: PathBuf::from(
                std::env::var_os("THURM_SSH").unwrap_or_else(|| "ssh".into()),
            ),
            ssh_keygen_program: PathBuf::from("ssh-keygen"),
            ssh_config: None,
            home: current_home(),
            agent_env: SshAgentEnv::from_process(),
        }
    }
}

fn current_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| SshAgentEnv::from_process().home)
}

fn is_valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Normalizes loopback hostnames and IP literals (`localhost`, `*.localhost`, `127.0.0.0/8`,
/// `::1`, `::ffff:127.0.0.0/104`).
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        };
    }
    let normalized = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if normalized.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if normalized.len() > ".localhost".len() {
        let split_at = normalized.len() - ".localhost".len();
        if normalized.is_char_boundary(split_at)
            && normalized[split_at..].eq_ignore_ascii_case(".localhost")
        {
            return normalized[..split_at]
                .split('.')
                .all(is_valid_dns_label);
        }
    }
    false
}

/// Returns `true` for Tailscale MagicDNS hostnames (`*.ts.net`) and Tailscale CGNAT IPs
/// (`100.64.0.0/10` and `::ffff:100.64.0.0/10`).
pub fn is_tailscale_host(host: &str) -> bool {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        let v4: Option<Ipv4Addr> = match ip {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(v6) => v6.to_ipv4_mapped(),
        };
        return v4.is_some_and(|addr| (u32::from(addr) & 0xFFC0_0000) == 0x6440_0000);
    }
    let normalized = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if normalized.len() > ".ts.net".len() {
        let split_at = normalized.len() - ".ts.net".len();
        if normalized.is_char_boundary(split_at)
            && normalized[split_at..].eq_ignore_ascii_case(".ts.net")
        {
            return normalized[..split_at]
                .split('.')
                .all(is_valid_dns_label);
        }
    }
    false
}

/// Expands a path from `RemoteConfig` or `ssh -G` safely:
/// - expands leading `~/` against `home`
/// - rejects unexpanded OpenSSH `%` tokens (`%d`, `%u`, `%h`, `%r`, `%%`, etc.)
/// - rejects `~otheruser/` and bare `~`
/// - rejects control characters / NUL and `$`.
pub fn expand_ssh_path(raw: &str, home: Option<&Path>) -> Result<PathBuf, DirectResolveError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DirectResolveError::InvalidConfig(
            "SSH path must not be empty".into(),
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c == '\0') {
        return Err(DirectResolveError::InvalidConfig(format!(
            "SSH path {trimmed:?} contains control characters"
        )));
    }
    if trimmed.contains('%') {
        return Err(DirectResolveError::InvalidConfig(format!(
            "SSH path {trimmed:?} contains unexpanded '%' token"
        )));
    }
    if trimmed.contains('$') {
        return Err(DirectResolveError::InvalidConfig(format!(
            "SSH path {trimmed:?} contains disallowed '$' expansion"
        )));
    }
    if let Some(rest) = trimmed.strip_prefix('~') {
        if let Some(after_slash) = rest.strip_prefix('/') {
            if after_slash.is_empty() {
                return Err(DirectResolveError::InvalidConfig(format!(
                    "SSH path {trimmed:?} must not be bare '~/'"
                )));
            }
            let h = home.ok_or_else(|| {
                DirectResolveError::InvalidConfig(format!(
                    "cannot expand {trimmed:?}: HOME is unset"
                ))
            })?;
            return Ok(h.join(after_slash));
        }
        return Err(DirectResolveError::InvalidConfig(format!(
            "SSH path {trimmed:?} uses unsupported '~user' expansion"
        )));
    }
    Ok(PathBuf::from(trimmed))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SshGConfig {
    pub hostname: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub host_key_alias: Option<String>,
    pub compression: Option<bool>,
    pub identity_files: Vec<PathBuf>,
    pub known_hosts_files: Vec<PathBuf>,
    pub identity_agent: Option<PathBuf>,
    pub identity_agent_none: bool,
}

fn validate_resolved_hostname(hostname: &str) -> Result<(), DirectResolveError> {
    if hostname.is_empty()
        || hostname.starts_with('-')
        || hostname.contains('%')
        || hostname
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\'' | '\\' | '"' | '/'))
    {
        return Err(DirectResolveError::InvalidAddress(format!(
            "resolved SSH hostname {hostname:?} is invalid"
        )));
    }
    Ok(())
}

fn validate_resolved_alias(alias: &str) -> Result<(), DirectResolveError> {
    if alias.is_empty()
        || alias.starts_with('-')
        || alias.contains('%')
        || alias
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\'' | '\\' | '"'))
    {
        return Err(DirectResolveError::InvalidAddress(format!(
            "resolved SSH HostKeyAlias {alias:?} is invalid"
        )));
    }
    Ok(())
}

/// Parses `ssh -G` output, rejecting `ProxyJump` / `ProxyCommand`, unexpanded `%` tokens, and
/// `~otheruser/` paths.
pub fn parse_ssh_g_output(
    out: &str,
    home: Option<&Path>,
) -> Result<SshGConfig, DirectResolveError> {
    let mut cfg = SshGConfig::default();
    let mut user_kh = Vec::new();
    let mut global_kh = Vec::new();

    for line in out.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        let val = value.trim();
        let lower_key = key.to_ascii_lowercase();
        match lower_key.as_str() {
            "proxyjump" | "proxycommand" => {
                if !val.is_empty() && !val.eq_ignore_ascii_case("none") {
                    return Err(DirectResolveError::UnsupportedProxyConfig(format!(
                        "thurm-direct does not support SSH {key} ({val}); connect directly or via WireGuard"
                    )));
                }
            }
            "hostname" => {
                validate_resolved_hostname(val)?;
                cfg.hostname = val.to_owned();
            }
            "user" => {
                if !val.is_empty() {
                    if val.contains('%') {
                        return Err(DirectResolveError::InvalidAddress(format!(
                            "resolved SSH user {val:?} contains unexpanded '%' token"
                        )));
                    }
                    validate_remote_user(val).map_err(DirectResolveError::InvalidAddress)?;
                    cfg.user = Some(val.to_owned());
                }
            }
            "port" => {
                let p = val.parse::<u16>().map_err(|_| {
                    DirectResolveError::SshConfigLookupFailed(format!(
                        "invalid port {val:?} from ssh -G"
                    ))
                })?;
                if p == 0 {
                    return Err(DirectResolveError::SshConfigLookupFailed(
                        "port 0 from ssh -G is invalid".into(),
                    ));
                }
                cfg.port = Some(p);
            }
            "hostkeyalias" => {
                if !val.is_empty() && !val.eq_ignore_ascii_case("none") {
                    validate_resolved_alias(val)?;
                    cfg.host_key_alias = Some(val.to_owned());
                }
            }
            "compression" => {
                if val.eq_ignore_ascii_case("yes") {
                    cfg.compression = Some(true);
                } else if val.eq_ignore_ascii_case("no") {
                    cfg.compression = Some(false);
                }
            }
            "identityfile" => {
                if !val.is_empty() && !val.eq_ignore_ascii_case("none") {
                    let expanded = expand_ssh_path(val, home)?;
                    if !cfg.identity_files.contains(&expanded) {
                        cfg.identity_files.push(expanded);
                    }
                }
            }
            "userknownhostsfile" => {
                for tok in val.split_whitespace() {
                    if !tok.eq_ignore_ascii_case("none") {
                        let expanded = expand_ssh_path(tok, home)?;
                        if !user_kh.contains(&expanded) {
                            user_kh.push(expanded);
                        }
                    }
                }
            }
            "globalknownhostsfile" => {
                for tok in val.split_whitespace() {
                    if !tok.eq_ignore_ascii_case("none") {
                        let expanded = expand_ssh_path(tok, home)?;
                        if !global_kh.contains(&expanded) {
                            global_kh.push(expanded);
                        }
                    }
                }
            }
            "identityagent" => {
                if val.eq_ignore_ascii_case("none") {
                    cfg.identity_agent = None;
                    cfg.identity_agent_none = true;
                } else if val == "SSH_AUTH_SOCK" {
                    cfg.identity_agent = None;
                    cfg.identity_agent_none = false;
                } else if !val.is_empty() {
                    let expanded = expand_ssh_path(val, home).map_err(|e| {
                        DirectResolveError::UnsafeAgentSocket(e.to_string())
                    })?;
                    cfg.identity_agent = Some(expanded);
                    cfg.identity_agent_none = false;
                }
            }
            _ => {}
        }
    }
    cfg.known_hosts_files = user_kh.into_iter().chain(global_kh).collect();
    if cfg.hostname.is_empty() {
        return Err(DirectResolveError::SshConfigLookupFailed(
            "ssh -G did not report a hostname".into(),
        ));
    }
    Ok(cfg)
}

fn run_ssh_g(
    opts: &ResolveOptions,
    host_arg: &str,
    user_hint: Option<&str>,
    port_hint: Option<u16>,
) -> Result<String, DirectResolveError> {
    let config_path = match &opts.ssh_config {
        Some(p) => p.clone(),
        None => {
            prepare_dir().map_err(|e| {
                DirectResolveError::SshConfigLookupFailed(format!("ssh config: {e}"))
            })?;
            generated_config_path()
        }
    };
    let mut cmd = Command::new(&opts.ssh_program);
    cmd.arg("-F").arg(&config_path);
    if let Some(u) = user_hint {
        cmd.arg("-l").arg(u);
    }
    if let Some(p) = port_hint {
        cmd.arg("-p").arg(p.to_string());
    }
    cmd.arg("-G").arg("--").arg(host_arg);
    run_command(&mut cmd, None, SUBPROCESS_TIMEOUT)
        .map_err(|e| DirectResolveError::SshConfigLookupFailed(e.to_string()))
}

enum OpenNofollowError {
    Symlink(String),
    Missing(String),
    Other(String),
}

fn is_symlink_at(dir_fd: &OwnedFd, seg: &CString) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            seg.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        ) == 0
            && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
    }
}

fn open_nofollow_components(
    path: &Path,
    allow_missing: bool,
) -> Result<Option<OwnedFd>, OpenNofollowError> {
    if path.as_os_str().is_empty() {
        return Err(OpenNofollowError::Other("path cannot be empty".into()));
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| OpenNofollowError::Other(format!("cannot resolve current directory: {e}")))?
            .join(path)
    };

    #[cfg(target_os = "macos")]
    let abs = {
        let mut rewritten = abs;
        for (alias, real) in [
            ("/tmp", "/private/tmp"),
            ("/var", "/private/var"),
            ("/etc", "/private/etc"),
        ] {
            if let Ok(rest) = rewritten.strip_prefix(alias) {
                rewritten = Path::new(real).join(rest);
                break;
            }
        }
        rewritten
    };

    let mut parts: Vec<CString> = Vec::new();
    for comp in abs.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                return Err(OpenNofollowError::Symlink(format!(
                    "{}: parent directory traversal ('..') is not allowed",
                    path.display()
                )));
            }
            Component::Normal(seg) => {
                let c = CString::new(seg.as_bytes()).map_err(|_| {
                    OpenNofollowError::Other(format!(
                        "path {} contains interior NUL byte",
                        path.display()
                    ))
                })?;
                parts.push(c);
            }
            Component::Prefix(_) => {
                return Err(OpenNofollowError::Other(format!(
                    "{}: unsupported path prefix",
                    path.display()
                )));
            }
        }
    }
    let Some((file_name, dir_parts)) = parts.split_last() else {
        return Err(OpenNofollowError::Other(format!(
            "{} is not a regular file",
            path.display()
        )));
    };

    let root_c = CString::new("/").expect("static root path");
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(OpenNofollowError::Other(format!(
            "cannot open root directory: {err}"
        )));
    }
    // SAFETY: `root_fd` is a newly opened descriptor owned exclusively here.
    let mut cur_dir = unsafe { OwnedFd::from_raw_fd(root_fd) };

    for seg in dir_parts {
        let next_fd = unsafe {
            libc::openat(
                cur_dir.as_raw_fd(),
                seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ELOOP)
                || (err.raw_os_error() == Some(libc::ENOTDIR) && is_symlink_at(&cur_dir, seg))
            {
                return Err(OpenNofollowError::Symlink(format!(
                    "{}: symlinked directory components are not allowed",
                    path.display()
                )));
            }
            if err.kind() == std::io::ErrorKind::NotFound {
                if allow_missing {
                    return Ok(None);
                }
                return Err(OpenNofollowError::Missing(format!(
                    "cannot open {}: {err}",
                    path.display()
                )));
            }
            return Err(OpenNofollowError::Other(format!(
                "cannot open {}: {err}",
                path.display()
            )));
        }
        // SAFETY: `next_fd` is a newly opened directory fd owned exclusively here.
        cur_dir = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }

    let file_fd = unsafe {
        libc::openat(
            cur_dir.as_raw_fd(),
            file_name.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if file_fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(OpenNofollowError::Symlink(format!(
                "{} must not be a symlink",
                path.display()
            )));
        }
        if err.kind() == std::io::ErrorKind::NotFound {
            if allow_missing {
                return Ok(None);
            }
            return Err(OpenNofollowError::Missing(format!(
                "cannot open {}: {err}",
                path.display()
            )));
        }
        return Err(OpenNofollowError::Other(format!(
            "cannot open {}: {err}",
            path.display()
        )));
    }
    // SAFETY: `file_fd` is a newly opened descriptor exclusively owned here.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(file_fd) }))
}

fn open_regular_nofollow(path: &Path) -> Result<Option<OwnedFd>, DirectResolveError> {
    let owned = match open_nofollow_components(path, true) {
        Ok(Some(fd)) => fd,
        Ok(None) => return Ok(None),
        Err(OpenNofollowError::Symlink(msg) | OpenNofollowError::Other(msg)) => {
            return Err(DirectResolveError::Other(msg));
        }
        Err(OpenNofollowError::Missing(_)) => return Ok(None),
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(DirectResolveError::Other(format!(
            "cannot stat {}: {err}",
            path.display()
        )));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(DirectResolveError::Other(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(Some(owned))
}

/// Reads an SSH private key file securely (component-wise `O_NOFOLLOW`, regular file, current
/// user owner, `mode & 0o077 == 0`, bounded `<= 64 KiB`) into a zeroized [`SecretBytes`].
pub fn load_identity_file(path: &Path) -> Result<SecretBytes, DirectResolveError> {
    let owned = match open_nofollow_components(path, false) {
        Ok(Some(fd)) => fd,
        Ok(None) => {
            return Err(DirectResolveError::IdentityFileReadFailed(format!(
                "identity file {} not found",
                path.display()
            )));
        }
        Err(OpenNofollowError::Symlink(msg)) => {
            return Err(DirectResolveError::UnsafeIdentityFile(msg));
        }
        Err(OpenNofollowError::Missing(msg) | OpenNofollowError::Other(msg)) => {
            return Err(DirectResolveError::IdentityFileReadFailed(msg));
        }
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(DirectResolveError::IdentityFileReadFailed(format!(
            "cannot stat identity file {}: {err}",
            path.display()
        )));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(DirectResolveError::UnsafeIdentityFile(format!(
            "identity file {} is not a regular file",
            path.display()
        )));
    }
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid {
        return Err(DirectResolveError::UnsafeIdentityFile(format!(
            "identity file {} must be owned by current user",
            path.display()
        )));
    }
    if (st.st_mode & 0o077) != 0 {
        return Err(DirectResolveError::UnsafeIdentityFile(format!(
            "identity file {} permissions ({:04o}) are too open; require 0600 or 0400",
            path.display(),
            st.st_mode & 0o777
        )));
    }
    if st.st_size < 0 || (st.st_size as u64) > MAX_IDENTITY_FILE_BYTES as u64 {
        return Err(DirectResolveError::IdentityFileReadFailed(format!(
            "identity file {} exceeds maximum size of {MAX_IDENTITY_FILE_BYTES} bytes",
            path.display()
        )));
    }

    let mut file = std::fs::File::from(owned);
    let cap = (st.st_size as usize).min(MAX_IDENTITY_FILE_BYTES).saturating_add(1);
    let mut buf = Zeroizing::new(vec![0u8; cap]);
    let mut n = 0usize;
    loop {
        if n >= buf.len() {
            return Err(DirectResolveError::IdentityFileReadFailed(format!(
                "identity file {} exceeds maximum size of {MAX_IDENTITY_FILE_BYTES} bytes",
                path.display()
            )));
        }
        match file.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => {
                n += k;
                if n > MAX_IDENTITY_FILE_BYTES {
                    return Err(DirectResolveError::IdentityFileReadFailed(format!(
                        "identity file {} exceeds maximum size of {MAX_IDENTITY_FILE_BYTES} bytes",
                        path.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(DirectResolveError::IdentityFileReadFailed(format!(
                    "cannot read identity file {}: {e}",
                    path.display()
                )));
            }
        }
    }
    if n == 0 {
        return Err(DirectResolveError::IdentityFileReadFailed(format!(
            "identity file {} is empty",
            path.display()
        )));
    }
    Ok(SecretBytes::new(buf[..n].to_vec()))
}

/// Resolves and verifies the active SSH agent socket for direct connections.
///
/// Propagates `SshAgentError::Unsafe` and `SshAgentError::InvalidPath` as
/// [`DirectResolveError::UnsafeAgentSocket`] (never swallowing unsafe sockets into `Ok(None)`).
pub fn resolve_agent_socket(
    config: &Config,
    ssh_identity_agent: Option<&Path>,
) -> Result<Option<PathBuf>, DirectResolveError> {
    resolve_agent_socket_with_env(config, ssh_identity_agent, &SshAgentEnv::from_process())
}

/// Like [`resolve_agent_socket`], using an explicit [`SshAgentEnv`].
pub fn resolve_agent_socket_with_env(
    config: &Config,
    ssh_identity_agent: Option<&Path>,
    env: &SshAgentEnv,
) -> Result<Option<PathBuf>, DirectResolveError> {
    match config.ssh_agent {
        SshAgent::System => {
            if env.ssh_auth_sock.is_some() {
                match resolve_ssh_agent_with_env(SshAgent::System, "", env) {
                    Ok(path) => return Ok(Some(path)),
                    Err(e @ (SshAgentError::Unsafe { .. } | SshAgentError::InvalidPath(_))) => {
                        return Err(DirectResolveError::UnsafeAgentSocket(e.to_string()));
                    }
                    Err(SshAgentError::NotFound { .. } | SshAgentError::NotConfigured(_)) => {}
                }
            }
            if let Some(agent_path) = ssh_identity_agent {
                match verify_ssh_agent_socket(agent_path) {
                    Ok(resolved) => Ok(Some(resolved)),
                    Err(e @ (SshAgentError::Unsafe { .. } | SshAgentError::InvalidPath(_))) => {
                        Err(DirectResolveError::UnsafeAgentSocket(e.to_string()))
                    }
                    Err(SshAgentError::NotFound { .. } | SshAgentError::NotConfigured(_)) => {
                        Ok(None)
                    }
                }
            } else {
                Ok(None)
            }
        }
        other => match resolve_ssh_agent_with_env(other, &config.ssh_agent_socket, env) {
            Ok(path) => Ok(Some(path)),
            Err(e @ (SshAgentError::Unsafe { .. } | SshAgentError::InvalidPath(_))) => {
                Err(DirectResolveError::UnsafeAgentSocket(e.to_string()))
            }
            Err(SshAgentError::NotConfigured(msg)) => Err(DirectResolveError::InvalidConfig(msg)),
            Err(SshAgentError::NotFound { .. }) => Ok(None),
        },
    }
}

fn is_supported_plain_host_key_type(key_type: &str) -> bool {
    matches!(
        key_type,
        "ssh-ed25519"
            | "ecdsa-sha2-nistp256"
            | "ecdsa-sha2-nistp384"
            | "ecdsa-sha2-nistp521"
    )
}

/// Parses `ssh-keygen -F <host> -f <file>` output into `(fingerprints, saw_revoked, saw_unsupported)`.
pub fn parse_ssh_keygen_known_hosts_output(out: &str) -> (Vec<String>, bool, bool) {
    let mut fingerprints = Vec::new();
    let mut saw_revoked = false;
    let mut saw_unsupported = false;
    let mut marker: Option<&str> = None;

    for raw_line in out.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            marker = line.split_whitespace().last();
            continue;
        }
        let prev_marker = marker.take();
        if prev_marker == Some("REVOKED") || line.starts_with("@revoked ") || line.starts_with("@revoked\t") {
            saw_revoked = true;
            continue;
        }
        if prev_marker == Some("CA") || line.starts_with("@cert-authority ") || line.starts_with("@cert-authority\t") {
            saw_unsupported = true;
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(_host_pat) = fields.next() else {
            continue;
        };
        let Some(key_type) = fields.next() else {
            continue;
        };
        let Some(blob_b64) = fields.next() else {
            continue;
        };
        if !is_supported_plain_host_key_type(key_type) {
            saw_unsupported = true;
            continue;
        }
        if let Ok(blob) = base64::engine::general_purpose::STANDARD.decode(blob_b64) {
            let digest = Sha256::digest(&blob);
            let fp = format!(
                "SHA256:{}",
                base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest)
            );
            if !fingerprints.contains(&fp) {
                fingerprints.push(fp);
            }
        } else {
            saw_unsupported = true;
        }
    }

    (fingerprints, saw_revoked, saw_unsupported)
}

fn run_ssh_keygen_find(
    ssh_keygen: &Path,
    lookup: &str,
    file: &Path,
) -> Result<Option<String>, DirectResolveError> {
    if lookup.is_empty()
        || lookup.starts_with('-')
        || lookup.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(DirectResolveError::InvalidAddress(format!(
            "invalid known_hosts lookup hostname {lookup:?}"
        )));
    }
    let mut cmd = Command::new(ssh_keygen);
    cmd.arg("-F")
        .arg(lookup)
        .arg("-f")
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        DirectResolveError::Other(format!("cannot run {}: {e}", ssh_keygen.display()))
    })?;
    let mut stdout_pipe = child.stdout.take().expect("piped");
    let mut stderr_pipe = child.stderr.take().expect("piped");
    let out_t = std::thread::Builder::new()
        .name("ssh-keygen-stdout".into())
        .spawn(move || read_bounded_pipe(&mut stdout_pipe))
        .map_err(|e| {
            let _ = child.kill();
            let _ = child.wait();
            DirectResolveError::Other(format!("cannot spawn ssh-keygen stdout reader: {e}"))
        })?;
    let err_t = match std::thread::Builder::new()
        .name("ssh-keygen-stderr".into())
        .spawn(move || read_bounded_pipe(&mut stderr_pipe))
    {
        Ok(h) => h,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_t.join();
            return Err(DirectResolveError::Other(format!(
                "cannot spawn ssh-keygen stderr reader: {e}"
            )));
        }
    };

    let deadline = Instant::now() + SUBPROCESS_TIMEOUT;
    let mut poll_delay = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                let Some(rem) = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|d| !d.is_zero())
                else {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_t.join();
                    let _ = err_t.join();
                    return Err(DirectResolveError::Other(format!(
                        "ssh-keygen -F timed out after {}s",
                        SUBPROCESS_TIMEOUT.as_secs()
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
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_t.join();
                let _ = err_t.join();
                return Err(DirectResolveError::Other(format!(
                    "ssh-keygen -F failed: {e}"
                )));
            }
        }
    };
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    match status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&stdout).into_owned())),
        // `ssh-keygen -F` exits 1 when the host is not found in that file.
        Some(1) => Ok(None),
        Some(code) => Err(DirectResolveError::Other(format!(
            "ssh-keygen -F failed ({code}): {}",
            String::from_utf8_lossy(&stderr).trim()
        ))),
        None => Err(DirectResolveError::Other(
            "ssh-keygen -F was terminated by signal".into(),
        )),
    }
}

fn read_bounded_pipe(reader: &mut dyn std::io::Read) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while out.len() < MAX_SUBPROCESS_OUTPUT_BYTES {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(MAX_SUBPROCESS_OUTPUT_BYTES - out.len());
                out.extend_from_slice(&buf[..take]);
                if take < n {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

fn known_hosts_lookup_names(
    resolved_host: &str,
    parsed_host: &str,
    port: u16,
    host_key_alias: Option<&str>,
) -> Vec<String> {
    let format_host = |h: &str| {
        if port == 22 {
            h.to_owned()
        } else {
            format!("[{h}]:{port}")
        }
    };
    let mut out = Vec::new();
    let mut push = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    if let Some(alias) = host_key_alias {
        push(format_host(alias));
        push(alias.to_owned());
    } else {
        push(format_host(resolved_host));
        if parsed_host != resolved_host {
            push(format_host(parsed_host));
        }
    }
    out
}

/// Looks up trusted host keys in `known_hosts` files via `ssh-keygen -F` after validating each
/// file is a regular file (not a symlink or FIFO).
pub fn lookup_known_hosts(
    files: &[PathBuf],
    lookups: &[String],
    ssh_keygen: &Path,
) -> Result<HostKeyTrustStatus, DirectResolveError> {
    let mut all_fps = Vec::new();
    let mut saw_revoked = false;
    let mut saw_unsupported = false;

    for file in files {
        let Some(_fd) = open_regular_nofollow(file)? else {
            continue;
        };
        for lookup in lookups {
            let Some(stdout) = run_ssh_keygen_find(ssh_keygen, lookup, file)? else {
                continue;
            };
            let (fps, revoked, unsupported) = parse_ssh_keygen_known_hosts_output(&stdout);
            if revoked {
                saw_revoked = true;
            }
            if unsupported {
                saw_unsupported = true;
            }
            for fp in fps {
                if !all_fps.contains(&fp) {
                    all_fps.push(fp);
                }
            }
        }
    }

    if saw_revoked {
        Ok(HostKeyTrustStatus::Revoked)
    } else if !all_fps.is_empty() {
        Ok(HostKeyTrustStatus::KnownHosts(all_fps))
    } else if saw_unsupported {
        Ok(HostKeyTrustStatus::UnsupportedAlgorithmOnly)
    } else {
        Ok(HostKeyTrustStatus::Unknown)
    }
}

/// Resolves a `mode = "direct"` [`RemoteConfig`] against [`Config`], `~/.ssh/config`,
/// `known_hosts`, SSH agent sockets, and `[wireguard.*]` profiles.
pub fn resolve_direct_target(
    config: &Config,
    remote: &RemoteConfig,
) -> Result<ResolvedDirectTarget, DirectResolveError> {
    resolve_direct_target_with_options(config, remote, &ResolveOptions::default())
}

/// Like [`resolve_direct_target`], using explicit [`ResolveOptions`] for subprocesses/env.
pub fn resolve_direct_target_with_options(
    config: &Config,
    remote: &RemoteConfig,
    opts: &ResolveOptions,
) -> Result<ResolvedDirectTarget, DirectResolveError> {
    if remote.mode != RemoteMode::Direct {
        return Err(DirectResolveError::InvalidConfig(format!(
            "remote {:?} is not mode = \"direct\"",
            remote.name
        )));
    }
    remote.validate().map_err(DirectResolveError::InvalidConfig)?;

    let parsed = parse_direct_address(&remote.host)
        .map_err(|e| DirectResolveError::InvalidAddress(e.to_string()))?;

    let user_hint = remote
        .user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(parsed.user.as_deref());

    let ssh_g_raw = run_ssh_g(opts, &parsed.host, user_hint, parsed.port)?;
    let ssh_g = parse_ssh_g_output(&ssh_g_raw, opts.home.as_deref())?;

    let final_user = remote
        .user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or(parsed.user)
        .or(ssh_g.user)
        .ok_or_else(|| {
            DirectResolveError::InvalidConfig(format!(
                "remote {:?}: no SSH user configured or resolved from ssh -G",
                remote.name
            ))
        })?;
    validate_remote_user(&final_user).map_err(DirectResolveError::InvalidConfig)?;

    let final_port = parsed.port.or(ssh_g.port).unwrap_or(22);
    let final_host = ssh_g.hostname;

    let mut identity_files = Vec::new();
    if let Some(id_path) = &remote.identity_file {
        let expanded = expand_ssh_path(id_path, opts.home.as_deref())?;
        identity_files.push(expanded);
    }
    for p in ssh_g.identity_files {
        if !identity_files.contains(&p) {
            identity_files.push(p);
        }
    }

    let identity_agent = if ssh_g.identity_agent_none && config.ssh_agent == SshAgent::System {
        None
    } else {
        resolve_agent_socket_with_env(config, ssh_g.identity_agent.as_deref(), &opts.agent_env)?
    };

    let (known_hosts_status, host_keys) = if !remote.host_keys.is_empty() {
        let mut pins = Vec::with_capacity(remote.host_keys.len());
        for pin in &remote.host_keys {
            let trimmed = pin.trim();
            validate_host_key_fingerprint(trimmed)
                .map_err(DirectResolveError::InvalidConfig)?;
            if !pins.contains(&trimmed.to_owned()) {
                pins.push(trimmed.to_owned());
            }
        }
        (HostKeyTrustStatus::Pinned(pins.clone()), pins)
    } else {
        let lookups = known_hosts_lookup_names(
            &final_host,
            &parsed.host,
            final_port,
            ssh_g.host_key_alias.as_deref(),
        );
        let status =
            lookup_known_hosts(&ssh_g.known_hosts_files, &lookups, &opts.ssh_keygen_program)?;
        let keys = match &status {
            HostKeyTrustStatus::KnownHosts(k) => k.clone(),
            _ => Vec::new(),
        };
        (status, keys)
    };

    let wireguard = if let Some(wg_name) = remote.wireguard.as_deref() {
        let wg_cfg = config.wireguard(wg_name).ok_or_else(|| {
            DirectResolveError::WireGuard(format!(
                "remote {:?} references unknown wireguard profile {wg_name:?}",
                remote.name
            ))
        })?;
        Some(wireguard_spec_from_config(wg_name, wg_cfg).map_err(DirectResolveError::WireGuard)?)
    } else {
        None
    };

    let is_loopback = is_loopback_host(&final_host);
    let is_tailscale = !is_loopback && is_tailscale_host(&final_host);
    let allow_tailscale_ssh = is_tailscale && wireguard.is_none();

    Ok(ResolvedDirectTarget {
        host: final_host,
        port: final_port,
        user: final_user,
        host_keys,
        transport: remote.effective_transport(),
        mosh_server: remote
            .mosh_server
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        mosh_ports: remote
            .mosh_ports
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        allow_tailscale_ssh,
        ssh_compression: ssh_g.compression,
        wireguard,
        identity_files,
        identity_agent,
        known_hosts_status,
        is_loopback,
        is_tailscale,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    fn test_dir(name: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/thurm-dir-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn loopback_and_tailscale_normalization() {
        for lb in [
            "localhost",
            "LOCALHOST.",
            "dev.localhost",
            "a.b.localhost.",
            "127.0.0.1",
            "127.42.0.9",
            "::1",
            "[::1]",
            "::ffff:127.0.0.1",
            "[::ffff:127.1.2.3]",
        ] {
            assert!(is_loopback_host(lb), "expected loopback for {lb}");
        }
        for not_lb in [
            "0.0.0.0",
            "::",
            "localhost.example.com",
            ".localhost",
            "192.168.1.1",
            "100.64.0.1",
            "box.tail1234.ts.net",
        ] {
            assert!(!is_loopback_host(not_lb), "unexpected loopback for {not_lb}");
        }

        for ts in [
            "box.tail1234.ts.net",
            "BOX.TAIL1234.TS.NET.",
            "100.64.0.1",
            "100.127.255.254",
            "::ffff:100.64.0.5",
        ] {
            assert!(is_tailscale_host(ts), "expected tailscale for {ts}");
        }
        for not_ts in [
            "100.63.255.255",
            "100.128.0.1",
            "127.0.0.1",
            "ts.net",
            ".ts.net",
            "example.com",
        ] {
            assert!(!is_tailscale_host(not_ts), "unexpected tailscale for {not_ts}");
        }
    }

    #[test]
    fn parse_ssh_g_rejects_proxy_tokens_and_tilde_otheruser() {
        assert!(matches!(
            parse_ssh_g_output(
                "hostname box\nuser alice\nport 22\nproxyjump bastion\n",
                Some(Path::new("/home/alice")),
            ),
            Err(DirectResolveError::UnsupportedProxyConfig(_))
        ));
        assert!(matches!(
            parse_ssh_g_output(
                "hostname box\nuser alice\nport 22\nproxycommand nc %h %p\n",
                Some(Path::new("/home/alice")),
            ),
            Err(DirectResolveError::UnsupportedProxyConfig(_))
        ));
        // Explicit "none" is allowed.
        let ok = parse_ssh_g_output(
            "hostname box\nuser alice\nport 2222\nproxyjump none\nproxycommand none\ncompression yes\n",
            Some(Path::new("/home/alice")),
        )
        .unwrap();
        assert_eq!(ok.hostname, "box");
        assert_eq!(ok.user.as_deref(), Some("alice"));
        assert_eq!(ok.port, Some(2222));
        assert_eq!(ok.compression, Some(true));

        // Unexpanded % tokens and ~otheruser/ fail closed.
        for bad_line in [
            "identityfile ~/.ssh/%r_key",
            "identityfile ~/.ssh/%%key",
            "identityfile ~bob/.ssh/id_ed25519",
            "userknownhostsfile ~/.ssh/kh_%h",
            "identityagent ~/.ssh/%u.sock",
        ] {
            let text = format!("hostname box\nuser alice\nport 22\n{bad_line}\n");
            assert!(
                parse_ssh_g_output(&text, Some(Path::new("/home/alice"))).is_err(),
                "expected rejection for {bad_line}"
            );
        }
    }

    #[test]
    fn resolve_agent_socket_handles_launchd_and_fails_closed_on_unsafe() {
        let dir = test_dir("agent");
        let priv_dir = dir.join("priv");
        std::fs::create_dir(&priv_dir).unwrap();
        std::fs::set_permissions(&priv_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let launchd_sock = priv_dir.join("Listeners");
        let _l1 = UnixListener::bind(&launchd_sock).unwrap();
        std::fs::set_permissions(&launchd_sock, std::fs::Permissions::from_mode(0o666)).unwrap();

        let cfg = Config::default();
        // When SSH_AUTH_SOCK is unset, falls back to ssh -G identity_agent (launchd 0o666 in 0o700 dir).
        let unset_env = SshAgentEnv {
            home: Some(dir.clone()),
            xdg_runtime_dir: None,
            ssh_auth_sock: None,
        };
        assert_eq!(
            resolve_agent_socket_with_env(&cfg, Some(&launchd_sock), &unset_env).unwrap(),
            Some(launchd_sock.clone())
        );

        // Unsafe 0o666 socket in 0o755 dir MUST fail closed (never Ok(None)!).
        let open_dir = dir.join("open");
        std::fs::create_dir(&open_dir).unwrap();
        std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bad_sock = open_dir.join("bad.sock");
        let _l2 = UnixListener::bind(&bad_sock).unwrap();
        std::fs::set_permissions(&bad_sock, std::fs::Permissions::from_mode(0o666)).unwrap();

        assert!(matches!(
            resolve_agent_socket_with_env(&cfg, Some(&bad_sock), &unset_env),
            Err(DirectResolveError::UnsafeAgentSocket(_))
        ));

        let bad_env = SshAgentEnv {
            home: Some(dir.clone()),
            xdg_runtime_dir: None,
            ssh_auth_sock: Some(bad_sock.to_string_lossy().into_owned()),
        };
        assert!(matches!(
            resolve_agent_socket_with_env(&cfg, None, &bad_env),
            Err(DirectResolveError::UnsafeAgentSocket(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_identity_file_enforces_mode_symlink_and_size() {
        let dir = test_dir("id");
        let key_ok = dir.join("id_ed25519");
        std::fs::write(&key_ok, b"PRIVATE KEY DATA").unwrap();
        std::fs::set_permissions(&key_ok, std::fs::Permissions::from_mode(0o600)).unwrap();
        let loaded = load_identity_file(&key_ok).unwrap();
        assert_eq!(loaded.expose(), b"PRIVATE KEY DATA");

        // Permissive 0o644 rejected.
        std::fs::set_permissions(&key_ok, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            load_identity_file(&key_ok),
            Err(DirectResolveError::UnsafeIdentityFile(_))
        ));

        // Symlink rejected.
        std::fs::set_permissions(&key_ok, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("id_link");
        std::os::unix::fs::symlink(&key_ok, &link).unwrap();
        assert!(matches!(
            load_identity_file(&link),
            Err(DirectResolveError::UnsafeIdentityFile(_))
        ));

        // Oversized (> 64 KiB) rejected.
        let big = dir.join("big");
        std::fs::write(&big, vec![b'x'; MAX_IDENTITY_FILE_BYTES + 1]).unwrap();
        std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            load_identity_file(&big),
            Err(DirectResolveError::IdentityFileReadFailed(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_hosts_filters_certs_rsa_and_fails_closed_on_revoked_and_fifo() {
        let dir = test_dir("kh");
        let kh = dir.join("known_hosts");

        let mk_key = |name: &str, kind: &str| {
            let p = dir.join(name);
            let ok = Command::new("ssh-keygen")
                .args(["-q", "-t", kind, "-N", "", "-f"])
                .arg(&p)
                .status()
                .unwrap()
                .success();
            assert!(ok);
            std::fs::read_to_string(p.with_extension("pub")).unwrap().trim().to_owned()
        };
        let ed = mk_key("ed", "ed25519");
        let ec = mk_key("ec", "ecdsa");
        let rsa = mk_key("rsa", "rsa");

        let ok = Command::new("ssh-keygen")
            .args(["-q", "-s"])
            .arg(dir.join("ed"))
            .args(["-I", "host", "-h", "-n", "cert.example"])
            .arg(dir.join("ec.pub"))
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let cert = std::fs::read_to_string(dir.join("ec-cert.pub"))
            .unwrap()
            .trim()
            .to_owned();

        let content = format!(
            "ok.example {ed}\n\
             ok.example {ec}\n\
             ok.example {rsa}\n\
             [alt.example]:2222 {ed}\n\
             rsa.example {rsa}\n\
             cert.example {cert}\n\
             @cert-authority ca.example {ed}\n\
             @revoked rev.example {ed}\n\
             both.example {ed}\n\
             @revoked both.example {ed}\n"
        );
        std::fs::write(&kh, content).unwrap();

        let files = vec![kh.clone()];
        let ssh_keygen = Path::new("ssh-keygen");

        let s_ok = lookup_known_hosts(&files, &["ok.example".into()], ssh_keygen).unwrap();
        match s_ok {
            HostKeyTrustStatus::KnownHosts(fps) => assert_eq!(fps.len(), 2, "{fps:?}"),
            other => panic!("expected KnownHosts(2), got {other:?}"),
        }

        let s_port = lookup_known_hosts(&files, &["[alt.example]:2222".into()], ssh_keygen).unwrap();
        assert!(matches!(s_port, HostKeyTrustStatus::KnownHosts(v) if v.len() == 1));

        assert_eq!(
            lookup_known_hosts(&files, &["rsa.example".into()], ssh_keygen).unwrap(),
            HostKeyTrustStatus::UnsupportedAlgorithmOnly
        );
        assert_eq!(
            lookup_known_hosts(&files, &["cert.example".into()], ssh_keygen).unwrap(),
            HostKeyTrustStatus::UnsupportedAlgorithmOnly
        );
        assert_eq!(
            lookup_known_hosts(&files, &["ca.example".into()], ssh_keygen).unwrap(),
            HostKeyTrustStatus::UnsupportedAlgorithmOnly
        );
        assert_eq!(
            lookup_known_hosts(&files, &["rev.example".into()], ssh_keygen).unwrap(),
            HostKeyTrustStatus::Revoked
        );
        assert_eq!(
            lookup_known_hosts(&files, &["both.example".into()], ssh_keygen).unwrap(),
            HostKeyTrustStatus::Revoked
        );
        assert_eq!(
            lookup_known_hosts(&files, &["missing.example".into()], ssh_keygen).unwrap(),
            HostKeyTrustStatus::Unknown
        );

        // FIFO in known_hosts must fail closed without hanging!
        let fifo = dir.join("fifo_kh");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(lookup_known_hosts(&[fifo], &["ok.example".into()], ssh_keygen).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_direct_target_end_to_end_pinned_vs_known_hosts_and_wireguard() {
        let dir = test_dir("e2e");
        let ssh_cfg = dir.join("ssh_config");
        let kh = dir.join("known_hosts");
        let priv_key = dir.join("id_ed25519");
        let ok = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&priv_key)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let pub_line = std::fs::read_to_string(priv_key.with_extension("pub"))
            .unwrap()
            .trim()
            .to_owned();
        std::fs::write(&kh, format!("[10.20.30.40]:2222 {pub_line}\n")).unwrap();

        std::fs::write(
            &ssh_cfg,
            format!(
                "Host myalias\n\
                 \tHostName 10.20.30.40\n\
                 \tUser alice\n\
                 \tPort 2222\n\
                 \tIdentityFile {}\n\
                 \tUserKnownHostsFile {}\n\
                 \tGlobalKnownHostsFile none\n\
                 \tCompression yes\n\
                 \n\
                 Host proxied\n\
                 \tHostName 10.20.30.40\n\
                 \tProxyJump bastion\n",
                priv_key.display(),
                kh.display()
            ),
        )
        .unwrap();

        let opts = ResolveOptions {
            ssh_program: PathBuf::from("ssh"),
            ssh_keygen_program: PathBuf::from("ssh-keygen"),
            ssh_config: Some(ssh_cfg),
            home: Some(dir.clone()),
            agent_env: SshAgentEnv {
                home: Some(dir.clone()),
                xdg_runtime_dir: None,
                ssh_auth_sock: None,
            },
        };

        let cfg = Config::default();
        let remote = RemoteConfig {
            name: "box".into(),
            host: "myalias".into(),
            mode: RemoteMode::Direct,
            forward_links: false,
            ..Default::default()
        };
        let resolved = resolve_direct_target_with_options(&cfg, &remote, &opts).unwrap();
        assert_eq!(resolved.host, "10.20.30.40");
        assert_eq!(resolved.port, 2222);
        assert_eq!(resolved.user, "alice");
        assert_eq!(resolved.ssh_compression, Some(true));
        assert!(matches!(
            resolved.known_hosts_status,
            HostKeyTrustStatus::KnownHosts(ref k) if k.len() == 1
        ));
        assert_eq!(resolved.host_keys.len(), 1);
        assert_eq!(resolved.identity_files.first(), Some(&priv_key));

        // Pinned host_keys MUST NOT merge known_hosts.
        let pinned_fp = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU";
        let pinned_remote = RemoteConfig {
            host_keys: vec![pinned_fp.into()],
            ..remote.clone()
        };
        let pinned = resolve_direct_target_with_options(&cfg, &pinned_remote, &opts).unwrap();
        assert_eq!(
            pinned.known_hosts_status,
            HostKeyTrustStatus::Pinned(vec![pinned_fp.into()])
        );
        assert_eq!(pinned.host_keys, vec![pinned_fp]);

        // ProxyJump fails closed.
        let proxied_remote = RemoteConfig {
            host: "proxied".into(),
            ..remote
        };
        assert!(matches!(
            resolve_direct_target_with_options(&cfg, &proxied_remote, &opts),
            Err(DirectResolveError::UnsupportedProxyConfig(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
