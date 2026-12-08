//! Userspace WireGuard integration (`thurm-wg`): secure secret-file loading, pooled
//! `Arc<WgTunnel>` lifecycle management, reusable async TCP dialing, and loopback bridging for
//! desktop `ssh`.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fmt;
use std::net::{IpAddr, SocketAddr, SocketAddrV4};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use sha2::{Digest, Sha256};
use thurm_config::{
    RedactedSecret, WG_DEFAULT_KEEPALIVE_SECS, WG_DEFAULT_MTU, WG_MAX_MTU, WG_MIN_MTU,
    WireGuardConfig, expand_home,
};
use thurm_wg::config::MAX_CONF_BYTES;
use thurm_wg::{IpCidr, PublicKey, SecretKey, WgConfig, WgEndpoint, WgError, WgPeerConfig, WgTunnel};
use zeroize::Zeroizing;

use crate::ssh::{Ssh, SshError, check_forwards};

const MAX_KEY_FILE_BYTES: usize = 4096;
const MAX_ALLOWED_IPS: usize = 256;
const MAX_POOLED_TUNNELS: usize = 16;
const DEFAULT_POOL_IDLE_TTL: Duration = Duration::from_secs(60);
const WG_POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const BRIDGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BRIDGE_CONNS: usize = 64;

/// Boxed async bidirectional byte stream (`tokio::net::TcpStream`, `thurm_wg::WgTcpStream`, etc.).
pub trait AsyncStream:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static
{
}

impl<T> AsyncStream for T where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static
{
}

pub type BoxedAsyncStream = Box<dyn AsyncStream>;

/// Reusable async TCP dialer: either OS TCP or tunneled through a pooled `WgTunnel`.
#[derive(Clone)]
pub enum TcpDialer {
    Direct,
    WireGuard(Arc<WgTunnel>),
}

impl fmt::Debug for TcpDialer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Direct => f.write_str("TcpDialer::Direct"),
            Self::WireGuard(tunnel) => f
                .debug_tuple("TcpDialer::WireGuard")
                .field(&tunnel.local_udp_addr())
                .finish(),
        }
    }
}

impl TcpDialer {
    /// Return the underlying WireGuard tunnel, if any.
    pub fn tunnel(&self) -> Option<&Arc<WgTunnel>> {
        match self {
            Self::Direct => None,
            Self::WireGuard(t) => Some(t),
        }
    }

    /// Dial `host:port` asynchronously using this dialer, bounded by `timeout`.
    pub async fn connect(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<BoxedAsyncStream, WgError> {
        match self {
            Self::Direct => {
                let fut = tokio::net::TcpStream::connect((host, port));
                let stream = tokio::time::timeout(timeout, fut)
                    .await
                    .map_err(|_| WgError::ConnectTimeout)??;
                let _ = stream.set_nodelay(true);
                Ok(Box::new(stream))
            }
            Self::WireGuard(tunnel) => {
                let candidates = resolve_addrs_for_tunnel(tunnel, host, port)?;
                let deadline = Instant::now().checked_add(timeout);
                let mut last_err = None;
                for addr in candidates {
                    let rem = deadline
                        .map(|dl| dl.saturating_duration_since(Instant::now()))
                        .unwrap_or(timeout);
                    if rem.is_zero() {
                        last_err = Some(WgError::ConnectTimeout);
                        break;
                    }
                    match tunnel.connect_tcp(addr, rem).await {
                        Ok(stream) => return Ok(Box::new(stream)),
                        Err(e) => last_err = Some(e),
                    }
                }
                Err(last_err.unwrap_or_else(|| {
                    WgError::ResolveFailed(format!("{host}:{port}: no usable address"))
                }))
            }
        }
    }

    /// Dial a concrete `SocketAddr` asynchronously using this dialer, bounded by `timeout`.
    pub async fn connect_addr(
        &self,
        addr: SocketAddr,
        timeout: Duration,
    ) -> Result<BoxedAsyncStream, WgError> {
        match self {
            Self::Direct => {
                let stream = tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr))
                    .await
                    .map_err(|_| WgError::ConnectTimeout)??;
                let _ = stream.set_nodelay(true);
                Ok(Box::new(stream))
            }
            Self::WireGuard(tunnel) => {
                let stream = tunnel.connect_tcp(normalize_socket_addr(addr), timeout).await?;
                Ok(Box::new(stream))
            }
        }
    }
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => ip,
        },
    }
}

fn normalize_socket_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V4(_) => addr,
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::V4(SocketAddrV4::new(v4, v6.port())),
            None => addr,
        },
    }
}

fn parse_ip_literal(host: &str) -> Option<IpAddr> {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    unbracketed.parse::<IpAddr>().ok().map(normalize_ip)
}

fn resolve_addrs_for_tunnel(
    tunnel: &WgTunnel,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, WgError> {
    if port == 0 {
        return Err(WgError::Config("destination port must be non-zero".into()));
    }
    let cfg = tunnel.config();
    let Some(ip) = parse_ip_literal(host) else {
        return Err(WgError::Config(format!(
            "target host {host:?} must be an IPv4 or IPv6 literal when using WireGuard \
             (OS DNS resolution is disabled inside the tunnel to prevent DNS leaks)"
        )));
    };
    if !cfg.matches_allowed_ips(ip) || !cfg.has_address_family(ip) {
        return Err(WgError::AddressNotAllowed(ip));
    }
    Ok(vec![SocketAddr::new(ip, port)])
}

fn resolve_addrs_for_tunnel_sync(
    tunnel: &WgTunnel,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, WgError> {
    resolve_addrs_for_tunnel(tunnel, host, port)
}

/// Securely read a secret file (e.g. `private_key_file`, `preshared_key_file`, `config_file`).
///
/// Opens with `O_RDONLY | O_NONBLOCK | O_CLOEXEC` (following symlinks so Nix / Home Manager
/// dotfiles work), checks via `fstat` that the target is a regular file owned by the current
/// user with no group/other permissions (`mode & 0o077 == 0`), and performs a bounded read into
/// a zeroized buffer. Never embeds secret contents in errors.
pub fn read_secret_file(raw_path: &str, max_bytes: usize) -> Result<Zeroizing<String>, String> {
    read_bounded_user_file(raw_path, max_bytes, true, false)
}

/// Safely read a `wg-quick` `.conf` file for inline import into `0o600` `settings.toml`.
///
/// Walks path components without following untrusted intermediate directory symlinks (handling
/// macOS canonicalized `/tmp`, `/var`, `/etc` system prefixes safely), opens the final file with
/// `O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC`, checks via `fstat` that the target is a
/// regular file owned by the current user and NOT group/world-writable (`mode & 0o022 == 0`), and
/// performs a bounded read (`<= MAX_CONF_BYTES`) into a zeroized buffer. Permits `0o644`/`0o640`
/// files exported by routers/VPN tools into `~/Downloads` because their parsed fields are
/// immediately written to `0o600` `settings.toml`. Never embeds secret contents in errors.
pub fn read_conf_file_for_import(raw_path: &str) -> Result<Zeroizing<String>, String> {
    read_bounded_user_file(raw_path, MAX_CONF_BYTES, false, true)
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

fn open_file_nofollow_components(expanded: &Path) -> Result<OwnedFd, String> {
    let abs = if expanded.is_absolute() {
        expanded.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("cannot resolve current directory: {e}"))?
            .join(expanded)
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
                return Err(format!(
                    "{}: parent directory traversal ('..') is not allowed when importing .conf files",
                    expanded.display()
                ));
            }
            Component::Normal(seg) => {
                let c = CString::new(seg.as_bytes())
                    .map_err(|_| "secret file path contains interior NUL byte".to_owned())?;
                parts.push(c);
            }
            Component::Prefix(_) => {
                return Err(format!("{}: unsupported path prefix", expanded.display()));
            }
        }
    }
    let Some((file_name, dir_parts)) = parts.split_last() else {
        return Err(format!("{} is not a regular file", expanded.display()));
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
        return Err(format!("cannot open root directory: {err}"));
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
                return Err(format!(
                    "{}: symlinked directories or .conf files cannot be imported inline (choose Link file path or select the target file)",
                    expanded.display()
                ));
            }
            return Err(format!("cannot open {}: {err}", expanded.display()));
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
            return Err(format!(
                "{}: symlinked .conf files cannot be imported inline (choose Link file path or select the target file)",
                expanded.display()
            ));
        }
        return Err(format!("cannot open {}: {err}", expanded.display()));
    }
    // SAFETY: `file_fd` is a newly opened file descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(file_fd) })
}

fn read_bounded_user_file(
    raw_path: &str,
    max_bytes: usize,
    require_private_mode: bool,
    no_follow: bool,
) -> Result<Zeroizing<String>, String> {
    let trimmed_path = raw_path.trim();
    if trimmed_path.is_empty() {
        return Err("secret file path cannot be empty".into());
    }
    if trimmed_path.contains('\0') {
        return Err("secret file path must not contain NUL bytes".into());
    }
    let expanded = expand_home(trimmed_path);

    let owned = if no_follow {
        open_file_nofollow_components(&expanded)?
    } else {
        let c_path = CString::new(expanded.as_os_str().as_bytes())
            .map_err(|_| "secret file path contains interior NUL byte".to_owned())?;
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("cannot open {}: {err}", expanded.display()));
        }
        // SAFETY: `fd` is a newly opened, valid file descriptor owned exclusively by this function.
        unsafe { OwnedFd::from_raw_fd(fd) }
    };

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("cannot stat {}: {err}", expanded.display()));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(format!("{} is not a regular file", expanded.display()));
    }
    let uid = unsafe { libc::geteuid() };
    if st.st_uid != uid {
        return Err(format!(
            "{} must be owned by the current user",
            expanded.display()
        ));
    }
    if require_private_mode {
        if (st.st_mode & 0o077) != 0 {
            return Err(format!(
                "{} permissions are too open (require 0600 or 0400)",
                expanded.display()
            ));
        }
    } else if (st.st_mode & 0o022) != 0 {
        return Err(format!(
            "{} permissions are too open (group/world writable; remove write bits before importing)",
            expanded.display()
        ));
    }
    if st.st_size < 0 || (st.st_size as u64) > max_bytes as u64 {
        return Err(format!(
            "{} exceeds maximum size of {max_bytes} bytes",
            expanded.display()
        ));
    }

    let file = std::fs::File::from(owned);
    let cap_hint = usize::try_from(st.st_size).ok();
    let label = expanded.display().to_string();
    read_bounded_utf8_trimmed(file, cap_hint, max_bytes, &label)
}

fn read_bounded_utf8_trimmed(
    mut reader: impl std::io::Read,
    cap_hint: Option<usize>,
    max_bytes: usize,
    label: &str,
) -> Result<Zeroizing<String>, String> {
    // Pre-allocate once at the bounded size so Vec never reallocates and leaves unzeroized
    // plaintext key material behind on the heap.
    let cap = cap_hint
        .unwrap_or(max_bytes)
        .min(max_bytes)
        .saturating_add(1);
    let mut buf = Zeroizing::new(vec![0u8; cap]);
    let mut n = 0usize;
    loop {
        if n >= buf.len() {
            return Err(format!("{label} exceeds maximum size of {max_bytes} bytes"));
        }
        match reader.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => {
                n += k;
                if n > max_bytes {
                    return Err(format!("{label} exceeds maximum size of {max_bytes} bytes"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("cannot read {label}: {e}")),
        }
    }
    let text =
        std::str::from_utf8(&buf[..n]).map_err(|_| format!("{label} is not valid UTF-8"))?;
    let trimmed = Zeroizing::new(text.trim().to_owned());
    if trimmed.is_empty() {
        return Err(format!("{label} is empty"));
    }
    Ok(trimmed)
}

/// Read a bounded `wg-quick` `.conf` document from an arbitrary reader (e.g. stdin `-`),
/// capping at [`MAX_CONF_BYTES`] and zeroizing temporary buffers. Never embeds secret contents in errors.
pub fn read_conf_from_reader(reader: impl std::io::Read) -> Result<Zeroizing<String>, String> {
    read_bounded_utf8_trimmed(reader, None, MAX_CONF_BYTES, "WireGuard config")
}

fn normalize_linked_conf_path(trimmed_path: &str) -> Result<String, String> {
    let p = Path::new(trimmed_path);
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "{trimmed_path}: parent directory traversal ('..') is not allowed when linking .conf files"
        ));
    }
    if trimmed_path.starts_with("~/") {
        return Ok(trimmed_path.to_owned());
    }
    if p.is_absolute() {
        // Clean `./` segments while preserving symlinks (including final Nix/Home Manager links).
        let mut cleaned = std::path::PathBuf::new();
        for c in p.components() {
            if !matches!(c, Component::CurDir) {
                cleaned.push(c);
            }
        }
        return cleaned
            .into_os_string()
            .into_string()
            .map_err(|_| format!("{trimmed_path}: path is not valid UTF-8"));
    }
    let cwd =
        std::env::current_dir().map_err(|e| format!("cannot resolve current directory: {e}"))?;
    let mut cleaned = cwd;
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(seg) => cleaned.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("{trimmed_path}: unsupported relative path"));
            }
        }
    }
    cleaned
        .into_os_string()
        .into_string()
        .map_err(|_| format!("{trimmed_path}: path is not valid UTF-8"))
}

/// Validate and atomically import a `wg-quick` `.conf` file into `[wireguard.<name>]` in
/// `settings.toml` beside `config_path`, either inlining parsed keys (`reference_file = false`,
/// enforcing symlink-safe bounded reads) or referencing a `0o600`/`0o400` file via `config_file`
/// (`reference_file = true`).
pub fn import_wg_quick_conf_file(
    config_path: &Path,
    name: &str,
    conf_path: &str,
    reference_file: bool,
) -> Result<(), String> {
    thurm_config::validate_wireguard_name(name)?;
    let trimmed_path = conf_path.trim();
    if trimmed_path.is_empty() {
        return Err("WireGuard .conf path cannot be empty".into());
    }
    if trimmed_path.contains('\0') {
        return Err("WireGuard .conf path must not contain NUL bytes".into());
    }

    let profile = if reference_file {
        let linked_path = normalize_linked_conf_path(trimmed_path)?;
        let contents = read_secret_file(&linked_path, MAX_CONF_BYTES)?;
        WgConfig::from_wg_quick(&contents).map_err(|e| format!("wireguard: {e}"))?;
        let _ = thurm_config::parse_wg_quick_conf(&contents)?;
        WireGuardConfig {
            config_file: Some(linked_path),
            ..Default::default()
        }
    } else {
        let contents = read_conf_file_for_import(trimmed_path)?;
        WgConfig::from_wg_quick(&contents).map_err(|e| format!("wireguard: {e}"))?;
        thurm_config::parse_wg_quick_conf(&contents)?
    };

    thurm_config::upsert_wireguard_profile_with_validator(
        config_path,
        name,
        &profile,
        false,
        |resolved| resolve_wg_config(name, resolved).map(|_| ()),
    )
}

/// Validate and atomically import a `wg-quick` `.conf` document from `reader` (e.g. stdin `-`)
/// into `[wireguard.<name>]` in `settings.toml` beside `config_path`, bounded at [`MAX_CONF_BYTES`].
pub fn import_wg_quick_conf_reader(
    config_path: &Path,
    name: &str,
    reader: impl std::io::Read,
) -> Result<(), String> {
    thurm_config::validate_wireguard_name(name)?;
    let contents = read_conf_from_reader(reader)?;
    WgConfig::from_wg_quick(&contents).map_err(|e| format!("wireguard: {e}"))?;
    let profile = thurm_config::parse_wg_quick_conf(&contents)?;

    thurm_config::upsert_wireguard_profile_with_validator(
        config_path,
        name,
        &profile,
        false,
        |resolved| resolve_wg_config(name, resolved).map(|_| ()),
    )
}

fn parse_cidrs_csv(raw: &str, label: &str) -> Result<Vec<IpCidr>, String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err(format!("{label}: empty CIDR entry"));
        }
        let cidr: IpCidr = trimmed.parse().map_err(|e| format!("{label}: {e}"))?;
        out.push(cidr);
    }
    if out.is_empty() {
        return Err(format!("{label}: missing CIDR address"));
    }
    Ok(out)
}

fn parse_allowed_ips_list(items: &[String], label: &str) -> Result<Vec<IpCidr>, String> {
    if items.is_empty() {
        return Err(format!("{label}: allowed_ips must not be empty"));
    }
    if items.len() > MAX_ALLOWED_IPS {
        return Err(format!(
            "{label}: allowed_ips exceeds maximum of {MAX_ALLOWED_IPS} entries"
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let cidr: IpCidr = item.trim().parse().map_err(|e| format!("{label}: {e}"))?;
        out.push(cidr);
    }
    Ok(out)
}

fn default_allowed_ips() -> Vec<IpCidr> {
    vec![
        "0.0.0.0/0".parse().expect("valid IPv4 default CIDR"),
        "::/0".parse().expect("valid IPv6 default CIDR"),
    ]
}

fn clamp_mtu(mtu: u16, label: &str) -> Result<u16, String> {
    if mtu == 0 {
        return Err(format!("{label}: MTU must be non-zero"));
    }
    Ok(mtu.clamp(WG_MIN_MTU, WG_MAX_MTU))
}

fn keepalive_from_secs(secs: u16) -> Option<u16> {
    if secs == 0 { None } else { Some(secs) }
}

/// Converts a named `[wireguard.<name>]` [`WireGuardConfig`] (loading any secret files via
/// [`read_secret_file`]) into an inline [`WireGuardSpec`] ready for `thurm-direct`.
pub fn wireguard_spec_from_config(
    name: &str,
    cfg: &WireGuardConfig,
) -> Result<WireGuardSpec, String> {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;

    let resolved = resolve_wg_config(name, cfg)?;
    let priv_b64 = Zeroizing::new(BASE64.encode(resolved.private_key.as_bytes()));
    let psk_b64 = resolved
        .peer
        .preshared_key
        .as_ref()
        .map(|k| RedactedSecret::from(BASE64.encode(k.as_bytes()).as_str()));
    let addresses = resolved
        .addresses
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let allowed_ips = resolved
        .peer
        .allowed_ips
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    Ok(WireGuardSpec {
        profile: Some(name.to_owned()),
        conf: None,
        endpoint: Some(resolved.peer.endpoint.to_string()),
        server_public_key: Some(resolved.peer.public_key.to_base64()),
        private_key: Some(RedactedSecret::from(priv_b64.as_str())),
        preshared_key: psk_b64,
        address: Some(addresses),
        mtu: Some(resolved.mtu),
        persistent_keepalive_secs: Some(resolved.peer.persistent_keepalive.unwrap_or(0)),
        allowed_ips: Some(allowed_ips),
    })
}

/// Resolve a `thurm-config` [`WireGuardConfig`] profile (loading any secret files securely) into
/// a validated [`WgConfig`].
pub fn resolve_wg_config(name: &str, cfg: &WireGuardConfig) -> Result<WgConfig, String> {
    thurm_config::validate_wireguard_profile(name, cfg)?;
    let label = format!("wireguard.{name}");

    let private_key_override = match (&cfg.private_key, &cfg.private_key_file) {
        (Some(inline), None) => {
            Some(SecretKey::from_base64(inline.expose()).map_err(|e| format!("{label}: {e}"))?)
        }
        (None, Some(path)) => {
            let contents = read_secret_file(path, MAX_KEY_FILE_BYTES)?;
            Some(SecretKey::from_base64(&contents).map_err(|e| format!("{label}: {e}"))?)
        }
        (None, None) => None,
        (Some(_), Some(_)) => {
            return Err(format!(
                "{label}: specify either private_key or private_key_file"
            ));
        }
    };

    let preshared_key_override = match (&cfg.preshared_key, &cfg.preshared_key_file) {
        (Some(inline), None) => {
            Some(SecretKey::from_base64(inline.expose()).map_err(|e| format!("{label}: {e}"))?)
        }
        (None, Some(path)) => {
            let contents = read_secret_file(path, MAX_KEY_FILE_BYTES)?;
            Some(SecretKey::from_base64(&contents).map_err(|e| format!("{label}: {e}"))?)
        }
        (None, None) => None,
        (Some(_), Some(_)) => {
            return Err(format!(
                "{label}: specify either preshared_key or preshared_key_file"
            ));
        }
    };

    let resolved = if let Some(config_file) = &cfg.config_file {
        let conf_text = read_secret_file(config_file, MAX_CONF_BYTES)?;
        let mut base = WgConfig::from_wg_quick(&conf_text).map_err(|e| format!("{label}: {e}"))?;
        if let Some(sk) = private_key_override {
            base.private_key = sk;
        }
        if let Some(psk) = preshared_key_override {
            base.peer.preshared_key = Some(psk);
        }
        if let Some(ep) = &cfg.endpoint {
            base.peer.endpoint = WgEndpoint::parse(ep).map_err(|e| format!("{label}: {e}"))?;
        }
        if let Some(pk) = &cfg.server_public_key {
            base.peer.public_key =
                PublicKey::from_base64(pk).map_err(|e| format!("{label}: {e}"))?;
        }
        if let Some(addr) = &cfg.address {
            base.addresses = parse_cidrs_csv(addr, &label)?;
        }
        if let Some(mtu) = cfg.mtu {
            base.mtu = clamp_mtu(mtu, &label)?;
        }
        if let Some(ka) = cfg.persistent_keepalive_secs {
            base.peer.persistent_keepalive = keepalive_from_secs(ka);
        }
        if let Some(ips) = &cfg.allowed_ips {
            base.peer.allowed_ips = parse_allowed_ips_list(ips, &label)?;
        }
        base
    } else {
        let private_key =
            private_key_override.ok_or_else(|| format!("{label}: missing private key"))?;
        let public_key = cfg
            .server_public_key
            .as_deref()
            .ok_or_else(|| format!("{label}: missing server_public_key"))
            .and_then(|s| PublicKey::from_base64(s).map_err(|e| format!("{label}: {e}")))?;
        let endpoint = cfg
            .endpoint
            .as_deref()
            .ok_or_else(|| format!("{label}: missing endpoint"))
            .and_then(|s| WgEndpoint::parse(s).map_err(|e| format!("{label}: {e}")))?;
        let addresses = cfg
            .address
            .as_deref()
            .ok_or_else(|| format!("{label}: missing address"))
            .and_then(|s| parse_cidrs_csv(s, &label))?;
        let mtu = match cfg.mtu {
            Some(m) => clamp_mtu(m, &label)?,
            None => WG_DEFAULT_MTU,
        };
        let persistent_keepalive = match cfg.persistent_keepalive_secs {
            Some(secs) => keepalive_from_secs(secs),
            None => Some(WG_DEFAULT_KEEPALIVE_SECS),
        };
        let allowed_ips = match &cfg.allowed_ips {
            Some(ips) => parse_allowed_ips_list(ips, &label)?,
            None => default_allowed_ips(),
        };
        WgConfig {
            private_key,
            addresses,
            mtu,
            dns: Vec::new(),
            peer: WgPeerConfig {
                public_key,
                preshared_key: preshared_key_override,
                endpoint,
                allowed_ips,
                persistent_keepalive,
            },
        }
    };

    resolved.validate().map_err(|e| format!("{label}: {e}"))?;
    Ok(resolved)
}

/// Inline WireGuard specification passed from mobile / JSON callers (no filesystem paths).
#[derive(Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct WireGuardSpec {
    /// Optional profile name used to share a pooled [`WgTunnel`] across connections.
    pub profile: Option<String>,
    /// Optional `wg-quick` `.conf` document (secrets redacted in `Debug`, zeroized on drop).
    #[serde(alias = "wg_quick")]
    pub conf: Option<RedactedSecret>,
    pub endpoint: Option<String>,
    pub server_public_key: Option<String>,
    pub private_key: Option<RedactedSecret>,
    pub preshared_key: Option<RedactedSecret>,
    #[serde(alias = "client_ip")]
    pub address: Option<String>,
    pub mtu: Option<u16>,
    #[serde(alias = "persistent_keepalive")]
    pub persistent_keepalive_secs: Option<u16>,
    pub allowed_ips: Option<Vec<String>>,
}

impl fmt::Debug for WireGuardSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireGuardSpec")
            .field("profile", &self.profile)
            .field("conf", &self.conf.as_ref().map(|_| "[REDACTED]"))
            .field("endpoint", &self.endpoint)
            .field("server_public_key", &self.server_public_key)
            .field(
                "private_key",
                &self.private_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "preshared_key",
                &self.preshared_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("address", &self.address)
            .field("mtu", &self.mtu)
            .field("persistent_keepalive_secs", &self.persistent_keepalive_secs)
            .field("allowed_ips", &self.allowed_ips)
            .finish()
    }
}

impl WireGuardSpec {
    /// Validate and resolve this specification into a [`WgConfig`].
    pub fn resolve(&self) -> Result<WgConfig, String> {
        let label = "wireguard";
        let cfg = if let Some(conf) = &self.conf {
            let mut base =
                WgConfig::from_wg_quick(conf.expose()).map_err(|e| format!("{label}: {e}"))?;
            if let Some(ep) = &self.endpoint {
                base.peer.endpoint = WgEndpoint::parse(ep).map_err(|e| format!("{label}: {e}"))?;
            }
            if let Some(pk) = &self.server_public_key {
                base.peer.public_key =
                    PublicKey::from_base64(pk).map_err(|e| format!("{label}: {e}"))?;
            }
            if let Some(sk) = &self.private_key {
                base.private_key =
                    SecretKey::from_base64(sk.expose()).map_err(|e| format!("{label}: {e}"))?;
            }
            if let Some(psk) = &self.preshared_key {
                base.peer.preshared_key = Some(
                    SecretKey::from_base64(psk.expose()).map_err(|e| format!("{label}: {e}"))?,
                );
            }
            if let Some(addr) = &self.address {
                base.addresses = parse_cidrs_csv(addr, label)?;
            }
            if let Some(mtu) = self.mtu {
                base.mtu = clamp_mtu(mtu, label)?;
            }
            if let Some(ka) = self.persistent_keepalive_secs {
                base.peer.persistent_keepalive = keepalive_from_secs(ka);
            }
            if let Some(ips) = &self.allowed_ips {
                base.peer.allowed_ips = parse_allowed_ips_list(ips, label)?;
            }
            base
        } else {
            let private_key = self
                .private_key
                .as_ref()
                .ok_or_else(|| "wireguard: missing private_key".to_owned())
                .and_then(|s| {
                    SecretKey::from_base64(s.expose()).map_err(|e| format!("{label}: {e}"))
                })?;
            let public_key = self
                .server_public_key
                .as_deref()
                .ok_or_else(|| "wireguard: missing server_public_key".to_owned())
                .and_then(|s| PublicKey::from_base64(s).map_err(|e| format!("{label}: {e}")))?;
            let preshared_key = match &self.preshared_key {
                Some(s) => {
                    Some(SecretKey::from_base64(s.expose()).map_err(|e| format!("{label}: {e}"))?)
                }
                None => None,
            };
            let endpoint = self
                .endpoint
                .as_deref()
                .ok_or_else(|| "wireguard: missing endpoint".to_owned())
                .and_then(|s| WgEndpoint::parse(s).map_err(|e| format!("{label}: {e}")))?;
            let addresses = self
                .address
                .as_deref()
                .ok_or_else(|| "wireguard: missing address".to_owned())
                .and_then(|s| parse_cidrs_csv(s, label))?;
            let mtu = match self.mtu {
                Some(m) => clamp_mtu(m, label)?,
                None => WG_DEFAULT_MTU,
            };
            let persistent_keepalive = match self.persistent_keepalive_secs {
                Some(secs) => keepalive_from_secs(secs),
                None => Some(WG_DEFAULT_KEEPALIVE_SECS),
            };
            let allowed_ips = match &self.allowed_ips {
                Some(ips) => parse_allowed_ips_list(ips, label)?,
                None => default_allowed_ips(),
            };
            WgConfig {
                private_key,
                addresses,
                mtu,
                dns: Vec::new(),
                peer: WgPeerConfig {
                    public_key,
                    preshared_key,
                    endpoint,
                    allowed_ips,
                    persistent_keepalive,
                },
            }
        };
        cfg.validate().map_err(|e| format!("{label}: {e}"))?;
        Ok(cfg)
    }

    /// Pool key used by [`WgPool`]. Never includes key material.
    pub fn pool_key(&self, resolved: &WgConfig) -> String {
        if let Some(profile) = self.profile.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return format!("profile:{profile}");
        }
        let fp = config_fingerprint(resolved);
        let mut hex = String::with_capacity(32);
        for b in &fp[..16] {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
        }
        format!("anon:{hex}")
    }
}

/// Parse either a JSON [`WireGuardSpec`] or a raw `wg-quick` `.conf` document.
pub fn resolve_wg_input(input: &str) -> Result<WgConfig, String> {
    if input.len() > MAX_CONF_BYTES {
        return Err(format!(
            "wireguard configuration exceeds maximum size of {MAX_CONF_BYTES} bytes"
        ));
    }
    let trimmed = input.trim();
    if trimmed.starts_with('{') {
        let spec: WireGuardSpec =
            serde_json::from_str(trimmed).map_err(|e| format!("wireguard JSON: {e}"))?;
        spec.resolve()
    } else {
        WgConfig::from_wg_quick(input).map_err(|e| format!("wireguard: {e}"))
    }
}

/// Cryptographic digest of a [`WgConfig`] used to detect profile changes without keeping raw keys
/// in pool comparison state.
pub fn config_fingerprint(cfg: &WgConfig) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(cfg.private_key.as_bytes());
    h.update([0u8]);
    h.update(cfg.peer.public_key.as_bytes());
    h.update([0u8]);
    match &cfg.peer.preshared_key {
        Some(psk) => {
            h.update([1u8]);
            h.update(psk.as_bytes());
        }
        None => h.update([0u8]),
    }
    h.update(cfg.mtu.to_le_bytes());
    match cfg.peer.persistent_keepalive {
        Some(ka) => {
            h.update([1u8]);
            h.update(ka.to_le_bytes());
        }
        None => h.update([0u8]),
    }
    let ep = cfg.peer.endpoint.to_string();
    h.update((ep.len() as u64).to_le_bytes());
    h.update(ep.as_bytes());
    h.update((cfg.addresses.len() as u64).to_le_bytes());
    for cidr in &cfg.addresses {
        let s = cidr.to_string();
        h.update((s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    }
    h.update((cfg.peer.allowed_ips.len() as u64).to_le_bytes());
    for cidr in &cfg.peer.allowed_ips {
        let s = cidr.to_string();
        h.update((s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    }
    h.finalize().into()
}

struct PooledTunnel {
    tunnel: Arc<WgTunnel>,
    fingerprint: [u8; 32],
    last_used: Instant,
}

type WgResolveSlot = Arc<Mutex<Option<Result<Vec<SocketAddr>, String>>>>;

struct PendingDns {
    fingerprint: [u8; 32],
    generation: u64,
    result: WgResolveSlot,
}

struct PoolInner {
    tunnels: HashMap<String, PooledTunnel>,
    in_flight: HashSet<String>,
    pending_dns: HashMap<String, PendingDns>,
    next_dns_gen: u64,
    stop: bool,
    reaper_started: bool,
}

struct PoolState {
    inner: Mutex<PoolInner>,
    cv: Condvar,
    idle_ttl: Duration,
}

/// Shared pool of active [`WgTunnel`] instances keyed by WireGuard profile name.
///
/// Reuses one WireGuard tunnel across multiple panes, reconnects, and SSH/direct channels,
/// detects configuration changes via [`config_fingerprint`], and tears down idle tunnels after
/// `idle_ttl` (or explicitly on reload/disconnect).
pub struct WgPool {
    state: Arc<PoolState>,
    reaper: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Default for WgPool {
    fn default() -> Self {
        Self::new()
    }
}

/// Maximum concurrent blocking OS DNS lookup threads for WireGuard hostname endpoints.
const MAX_WG_DNS_THREADS: usize = 8;

/// Outcome of a cancellable [`WgPool::get_or_connect_cancellable`] acquisition.
#[derive(Debug)]
pub enum WgAcquire {
    Connected(Arc<WgTunnel>),
    Cancelled,
}

type WgEndpointResolver = dyn Fn(&str, u16) -> Result<Vec<SocketAddr>, WgError> + Send + Sync;

fn default_wg_endpoint_resolver(host: &str, port: u16) -> Result<Vec<SocketAddr>, WgError> {
    use std::net::ToSocketAddrs;
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| WgError::ResolveFailed(format!("{host}:{port}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(WgError::ResolveFailed(format!(
            "{host}:{port} resolved to no usable addresses"
        )));
    }
    Ok(addrs)
}

impl WgPool {
    /// Global shared pool used by desktop supervisors and mobile connections.
    pub fn shared() -> &'static Self {
        static POOL: std::sync::OnceLock<WgPool> = std::sync::OnceLock::new();
        POOL.get_or_init(WgPool::new)
    }

    pub fn new() -> Self {
        Self::with_idle_ttl(DEFAULT_POOL_IDLE_TTL)
    }

    pub fn with_idle_ttl(idle_ttl: Duration) -> Self {
        Self {
            state: Arc::new(PoolState {
                inner: Mutex::new(PoolInner {
                    tunnels: HashMap::new(),
                    in_flight: HashSet::new(),
                    pending_dns: HashMap::new(),
                    next_dns_gen: 0,
                    stop: false,
                    reaper_started: false,
                }),
                cv: Condvar::new(),
                idle_ttl,
            }),
            reaper: Mutex::new(None),
        }
    }

    fn ensure_reaper(&self) {
        let mut handle_slot = self.reaper.lock();
        if handle_slot.is_some() {
            return;
        }
        {
            let mut inner = self.state.inner.lock();
            if inner.stop || inner.reaper_started {
                return;
            }
            inner.reaper_started = true;
        }
        let state = Arc::clone(&self.state);
        let tick = (state.idle_ttl / 2).clamp(Duration::from_millis(20), Duration::from_secs(15));
        match std::thread::Builder::new()
            .name("thurm-wg-pool-reaper".into())
            .spawn(move || {
                let mut guard = state.inner.lock();
                while !guard.stop {
                    let _ = state.cv.wait_for(&mut guard, tick);
                    if guard.stop {
                        break;
                    }
                    let evicted = take_idle_locked(&mut guard, state.idle_ttl);
                    drop(guard);
                    drop(evicted);
                    guard = state.inner.lock();
                }
            }) {
            Ok(h) => *handle_slot = Some(h),
            Err(e) => {
                log::warn!("cannot start WireGuard pool reaper thread: {e}");
                self.state.inner.lock().reaper_started = false;
            }
        }
    }

    /// Borrow an existing live [`WgTunnel`] matching `config`, or connect a fresh one.
    ///
    /// Never holds the pool mutex across `WgTunnel::connect` or tunnel teardown.
    pub fn get_or_connect(
        &self,
        profile_key: &str,
        config: WgConfig,
    ) -> Result<Arc<WgTunnel>, WgError> {
        match self.get_or_connect_inner(profile_key, config, None)? {
            WgAcquire::Connected(tunnel) => Ok(tunnel),
            WgAcquire::Cancelled => Err(WgError::ConnectTimeout),
        }
    }

    /// Like [`WgPool::get_or_connect`], returning [`WgAcquire::Cancelled`] promptly when `cancel`
    /// becomes `true` while waiting on another consumer's in-flight dial or before returning a
    /// freshly connected tunnel, without cancelling another borrower's dial.
    pub fn get_or_connect_cancellable(
        &self,
        profile_key: &str,
        config: WgConfig,
        cancel: &AtomicBool,
    ) -> Result<WgAcquire, WgError> {
        self.get_or_connect_inner(profile_key, config, Some(cancel))
    }

    /// Wakes threads waiting on an in-flight WireGuard profile dial (for prompt cancellation).
    pub fn notify_waiters(&self) {
        let _guard = self.state.inner.lock();
        self.state.cv.notify_all();
    }

    fn get_or_connect_inner(
        &self,
        profile_key: &str,
        config: WgConfig,
        cancel: Option<&AtomicBool>,
    ) -> Result<WgAcquire, WgError> {
        self.get_or_connect_with_resolver(
            profile_key,
            config,
            cancel,
            Arc::new(default_wg_endpoint_resolver),
        )
    }

    fn resolve_host_cancellable(
        &self,
        profile_key: &str,
        fingerprint: [u8; 32],
        endpoint: (String, u16),
        cancel: &AtomicBool,
        deadline: Instant,
        resolver: Arc<WgEndpointResolver>,
    ) -> Result<Option<Vec<SocketAddr>>, WgError> {
        let (host, port) = endpoint;
        static ACTIVE_DNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        struct DnsSlotGuard;
        impl Drop for DnsSlotGuard {
            fn drop(&mut self) {
                ACTIVE_DNS.fetch_sub(1, Ordering::AcqRel);
            }
        }
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }

        // Join an active lookup for the same (profile_key, fingerprint) if one is already running;
        // otherwise allocate a bounded DNS slot and start a new generation.
        let (my_gen, result) = {
            let mut guard = self.state.inner.lock();
            if let Some(existing) = guard.pending_dns.get(profile_key)
                && existing.fingerprint == fingerprint
            {
                (existing.generation, Arc::clone(&existing.result))
            } else {
                let mut cur = ACTIVE_DNS.load(Ordering::Acquire);
                loop {
                    if cur >= MAX_WG_DNS_THREADS {
                        return Err(WgError::ResolveFailed(
                            "too many concurrent WireGuard endpoint DNS lookups".into(),
                        ));
                    }
                    match ACTIVE_DNS.compare_exchange_weak(
                        cur,
                        cur + 1,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(next) => cur = next,
                    }
                }
                guard.next_dns_gen = guard.next_dns_gen.wrapping_add(1).max(1);
                let my_gen = guard.next_dns_gen;
                let slot: WgResolveSlot = Arc::new(Mutex::new(None));
                guard.pending_dns.insert(
                    profile_key.to_owned(),
                    PendingDns {
                        fingerprint,
                        generation: my_gen,
                        result: Arc::clone(&slot),
                    },
                );
                let result_bg = Arc::clone(&slot);
                let state_bg = Arc::clone(&self.state);
                let key_bg = profile_key.to_owned();
                if let Err(e) = std::thread::Builder::new()
                    .name("thurm-wg-dns".into())
                    .spawn(move || {
                        let _slot = DnsSlotGuard;
                        let res = resolver(&host, port).map_err(|err| err.to_string());
                        *result_bg.lock() = Some(res);
                        let mut g = state_bg.inner.lock();
                        if g.pending_dns
                            .get(&key_bg)
                            .is_some_and(|p| p.generation == my_gen)
                        {
                            g.pending_dns.remove(&key_bg);
                        }
                        state_bg.cv.notify_all();
                    })
                {
                    if guard
                        .pending_dns
                        .get(profile_key)
                        .is_some_and(|p| p.generation == my_gen)
                    {
                        guard.pending_dns.remove(profile_key);
                    }
                    ACTIVE_DNS.fetch_sub(1, Ordering::AcqRel);
                    return Err(WgError::Io(e));
                }
                (my_gen, slot)
            }
        };

        let mut guard = self.state.inner.lock();
        loop {
            if cancel.load(Ordering::Acquire) {
                // Detach this generation so a replacement attempt after reset starts fresh
                // without waiting on stale pre-wake DNS, while any non-cancelled waiter still
                // holds its own `Arc` clone of `result`.
                if guard
                    .pending_dns
                    .get(profile_key)
                    .is_some_and(|p| p.generation == my_gen)
                {
                    guard.pending_dns.remove(profile_key);
                }
                return Ok(None);
            }
            if let Some(res) = result.lock().as_ref().cloned() {
                return res.map(Some).map_err(WgError::ResolveFailed);
            }
            let Some(rem) = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                if guard
                    .pending_dns
                    .get(profile_key)
                    .is_some_and(|p| p.generation == my_gen)
                {
                    guard.pending_dns.remove(profile_key);
                }
                return Err(WgError::ConnectTimeout);
            };
            let _ = self.state.cv.wait_for(&mut guard, rem.min(Duration::from_millis(50)));
        }
    }

    fn get_or_connect_with_resolver(
        &self,
        profile_key: &str,
        config: WgConfig,
        cancel: Option<&AtomicBool>,
        resolver: Arc<WgEndpointResolver>,
    ) -> Result<WgAcquire, WgError> {
        let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
        if is_cancelled() {
            return Ok(WgAcquire::Cancelled);
        }
        let fp = config_fingerprint(&config);
        let wait_deadline = Instant::now() + WG_POOL_WAIT_TIMEOUT;
        let mut stale_to_drop: Vec<Arc<WgTunnel>> = Vec::new();
        let mut resolved_addrs: Option<Vec<SocketAddr>> = None;
        {
            let mut guard = self.state.inner.lock();
            loop {
                if is_cancelled() {
                    drop(guard);
                    drop(stale_to_drop);
                    return Ok(WgAcquire::Cancelled);
                }
                stale_to_drop.extend(take_idle_locked(&mut guard, self.state.idle_ttl));
                if let Some(entry) = guard.tunnels.get_mut(profile_key) {
                    if entry.fingerprint == fp && entry.tunnel.is_alive() {
                        entry.last_used = Instant::now();
                        let tunnel = Arc::clone(&entry.tunnel);
                        drop(guard);
                        drop(stale_to_drop);
                        return Ok(WgAcquire::Connected(tunnel));
                    }
                    if !guard.in_flight.contains(profile_key)
                        && let Some(old) = guard.tunnels.remove(profile_key)
                    {
                        stale_to_drop.push(old.tunnel);
                    }
                }
                if !guard.in_flight.contains(profile_key) {
                    // For cancellable dials to a hostname endpoint, resolve DNS outside `in_flight`
                    // so a reset can release this caller immediately and a replacement dial can
                    // resolve without waiting on or accepting the stale lookup.
                    if resolved_addrs.is_none()
                        && let Some(cancel_tok) = cancel
                        && let thurm_wg::WgEndpoint::Host { ref host, port } = config.peer.endpoint
                    {
                        let host = host.clone();
                        drop(guard);
                        match self.resolve_host_cancellable(
                            profile_key,
                            fp,
                            (host, port),
                            cancel_tok,
                            wait_deadline,
                            Arc::clone(&resolver),
                        )? {
                            Some(addrs) => {
                                resolved_addrs = Some(addrs);
                                guard = self.state.inner.lock();
                                continue;
                            }
                            None => {
                                drop(stale_to_drop);
                                return Ok(WgAcquire::Cancelled);
                            }
                        }
                    }
                    while guard.tunnels.len().saturating_add(guard.in_flight.len())
                        >= MAX_POOLED_TUNNELS
                    {
                        if let Some(victim) = take_oldest_idle_locked(&mut guard) {
                            stale_to_drop.push(victim);
                        } else {
                            drop(guard);
                            drop(stale_to_drop);
                            return Err(WgError::Config(format!(
                                "WireGuard tunnel pool capacity ({MAX_POOLED_TUNNELS}) exhausted"
                            )));
                        }
                    }
                    guard.in_flight.insert(profile_key.to_owned());
                    break;
                }
                let Some(rem) = wait_deadline
                    .checked_duration_since(Instant::now())
                    .filter(|d| !d.is_zero())
                else {
                    drop(guard);
                    drop(stale_to_drop);
                    return Err(WgError::ConnectTimeout);
                };
                let slice = if cancel.is_some() {
                    rem.min(Duration::from_millis(50))
                } else {
                    rem
                };
                let _ = self.state.cv.wait_for(&mut guard, slice);
            }
        }
        drop(stale_to_drop);

        struct InFlightGuard<'a> {
            state: &'a PoolState,
            key: String,
        }
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                let mut guard = self.state.inner.lock();
                guard.in_flight.remove(&self.key);
                self.state.cv.notify_all();
            }
        }
        let _flight = InFlightGuard {
            state: &self.state,
            key: profile_key.to_owned(),
        };

        if is_cancelled() {
            return Ok(WgAcquire::Cancelled);
        }
        let tunnel = if let Some(addrs) = resolved_addrs {
            Arc::new(WgTunnel::connect_with_resolved(config, &addrs)?)
        } else {
            Arc::new(WgTunnel::connect(config)?)
        };
        if is_cancelled() {
            drop(tunnel);
            return Ok(WgAcquire::Cancelled);
        }
        let mut evicted_for_cap: Vec<Arc<WgTunnel>> = Vec::new();
        {
            let mut guard = self.state.inner.lock();
            if !guard.stop {
                if !guard.tunnels.contains_key(profile_key) {
                    while guard.tunnels.len() >= MAX_POOLED_TUNNELS {
                        if let Some(victim) = take_oldest_idle_locked(&mut guard) {
                            evicted_for_cap.push(victim);
                        } else {
                            drop(guard);
                            drop(evicted_for_cap);
                            return Ok(WgAcquire::Connected(tunnel));
                        }
                    }
                }
                if let Some(old) = guard.tunnels.insert(
                    profile_key.to_owned(),
                    PooledTunnel {
                        tunnel: Arc::clone(&tunnel),
                        fingerprint: fp,
                        last_used: Instant::now(),
                    },
                ) {
                    evicted_for_cap.push(old.tunnel);
                }
            }
        }
        drop(evicted_for_cap);
        self.ensure_reaper();
        Ok(WgAcquire::Connected(tunnel))
    }

    /// Evict tunnels that have no external holders (`strong_count == 1`) and have been idle for
    /// at least `idle_ttl`. Returns the count evicted.
    pub fn evict_idle(&self) -> usize {
        let evicted = {
            let mut guard = self.state.inner.lock();
            take_idle_locked(&mut guard, self.state.idle_ttl)
        };
        let n = evicted.len();
        drop(evicted);
        n
    }

    /// Remove and return `profile_key` from the pool so callers can drop it off hot/UI threads.
    #[must_use = "drop returned evicted tunnel off the UI main thread"]
    pub fn take(&self, profile_key: &str) -> Option<Arc<WgTunnel>> {
        let mut guard = self.state.inner.lock();
        guard.tunnels.remove(profile_key).map(|p| p.tunnel)
    }

    /// Remove `profile_key` from the pool and drop it outside the lock. Returns `true` if present.
    pub fn invalidate(&self, profile_key: &str) -> bool {
        let removed = self.take(profile_key);
        let existed = removed.is_some();
        drop(removed);
        existed
    }

    /// Remove `profile_key` only if the cached entry is still `tunnel` (`Arc::ptr_eq`), dropping
    /// it outside the lock. Prevents a stale dial error from evicting a newer healthy tunnel.
    pub fn invalidate_if_same(&self, profile_key: &str, tunnel: &Arc<WgTunnel>) -> bool {
        let removed = {
            let mut guard = self.state.inner.lock();
            if guard
                .tunnels
                .get(profile_key)
                .is_some_and(|e| Arc::ptr_eq(&e.tunnel, tunnel))
            {
                guard.tunnels.remove(profile_key).map(|p| p.tunnel)
            } else {
                None
            }
        };
        let existed = removed.is_some();
        drop(removed);
        existed
    }

    /// Retain only profile keys listed in `keep` (matched either directly or as `profile:<name>`),
    /// returning removed tunnels so callers can drop them off hot/UI threads.
    #[must_use = "drop returned evicted tunnels off the UI main thread"]
    pub fn retain_profiles(&self, keep: &[&str]) -> Vec<Arc<WgTunnel>> {
        let mut guard = self.state.inner.lock();
        let mut dropped = Vec::new();
        let keys: Vec<String> = guard.tunnels.keys().cloned().collect();
        for k in keys {
            let bare = k.strip_prefix("profile:").unwrap_or(&k);
            if !keep.contains(&k.as_str())
                && !keep.contains(&bare)
                && let Some(old) = guard.tunnels.remove(&k)
            {
                dropped.push(old.tunnel);
            }
        }
        dropped
    }

    /// Remove and drop all pooled tunnels outside the lock.
    pub fn clear(&self) {
        let removed: Vec<Arc<WgTunnel>> = {
            let mut guard = self.state.inner.lock();
            guard.tunnels.drain().map(|(_, p)| p.tunnel).collect()
        };
        drop(removed);
    }

    /// Current number of cached tunnels in the pool.
    pub fn len(&self) -> usize {
        self.state.inner.lock().tunnels.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for WgPool {
    fn drop(&mut self) {
        let drained: Vec<Arc<WgTunnel>> = {
            let mut guard = self.state.inner.lock();
            guard.stop = true;
            self.state.cv.notify_all();
            guard.tunnels.drain().map(|(_, p)| p.tunnel).collect()
        };
        if let Some(handle) = self.reaper.lock().take() {
            let _ = handle.join();
        }
        drop(drained);
    }
}

fn take_idle_locked(guard: &mut PoolInner, idle_ttl: Duration) -> Vec<Arc<WgTunnel>> {
    let now = Instant::now();
    let mut stale_keys = Vec::new();
    for (k, entry) in &guard.tunnels {
        if !entry.tunnel.is_alive()
            || (Arc::strong_count(&entry.tunnel) == 1
                && now.saturating_duration_since(entry.last_used) >= idle_ttl)
        {
            stale_keys.push(k.clone());
        }
    }
    stale_keys
        .into_iter()
        .filter_map(|k| guard.tunnels.remove(&k).map(|p| p.tunnel))
        .collect()
}

fn take_oldest_idle_locked(guard: &mut PoolInner) -> Option<Arc<WgTunnel>> {
    let victim = guard
        .tunnels
        .iter()
        .filter(|(_, entry)| Arc::strong_count(&entry.tunnel) == 1)
        .min_by_key(|(_, entry)| entry.last_used)
        .map(|(k, _)| k.clone())?;
    guard.tunnels.remove(&victim).map(|p| p.tunnel)
}

/// Configuration options for [`WgTcpBridge::start_with_options`].
#[derive(Clone, Copy, Debug, Default)]
pub struct WgBridgeOptions {
    /// Optional cap on total accepted TCP connections before the listening socket closes.
    pub max_conns: Option<usize>,
    /// Optional deadline to wait for incoming connections while accepting; once expired, the
    /// listening socket closes (existing active proxy streams continue until closed).
    pub accept_timeout: Option<Duration>,
}

/// Loopback TCP bridge forwarding accepted `127.0.0.1:<ephemeral>` connections to a fixed
/// destination `SocketAddr` through an active [`WgTunnel`].
///
/// Uses a loopback `TcpListener` bounded by `max_conns`, `accept_timeout`, and explicit
/// `stop_accepting()` rather than Unix-domain `ProxyCommand` helpers so system `ssh` works
/// portably across the macOS `.app` sandbox and Linux without requiring external proxy tools
/// (`nc -U`, etc.).
pub struct WgTcpBridge {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    stop_accept_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    shutdown_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WgTcpBridge {
    /// Start a loopback TCP bridge on `127.0.0.1:0` forwarding to `remote_addr` through `tunnel`.
    pub fn start(tunnel: Arc<WgTunnel>, remote_addr: SocketAddr) -> Result<Self, WgError> {
        Self::start_with_options(tunnel, remote_addr, WgBridgeOptions::default())
    }

    /// Start a loopback TCP bridge with explicit acceptance limits (`max_conns`, `accept_timeout`).
    pub fn start_with_options(
        tunnel: Arc<WgTunnel>,
        remote_addr: SocketAddr,
        opts: WgBridgeOptions,
    ) -> Result<Self, WgError> {
        if remote_addr.port() == 0 {
            return Err(WgError::Config("destination port must be non-zero".into()));
        }
        let remote_addr = normalize_socket_addr(remote_addr);
        let cfg = tunnel.config();
        if !cfg.matches_allowed_ips(remote_addr.ip()) || !cfg.has_address_family(remote_addr.ip()) {
            return Err(WgError::AddressNotAllowed(remote_addr.ip()));
        }
        if !tunnel.is_alive() {
            return Err(WgError::TunnelClosed);
        }

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        std_listener.set_nonblocking(true)?;
        let local_addr = std_listener.local_addr()?;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(WgError::Io)?;

        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let (stop_accept_tx, mut stop_accept_rx) = tokio::sync::watch::channel(false);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let thread_stop = Arc::clone(&stop);
        let thread_done = Arc::clone(&done);

        let thread = std::thread::Builder::new()
            .name("thurm-wg-bridge".into())
            .spawn(move || {
                struct DoneGuard(Arc<AtomicBool>);
                impl Drop for DoneGuard {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::Release);
                    }
                }
                let _done_guard = DoneGuard(thread_done);
                let active_conns = Arc::new(AtomicUsize::new(0));
                let conn_done_notify = Arc::new(tokio::sync::Notify::new());
                rt.block_on(async move {
                    if let Ok(listener) = tokio::net::TcpListener::from_std(std_listener) {
                        let accept_deadline = opts.accept_timeout.map(|d| {
                            let now = tokio::time::Instant::now();
                            now.checked_add(d)
                                .unwrap_or_else(|| now + Duration::from_secs(86_400))
                        });
                        let mut accepted_total = 0usize;
                        loop {
                            if thread_stop.load(Ordering::Acquire) || *stop_accept_rx.borrow() {
                                break;
                            }
                            if let Some(max) = opts.max_conns
                                && accepted_total >= max
                            {
                                break;
                            }
                            let accept_fut = listener.accept();
                            let accepted = if let Some(dl) = accept_deadline {
                                let sleep = tokio::time::sleep_until(dl);
                                tokio::pin!(sleep);
                                tokio::select! {
                                    _ = shutdown_rx.changed() => break,
                                    _ = stop_accept_rx.changed() => break,
                                    _ = &mut sleep => break,
                                    res = accept_fut => res,
                                }
                            } else {
                                tokio::select! {
                                    _ = shutdown_rx.changed() => break,
                                    _ = stop_accept_rx.changed() => break,
                                    res = accept_fut => res,
                                }
                            };
                            let Ok((mut local, peer)) = accepted else {
                                break;
                            };
                            if !peer.ip().is_loopback() {
                                continue;
                            }
                            let prev = active_conns.fetch_add(1, Ordering::AcqRel);
                            if prev >= MAX_BRIDGE_CONNS {
                                active_conns.fetch_sub(1, Ordering::AcqRel);
                                continue;
                            }
                            accepted_total += 1;
                            let _ = local.set_nodelay(true);
                            let tunnel = Arc::clone(&tunnel);
                            let conns = Arc::clone(&active_conns);
                            let notify = Arc::clone(&conn_done_notify);
                            let mut conn_shutdown = shutdown_rx.clone();
                            tokio::spawn(async move {
                                struct ConnGuard {
                                    conns: Arc<AtomicUsize>,
                                    notify: Arc<tokio::sync::Notify>,
                                }
                                impl Drop for ConnGuard {
                                    fn drop(&mut self) {
                                        if self.conns.fetch_sub(1, Ordering::AcqRel) == 1 {
                                            self.notify.notify_waiters();
                                        }
                                    }
                                }
                                let _guard = ConnGuard { conns, notify };
                                let connect_res = tokio::select! {
                                    _ = conn_shutdown.changed() => return,
                                    res = tunnel.connect_tcp(remote_addr, BRIDGE_CONNECT_TIMEOUT) => res,
                                };
                                let Ok(mut wg_stream) = connect_res else {
                                    return;
                                };
                                tokio::select! {
                                    _ = conn_shutdown.changed() => {}
                                    _ = tokio::io::copy_bidirectional(&mut local, &mut wg_stream) => {}
                                }
                            });
                            if let Some(max) = opts.max_conns
                                && accepted_total >= max
                            {
                                break;
                            }
                        }
                        // Close the listening socket immediately while keeping established streams live.
                        drop(listener);
                    }

                    while active_conns.load(Ordering::Acquire) > 0 && !*shutdown_rx.borrow() {
                        let notified = conn_done_notify.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if active_conns.load(Ordering::Acquire) == 0 {
                            break;
                        }
                        tokio::select! {
                            _ = shutdown_rx.changed() => break,
                            _ = &mut notified => {}
                        }
                    }
                });
                rt.shutdown_background();
            })
            .map_err(|e| {
                stop.store(true, Ordering::Release);
                done.store(true, Ordering::Release);
                WgError::Io(e)
            })?;

        Ok(Self {
            local_addr,
            stop,
            done,
            stop_accept_tx: Mutex::new(Some(stop_accept_tx)),
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            thread: Some(thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn local_port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Close the accepting TCP listener immediately while allowing already-established
    /// connections to continue running until closed or dropped.
    pub fn stop_accepting(&self) {
        if let Some(tx) = self.stop_accept_tx.lock().as_ref() {
            let _ = tx.send(true);
        }
    }

    /// Whether the bridge thread has exited (no listener and zero active connections).
    pub fn is_finished(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

impl Drop for WgTcpBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(tx) = self.stop_accept_tx.lock().take() {
            let _ = tx.send(true);
        }
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn fallback_host_port_from_target(target: &str) -> (String, u16) {
    let authority = target
        .strip_prefix("ssh://")
        .map(|rest| rest.split('/').next().unwrap_or(rest))
        .unwrap_or(target);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = host_port.strip_prefix('[')
        && let Some((host, after)) = rest.split_once(']')
    {
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(22);
        return (host.to_owned(), port);
    }
    if let Some((host, p)) = host_port.rsplit_once(':')
        && !host.contains(':')
        && let Ok(port) = p.parse::<u16>()
        && port > 0
    {
        return (host.to_owned(), port);
    }
    (host_port.to_owned(), 22)
}

fn validate_host_key_alias(alias: &str) -> Result<(), SshError> {
    if alias.is_empty()
        || alias.starts_with('-')
        || alias.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '\'' | '"' | '\\' | '%' | '*' | '?' | ',')
        })
    {
        return Err(SshError::Attention(format!(
            "invalid ssh HostKeyAlias {alias:?}"
        )));
    }
    Ok(())
}

/// Resolved SSH handle for a remote host, keeping any loopback WireGuard bridge alive for its
/// lifetime and preserving `unbridged_ssh` + `wg_server_public_key` for pairing keys.
pub struct SshEndpoint {
    pub remote: thurm_config::RemoteConfig,
    pub ssh: Ssh,
    pub unbridged_ssh: Ssh,
    pub wg_server_public_key: Option<String>,
    pub _wg_bridge: Option<WgTcpBridge>,
}

/// Resolve `name` in `cfg` into an [`SshEndpoint`], dialing through [`WgPool::shared()`] when
/// `remote.wireguard` is configured.
pub fn ssh_endpoint_for_config(cfg: &thurm_config::Config, name: &str) -> Result<SshEndpoint, String> {
    ssh_endpoint_for_config_with_options(cfg, name, WgBridgeOptions::default())
}

/// Like [`ssh_endpoint_for_config`], passing custom [`WgBridgeOptions`] to [`WgTcpBridge`].
pub fn ssh_endpoint_for_config_with_options(
    cfg: &thurm_config::Config,
    name: &str,
    opts: WgBridgeOptions,
) -> Result<SshEndpoint, String> {
    let r = cfg
        .remote(name)
        .cloned()
        .ok_or_else(|| format!("no remote named {name:?}"))?;
    let ssh = crate::ssh_for_config(cfg, &r)?;
    crate::ssh::prepare_dir().map_err(|e| e.to_string())?;
    if let Some(wg_name) = r.wireguard.as_deref() {
        let wg_profile = cfg
            .wireguard(wg_name)
            .ok_or_else(|| format!("wireguard profile {wg_name:?} not found in config"))?;
        let wg_cfg = resolve_wg_config(wg_name, wg_profile)?;
        let server_pub_b64 = wg_cfg.peer.public_key.to_base64();
        let tunnel = WgPool::shared()
            .get_or_connect(&format!("profile:{wg_name}"), wg_cfg)
            .map_err(|e| format!("wireguard: {e}"))?;
        let (bridged_ssh, bridge) = ssh_over_wireguard_with_options(&ssh, tunnel, opts)
            .map_err(|e| e.to_string())?;
        return Ok(SshEndpoint {
            remote: r,
            ssh: bridged_ssh,
            unbridged_ssh: ssh,
            wg_server_public_key: Some(server_pub_b64),
            _wg_bridge: Some(bridge),
        });
    }
    Ok(SshEndpoint {
        remote: r,
        unbridged_ssh: ssh.clone(),
        ssh,
        wg_server_public_key: None,
        _wg_bridge: None,
    })
}

/// Rewrite `ssh` to dial through a local [`WgTcpBridge`] backed by `tunnel`, preserving `known_hosts`
/// verification against the resolved target hostname (`HostKeyAlias`) and rejecting disallowed
/// SSH forwards (`RemoteForward` / `DynamicForward`).
pub fn ssh_over_wireguard(
    ssh: &Ssh,
    tunnel: Arc<WgTunnel>,
) -> Result<(Ssh, WgTcpBridge), SshError> {
    ssh_over_wireguard_with_options(ssh, tunnel, WgBridgeOptions::default())
}

/// Like [`ssh_over_wireguard`], using explicit [`WgBridgeOptions`].
pub fn ssh_over_wireguard_with_options(
    ssh: &Ssh,
    tunnel: Arc<WgTunnel>,
    opts: WgBridgeOptions,
) -> Result<(Ssh, WgTcpBridge), SshError> {
    let effective = ssh.effective_config()?;
    check_forwards(&effective).map_err(SshError::Attention)?;
    ssh_over_wireguard_from_effective(ssh, &effective, tunnel, opts)
}

/// Like [`ssh_over_wireguard_with_options`], reusing an already-fetched `ssh -G` output
/// (`effective`) so callers that already inspected `ssh -G` avoid spawning `ssh` a second time.
pub fn ssh_over_wireguard_from_effective(
    ssh: &Ssh,
    effective: &str,
    tunnel: Arc<WgTunnel>,
    opts: WgBridgeOptions,
) -> Result<(Ssh, WgTcpBridge), SshError> {
    let mut eff = crate::pairing::parse_effective(effective, &crate::pairing::home());
    if eff.hostname.is_empty() {
        let (fb_host, fb_port) = fallback_host_port_from_target(&ssh.target);
        eff.hostname = fb_host;
        if eff.port == 22 && fb_port != 22 {
            eff.port = fb_port;
        }
    }
    let addrs = resolve_addrs_for_tunnel_sync(&tunnel, &eff.hostname, eff.port).map_err(|e| {
        match e {
            WgError::AddressNotAllowed(_) | WgError::Config(_) => SshError::Attention(e.to_string()),
            other => SshError::Transient(other.to_string()),
        }
    })?;
    let host_key_alias = crate::pairing::known_hosts_name(&eff);
    validate_host_key_alias(&host_key_alias)?;

    let remote_addr = addrs[0];
    let bridge = WgTcpBridge::start_with_options(tunnel, remote_addr, opts).map_err(|e| match e {
        WgError::Config(_) | WgError::AddressNotAllowed(_) => SshError::Attention(e.to_string()),
        other => SshError::Transient(other.to_string()),
    })?;

    let mut bridged = ssh.clone();
    let mut prefix = vec![
        "-o".to_owned(),
        "HostName=127.0.0.1".to_owned(),
        "-o".to_owned(),
        format!("Port={}", bridge.local_port()),
        "-o".to_owned(),
        format!("HostKeyAlias={host_key_alias}"),
        "-o".to_owned(),
        "CheckHostIP=no".to_owned(),
        "-o".to_owned(),
        "ProxyCommand=none".to_owned(),
        "-o".to_owned(),
        "ProxyJump=none".to_owned(),
        "-o".to_owned(),
        "CanonicalizeHostname=no".to_owned(),
    ];
    prefix.extend(bridged.extra);
    bridged.extra = prefix;
    Ok((bridged, bridge))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("thurm-wg-remote-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn secret_file_reads_0600_and_symlinked_nix_style_but_rejects_bad_modes() {
        let dir = temp_dir("secret-files");
        let real_key = dir.join("nix-store-secret.key");
        let priv_b64 = BASE64.encode(SecretKey::generate().as_bytes());
        std::fs::write(&real_key, format!("{priv_b64}\n")).unwrap();
        std::fs::set_permissions(&real_key, std::fs::Permissions::from_mode(0o600)).unwrap();

        let link_key = dir.join("wg-home.key");
        std::os::unix::fs::symlink(&real_key, &link_key).unwrap();
        let read = read_secret_file(link_key.to_str().unwrap(), MAX_KEY_FILE_BYTES).unwrap();
        assert_eq!(read.as_str(), priv_b64);

        // 0644 must be rejected fail-closed.
        let world_readable = dir.join("open.key");
        std::fs::write(&world_readable, &priv_b64).unwrap();
        std::fs::set_permissions(&world_readable, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = read_secret_file(world_readable.to_str().unwrap(), MAX_KEY_FILE_BYTES).unwrap_err();
        assert!(err.contains("permissions are too open"), "{err}");
        assert!(!err.contains(&priv_b64));

        // Directory must be rejected.
        let sub = dir.join("subdir");
        std::fs::create_dir(&sub).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(read_secret_file(sub.to_str().unwrap(), MAX_KEY_FILE_BYTES).is_err());

        // Oversized file must be rejected.
        let big = dir.join("big.key");
        std::fs::write(&big, "A".repeat(MAX_KEY_FILE_BYTES + 10)).unwrap();
        std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_secret_file(big.to_str().unwrap(), MAX_KEY_FILE_BYTES).is_err());

        // Import reader allows 0644 regular file (written to 0600 settings.toml) but rejects symlinks.
        let dl_conf = dir.join("download.conf");
        std::fs::write(&dl_conf, "[Interface]\n").unwrap();
        std::fs::set_permissions(&dl_conf, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            read_conf_file_for_import(dl_conf.to_str().unwrap())
                .unwrap()
                .as_str(),
            "[Interface]"
        );
        let symlink_conf = dir.join("link.conf");
        std::os::unix::fs::symlink(&dl_conf, &symlink_conf).unwrap();
        let sym_err = read_conf_file_for_import(symlink_conf.to_str().unwrap()).unwrap_err();
        assert!(sym_err.contains("symlink"), "{sym_err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_wg_config_merges_wg_quick_with_toml_overrides() {
        let dir = temp_dir("wg-quick-merge");
        let conf_path = dir.join("home.conf");
        let priv_key = SecretKey::generate();
        let peer_pub = SecretKey::generate().public_key();
        let priv_b64 = BASE64.encode(priv_key.as_bytes());
        let conf = format!(
            "[Interface]\nPrivateKey = {priv_b64}\nAddress = 10.66.66.2/24\nMTU = 1360\n\
             [Peer]\nPublicKey = {}\nEndpoint = 127.0.0.1:51820\nAllowedIPs = 10.66.66.0/24\n",
            peer_pub.to_base64()
        );
        std::fs::write(&conf_path, conf).unwrap();
        std::fs::set_permissions(&conf_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let toml_cfg = WireGuardConfig {
            config_file: Some(conf_path.display().to_string()),
            mtu: Some(1400),
            persistent_keepalive_secs: Some(30),
            ..Default::default()
        };
        let resolved = resolve_wg_config("home", &toml_cfg).unwrap();
        assert_eq!(resolved.mtu, 1400);
        assert_eq!(resolved.peer.persistent_keepalive, Some(30));
        assert_eq!(resolved.private_key.as_bytes(), priv_key.as_bytes());
        assert_eq!(resolved.peer.public_key, peer_pub);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pool_reuses_tunnel_evicts_idle_and_replaces_on_config_change() {
        let key_b = SecretKey::generate();
        let pub_b = key_b.public_key();
        let key_a = SecretKey::generate();
        let pub_a = key_a.public_key();

        let cfg_b = WgConfig {
            private_key: key_b,
            addresses: vec!["10.66.66.1/24".parse().unwrap()],
            mtu: 1280,
            dns: vec![],
            peer: WgPeerConfig {
                public_key: pub_a,
                preshared_key: None,
                endpoint: WgEndpoint::Ip("127.0.0.1:1".parse().unwrap()),
                allowed_ips: vec!["10.66.66.2/32".parse().unwrap()],
                persistent_keepalive: None,
            },
        };
        let peer_b = WgTunnel::connect(cfg_b).unwrap();

        let cfg_a1 = WgConfig {
            private_key: key_a,
            addresses: vec!["10.66.66.2/24".parse().unwrap()],
            mtu: 1280,
            dns: vec![],
            peer: WgPeerConfig {
                public_key: pub_b,
                preshared_key: None,
                endpoint: WgEndpoint::Ip(peer_b.local_udp_addr()),
                allowed_ips: vec!["10.66.66.1/32".parse().unwrap()],
                persistent_keepalive: None,
            },
        };
        let mut cfg_a2 = cfg_a1.clone();
        cfg_a2.mtu = 1380;

        let pool = WgPool::with_idle_ttl(Duration::from_millis(40));
        let t1 = pool.get_or_connect("home", cfg_a1.clone()).unwrap();
        let t2 = pool.get_or_connect("home", cfg_a1).unwrap();
        assert!(Arc::ptr_eq(&t1, &t2), "same profile must reuse Arc<WgTunnel>");
        assert_eq!(pool.len(), 1);

        // Changing MTU triggers replacement on next borrow.
        let t3 = pool.get_or_connect("home", cfg_a2).unwrap();
        assert!(!Arc::ptr_eq(&t1, &t3), "changed config must replace tunnel");
        drop(t1);
        drop(t2);

        // While external holder `t3` exists, idle eviction must keep it.
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(pool.evict_idle(), 0);
        assert_eq!(pool.len(), 1);

        // Once all external holders drop, idle eviction tears it down (deadline-polled).
        drop(t3);
        let evict_deadline = Instant::now() + Duration::from_secs(2);
        while !pool.is_empty() && Instant::now() < evict_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pool.len(), 0);
    }

    #[test]
    fn wg_pool_invalidate_if_same_and_capacity_cap() {
        let key_a = SecretKey::generate();
        let (peer_a, peer_b) = thurm_wg::testing::make_peer_pair(1280);
        let pub_b = peer_b.config().peer.public_key;
        let cfg = WgConfig {
            private_key: key_a,
            addresses: vec!["10.66.66.2/24".parse().unwrap()],
            mtu: 1280,
            dns: vec![],
            peer: WgPeerConfig {
                public_key: pub_b,
                preshared_key: None,
                endpoint: WgEndpoint::Ip(peer_b.local_udp_addr()),
                allowed_ips: vec!["10.66.66.1/32".parse().unwrap()],
                persistent_keepalive: None,
            },
        };
        let pool = WgPool::with_idle_ttl(Duration::from_secs(60));
        let t1 = pool.get_or_connect("profile:a", cfg.clone()).unwrap();
        let t_other = Arc::new(peer_a);
        assert!(!pool.invalidate_if_same("profile:a", &t_other));
        assert_eq!(pool.len(), 1);
        assert!(pool.invalidate_if_same("profile:a", &t1));
        assert_eq!(pool.len(), 0);
        drop(t_other);
        drop(t1);

        // Pool cap evicts idle entries when inserting up to/above MAX_POOLED_TUNNELS, and
        // fails closed when MAX_POOLED_TUNNELS active held tunnels exist.
        let mut held = Vec::new();
        for i in 0..MAX_POOLED_TUNNELS {
            let mut c = cfg.clone();
            c.mtu = 1280 + i as u16;
            held.push(pool.get_or_connect(&format!("profile:held-{i}"), c).unwrap());
        }
        assert_eq!(pool.len(), MAX_POOLED_TUNNELS);
        let mut over = cfg.clone();
        over.mtu = 1400;
        let err = pool.get_or_connect("profile:over", over.clone()).unwrap_err();
        assert!(matches!(err, WgError::Config(_)), "{err:?}");

        // Dropping one holder lets the pool evict it as idle and admit the new entry.
        drop(held.pop());
        let _new = pool.get_or_connect("profile:over", over).unwrap();
        assert_eq!(pool.len(), MAX_POOLED_TUNNELS);
        let evicted = pool.retain_profiles(&["profile:over"]);
        assert_eq!(evicted.len(), MAX_POOLED_TUNNELS - 1);
        drop(evicted);
        drop(held);
        drop(peer_b);
    }

    #[tokio::test]
    async fn tcp_dialer_and_bridge_carry_traffic_over_real_wireguard_pair() {
        let (peer_a, peer_b) = thurm_wg::testing::make_peer_pair(1280);
        let peer_a = Arc::new(peer_a);

        // 1. Test async TcpDialer directly.
        let listener1 = peer_b.bind_listener(2301).unwrap();
        let srv1 = tokio::task::spawn_blocking(move || {
            let mut s = listener1.accept(Duration::from_secs(5)).unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"ping");
            s.write_all(b"pong").unwrap();
            s.flush().unwrap();
        });

        let dialer = TcpDialer::WireGuard(Arc::clone(&peer_a));
        let mut stream = dialer
            .connect("10.66.66.1", 2301, Duration::from_secs(5))
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut stream, b"ping")
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::flush(&mut stream).await.unwrap();
        let mut reply = [0u8; 4];
        tokio::io::AsyncReadExt::read_exact(&mut stream, &mut reply)
            .await
            .unwrap();
        assert_eq!(&reply, b"pong");
        srv1.await.unwrap();

        // Hostname target fails closed without OS DNS lookup; disallowed IP fails closed.
        let hostname_err = dialer
            .connect("devbox.internal", 22, Duration::from_secs(1))
            .await;
        assert!(matches!(hostname_err, Err(WgError::Config(_))));
        let disallowed = dialer
            .connect("8.8.8.8", 22, Duration::from_secs(1))
            .await;
        assert!(matches!(disallowed, Err(WgError::AddressNotAllowed(_))));

        // 2. Single-use WgTcpBridge closes listener immediately after 1st connection and self-reaps.
        let listener2 = peer_b.bind_listener(2302).unwrap();
        let srv2 = tokio::task::spawn_blocking(move || {
            let mut s = listener2.accept(Duration::from_secs(5)).unwrap();
            let mut buf = [0u8; 6];
            s.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"bridge");
            s.write_all(b"bridge-ok").unwrap();
            s.flush().unwrap();
            peer_b
        });

        let bridge = WgTcpBridge::start_with_options(
            Arc::clone(&peer_a),
            "10.66.66.1:2302".parse().unwrap(),
            WgBridgeOptions {
                max_conns: Some(1),
                accept_timeout: Some(Duration::from_secs(5)),
            },
        )
        .unwrap();
        let bridge_addr = bridge.local_addr();
        let mut local_tcp = std::net::TcpStream::connect(bridge_addr).unwrap();
        local_tcp.write_all(b"bridge").unwrap();
        local_tcp.flush().unwrap();
        let mut out = [0u8; 9];
        local_tcp.read_exact(&mut out).unwrap();
        assert_eq!(&out, b"bridge-ok");
        drop(local_tcp);
        let _peer_b = srv2.await.unwrap();

        let fin_deadline = Instant::now() + Duration::from_secs(2);
        while !bridge.is_finished() && Instant::now() < fin_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(bridge.is_finished(), "single-use bridge must self-reap after connection closes");
        assert!(std::net::TcpStream::connect(bridge_addr).is_err());

        // 3. Verify ssh_over_wireguard options (ProxyCommand/ProxyJump/CanonicalizeHostname) and
        // non-22 port HostKeyAlias formatting + alias sanitization.
        let non_22 = Ssh::new("ssh://me@10.66.66.1:2222").unwrap();
        let (bridged_2222, bridge_2222) = ssh_over_wireguard(&non_22, Arc::clone(&peer_a)).unwrap();
        assert!(bridged_2222.extra.contains(&"HostKeyAlias=[10.66.66.1]:2222".to_owned()));
        assert!(bridged_2222.extra.contains(&"ProxyCommand=none".to_owned()));
        assert!(bridged_2222.extra.contains(&"ProxyJump=none".to_owned()));
        assert!(bridged_2222.extra.contains(&"CanonicalizeHostname=no".to_owned()));
        bridge_2222.stop_accepting();
        let eff_bad_alias = "hostname 10.66.66.1\nport 22\nhostkeyalias bad*alias\nuser me\n";
        assert!(matches!(
            ssh_over_wireguard_from_effective(
                &non_22,
                eff_bad_alias,
                peer_a,
                WgBridgeOptions::default(),
            ),
            Err(SshError::Attention(_))
        ));
    }

    #[test]
    fn read_conf_file_for_import_rejects_dir_symlink_fifo_and_writable_modes() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "thurm-wg-import-hardening-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let real_dir = base.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();

        // Valid 0o644 and 0o640 .conf files succeed.
        let ok_conf = real_dir.join("ok.conf");
        std::fs::write(&ok_conf, "[Interface]\nAddress = 10.0.0.2/24\n").unwrap();
        std::fs::set_permissions(&ok_conf, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_conf_file_for_import(ok_conf.to_str().unwrap()).is_ok());
        std::fs::set_permissions(&ok_conf, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_conf_file_for_import(ok_conf.to_str().unwrap()).is_ok());

        // Group/world-writable .conf files (0o666 / 0o664) are rejected.
        let writable = real_dir.join("writable.conf");
        std::fs::write(&writable, "[Interface]\nAddress = 10.0.0.2/24\n").unwrap();
        std::fs::set_permissions(&writable, std::fs::Permissions::from_mode(0o666)).unwrap();
        let err = read_conf_file_for_import(writable.to_str().unwrap()).unwrap_err();
        assert!(
            err.contains("writable"),
            "0o666 .conf must be rejected: {err}"
        );
        std::fs::set_permissions(&writable, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(read_conf_file_for_import(writable.to_str().unwrap()).is_err());

        // Intermediate directory symlink is rejected.
        let link_dir = base.join("linkdir");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        let via_dir_link = link_dir.join("ok.conf");
        let err = read_conf_file_for_import(via_dir_link.to_str().unwrap()).unwrap_err();
        assert!(
            err.contains("symlink"),
            "intermediate directory symlink must be rejected: {err}"
        );

        // Parent traversal ('..') is rejected.
        let dotdot = real_dir.join("..").join("real").join("ok.conf");
        let err = read_conf_file_for_import(dotdot.to_str().unwrap()).unwrap_err();
        assert!(err.contains(".."), "'..' path must be rejected: {err}");

        // FIFO is rejected immediately without blocking.
        let fifo = real_dir.join("pipe.conf");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
        let err = read_conf_file_for_import(fifo.to_str().unwrap()).unwrap_err();
        assert!(
            err.contains("regular file"),
            "FIFO must be rejected as non-regular file: {err}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn import_wg_quick_conf_reader_enforces_bounds_and_roundtrips() {
        let dir = temp_dir("reader-import");
        let cfg_path = dir.join("config.toml");
        std::fs::write(&cfg_path, "").unwrap();

        // Empty and oversized inputs fail closed without leaking contents.
        let err = import_wg_quick_conf_reader(&cfg_path, "home", std::io::Cursor::new(b"   \n"))
            .unwrap_err();
        assert!(err.contains("empty"), "{err}");

        let oversized = vec![b'a'; MAX_CONF_BYTES + 1];
        let err = import_wg_quick_conf_reader(&cfg_path, "home", std::io::Cursor::new(oversized))
            .unwrap_err();
        assert!(err.contains("exceeds maximum size"), "{err}");

        let bad_utf8 = [0xffu8, 0xfe, 0xfd];
        let err = import_wg_quick_conf_reader(&cfg_path, "home", std::io::Cursor::new(bad_utf8))
            .unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");

        // Valid .conf imports atomically into settings.toml with 0600 permissions.
        let priv_b64 = BASE64.encode(SecretKey::generate().as_bytes());
        let pub_b64 = BASE64.encode(SecretKey::generate().public_key().as_bytes());
        let psk_b64 = BASE64.encode([7u8; 32]);
        let conf = format!(
            "[Interface]\nPrivateKey = {priv_b64}\nAddress = 10.66.66.2/24\nMTU = 1380\n\n\
             [Peer]\nPublicKey = {pub_b64}\nPresharedKey = {psk_b64}\n\
             Endpoint = 203.0.113.10:51820\nAllowedIPs = 10.66.66.0/24\nPersistentKeepalive = 20\n"
        );
        import_wg_quick_conf_reader(&cfg_path, "home", std::io::Cursor::new(conf.as_bytes()))
            .unwrap();

        let settings_path = dir.join("settings.toml");
        let mode = std::fs::metadata(&settings_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let merged = thurm_config::Config::load_from(&settings_path).unwrap();
        let prof = merged.wireguard("home").unwrap();
        assert_eq!(prof.endpoint.as_deref(), Some("203.0.113.10:51820"));
        assert_eq!(prof.address.as_deref(), Some("10.66.66.2/24"));
        assert_eq!(prof.mtu, Some(1380));
        assert_eq!(prof.persistent_keepalive_secs, Some(20));
        assert_eq!(prof.private_key.as_ref().unwrap().expose(), priv_b64);
        assert_eq!(prof.preshared_key.as_ref().unwrap().expose(), psk_b64);

        // Chunked reader (> 64 bytes, 19-byte chunks) reads cleanly up to MAX_CONF_BYTES without
        // reallocating and rejects MAX_CONF_BYTES + 1.
        struct ChunkedReader<'a> {
            bytes: &'a [u8],
            chunk: usize,
        }
        impl std::io::Read for ChunkedReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.bytes.is_empty() {
                    return Ok(0);
                }
                let n = self.bytes.len().min(self.chunk).min(buf.len());
                buf[..n].copy_from_slice(&self.bytes[..n]);
                self.bytes = &self.bytes[n..];
                Ok(n)
            }
        }
        let chunked = read_conf_from_reader(ChunkedReader {
            bytes: conf.as_bytes(),
            chunk: 19,
        })
        .unwrap();
        assert_eq!(chunked.as_str(), conf.trim());

        let exact_max = vec![b'a'; MAX_CONF_BYTES];
        assert_eq!(
            read_conf_from_reader(ChunkedReader {
                bytes: &exact_max,
                chunk: 257,
            })
            .unwrap()
            .len(),
            MAX_CONF_BYTES
        );
        let over_max = vec![b'a'; MAX_CONF_BYTES + 1];
        let err = read_conf_from_reader(ChunkedReader {
            bytes: &over_max,
            chunk: 257,
        })
        .unwrap_err();
        assert!(err.contains("exceeds maximum size"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_linked_conf_path_handles_relative_home_and_rejects_parent_traversal() {
        assert_eq!(
            normalize_linked_conf_path("~/.config/wg/home.conf").unwrap(),
            "~/.config/wg/home.conf"
        );
        assert_eq!(
            normalize_linked_conf_path("/etc/wireguard/./wg0.conf").unwrap(),
            "/etc/wireguard/wg0.conf"
        );
        let rel = normalize_linked_conf_path("./sub/wg0.conf").unwrap();
        let expected = std::env::current_dir().unwrap().join("sub/wg0.conf");
        assert_eq!(Path::new(&rel), expected.as_path());

        for bad in ["../secret.conf", "sub/../secret.conf", "~/../secret.conf"] {
            let err = normalize_linked_conf_path(bad).unwrap_err();
            assert!(err.contains(".."), "{bad}: {err}");
        }
    }

    #[test]
    fn wireguard_spec_from_config_preserves_fingerprint_and_profile() {
        let priv_b64 = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        let pub_b64 = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
        let psk_b64 = "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=";

        let cfg = WireGuardConfig {
            endpoint: Some("203.0.113.10:51820".into()),
            server_public_key: Some(pub_b64.into()),
            private_key: Some(RedactedSecret::from(priv_b64)),
            private_key_file: None,
            preshared_key: Some(RedactedSecret::from(psk_b64)),
            preshared_key_file: None,
            address: Some("10.0.10.2/24".into()),
            mtu: Some(1380),
            persistent_keepalive_secs: Some(25),
            allowed_ips: Some(vec!["10.0.10.0/24".into()]),
            config_file: None,
        };
        let wg_cfg = resolve_wg_config("home", &cfg).unwrap();
        let spec = wireguard_spec_from_config("home", &cfg).unwrap();
        assert_eq!(spec.profile.as_deref(), Some("home"));
        let resolved_from_spec = spec.resolve().unwrap();
        assert_eq!(
            config_fingerprint(&wg_cfg),
            config_fingerprint(&resolved_from_spec)
        );
    }

    #[test]
    fn wg_pool_cancellable_waiter_returns_promptly_without_cancelling_inflight() {
        let pool = Arc::new(WgPool::new());
        // Simulate another consumer actively dialing `profile:shared`.
        pool.state.inner.lock().in_flight.insert("profile:shared".into());

        let wg_cfg = WireGuardConfig {
            endpoint: Some("127.0.0.1:51820".into()),
            server_public_key: Some("AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=".into()),
            private_key: Some(RedactedSecret::from(
                "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
            )),
            private_key_file: None,
            preshared_key: None,
            preshared_key_file: None,
            address: Some("10.0.10.2/24".into()),
            mtu: Some(1280),
            persistent_keepalive_secs: None,
            allowed_ips: Some(vec!["10.0.10.0/24".into()]),
            config_file: None,
        };
        let cfg = resolve_wg_config("shared", &wg_cfg).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let pool_bg = Arc::clone(&pool);
        let waiter = std::thread::spawn(move || {
            let started = Instant::now();
            let res = pool_bg
                .get_or_connect_cancellable("profile:shared", cfg, &cancel_bg)
                .unwrap();
            (res, started.elapsed())
        });

        std::thread::sleep(Duration::from_millis(25));
        let cancel_at = Instant::now();
        cancel.store(true, Ordering::Release);
        pool.notify_waiters();

        let (res, total_elapsed) = waiter.join().unwrap();
        assert!(matches!(res, WgAcquire::Cancelled), "{res:?}");
        assert!(
            cancel_at.elapsed() < Duration::from_secs(1),
            "cancellable waiter did not wake promptly: {:?}",
            cancel_at.elapsed()
        );
        assert!(total_elapsed < Duration::from_secs(2), "{total_elapsed:?}");
        assert!(
            pool.state.inner.lock().in_flight.contains("profile:shared"),
            "cancelling one waiter must leave the other consumer's in-flight dial intact"
        );
        pool.state.inner.lock().in_flight.remove("profile:shared");
    }

    #[test]
    fn wg_pool_cancellable_owning_dial_interrupts_blocked_resolver_and_ignores_stale_result() {
        let pool = Arc::new(WgPool::new());
        let wg_cfg = WireGuardConfig {
            endpoint: Some("vpn.example.test:51820".into()),
            server_public_key: Some("AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=".into()),
            private_key: Some(RedactedSecret::from(
                "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
            )),
            private_key_file: None,
            preshared_key: None,
            preshared_key_file: None,
            address: Some("10.0.10.2/24".into()),
            mtu: Some(1280),
            persistent_keepalive_secs: None,
            allowed_ips: Some(vec!["10.0.10.0/24".into()]),
            config_file: None,
        };
        let cfg = resolve_wg_config("host-dns", &wg_cfg).unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let blocked_resolver: Arc<WgEndpointResolver> = Arc::new(move |_host, port| {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().recv_timeout(Duration::from_secs(10));
            Ok(vec![SocketAddr::from(([127, 0, 0, 1], port + 1))])
        });

        let cancel1 = Arc::new(AtomicBool::new(false));
        let cancel1_bg = Arc::clone(&cancel1);
        let pool_bg = Arc::clone(&pool);
        let cfg1 = cfg.clone();
        let dial1 = std::thread::spawn(move || {
            pool_bg
                .get_or_connect_with_resolver(
                    "profile:host-dns",
                    cfg1,
                    Some(&cancel1_bg),
                    blocked_resolver,
                )
                .unwrap()
        });

        // Wait until the owning dial enters blocking hostname resolution on an initially empty pool.
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("owning dial never entered resolver");

        // Cancel and notify: must release the owning dial immediately without waiting on DNS.
        let cancel_at = Instant::now();
        cancel1.store(true, Ordering::Release);
        pool.notify_waiters();
        let res1 = dial1.join().unwrap();
        assert!(matches!(res1, WgAcquire::Cancelled), "{res1:?}");
        assert!(
            cancel_at.elapsed() < Duration::from_secs(1),
            "owning dial stayed blocked on resolver after cancel: {:?}",
            cancel_at.elapsed()
        );

        // A replacement dial must resolve and publish immediately while the stale DNS lookup is
        // still blocked.
        let fast_resolver: Arc<WgEndpointResolver> =
            Arc::new(|_host, port| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]));
        let cancel2 = AtomicBool::new(false);
        let WgAcquire::Connected(t2) = pool
            .get_or_connect_with_resolver("profile:host-dns", cfg, Some(&cancel2), fast_resolver)
            .unwrap()
        else {
            panic!("replacement dial should connect");
        };

        // Unblock the stale lookup and confirm it cannot overwrite the newer dial in the pool.
        assert_eq!(
            t2.config().peer.endpoint,
            thurm_wg::WgEndpoint::Host {
                host: "vpn.example.test".into(),
                port: 51820,
            },
            "cancellable hostname acquisition must preserve hostname for future rebinds"
        );
        let _ = release_tx.send(());
        std::thread::sleep(Duration::from_millis(50));
        let pooled = pool
            .state
            .inner
            .lock()
            .tunnels
            .get("profile:host-dns")
            .map(|e| Arc::clone(&e.tunnel))
            .expect("newer tunnel must remain pooled");
        assert!(
            Arc::ptr_eq(&pooled, &t2),
            "stale resolver must not publish over a newer dial"
        );
        pool.clear();
    }

    #[test]
    fn wg_pool_coalesces_concurrent_dns_lookups_above_worker_cap() {
        let pool = Arc::new(WgPool::new());
        let wg_cfg = WireGuardConfig {
            endpoint: Some("vpn.example.test:51820".into()),
            server_public_key: Some("AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=".into()),
            private_key: Some(RedactedSecret::from(
                "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
            )),
            private_key_file: None,
            preshared_key: None,
            preshared_key_file: None,
            address: Some("10.0.10.2/24".into()),
            mtu: Some(1280),
            persistent_keepalive_secs: None,
            allowed_ips: Some(vec!["10.0.10.0/24".into()]),
            config_file: None,
        };
        let cfg = resolve_wg_config("shared-host", &wg_cfg).unwrap();

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_bg = Arc::clone(&calls);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let shared_resolver: Arc<WgEndpointResolver> = Arc::new(move |_host, port| {
            calls_bg.fetch_add(1, Ordering::SeqCst);
            let _ = entered_tx.send(());
            let _ = release_rx.lock().recv_timeout(Duration::from_secs(10));
            Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
        });

        let borrowers = MAX_WG_DNS_THREADS + 4;
        let mut handles = Vec::with_capacity(borrowers);
        for _ in 0..borrowers {
            let pool_bg = Arc::clone(&pool);
            let cfg_bg = cfg.clone();
            let resolver_bg = Arc::clone(&shared_resolver);
            handles.push(std::thread::spawn(move || {
                let cancel = AtomicBool::new(false);
                pool_bg
                    .get_or_connect_with_resolver(
                        "profile:shared-host",
                        cfg_bg,
                        Some(&cancel),
                        resolver_bg,
                    )
                    .unwrap()
            }));
        }

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("coalesced resolver never started");
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "all concurrent borrowers for the same profile must share one DNS lookup"
        );

        let _ = release_tx.send(());
        let mut tunnels = Vec::with_capacity(borrowers);
        for h in handles {
            let WgAcquire::Connected(t) = h.join().unwrap() else {
                panic!("borrower unexpectedly cancelled");
            };
            tunnels.push(t);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        for t in &tunnels {
            assert!(Arc::ptr_eq(t, &tunnels[0]), "all borrowers must share one pooled tunnel");
            assert_eq!(
                t.config().peer.endpoint,
                thurm_wg::WgEndpoint::Host {
                    host: "vpn.example.test".into(),
                    port: 51820,
                }
            );
        }
        pool.clear();
    }
}
