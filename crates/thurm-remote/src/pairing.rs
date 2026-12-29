//! Pairing the iOS app with `[[remote]]` hosts (see `specs/pair-remotes.md`): what the Mac's
//! pairing code says about each host, and the phone's key in each host's `authorized_keys`.
//!
//! Host keys come from this machine's own known hosts, never from the network: the Mac already
//! trusts them, and the phone checks the host against exactly those fingerprints.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use thurm_client::Client;
use thurm_config::RemoteConfig;
use thurm_proto::{Request, Response};

use crate::ssh::{RemoteExec, Ssh, SshError};

/// Comment marking a device key in `authorized_keys` (as the Mac's `PhonePairing` writes it).
pub const COMMENT_PREFIX: &str = "thurm-ios:";
/// A device may run remote commands and reach the daemon socket: no terminal, agent or X11.
pub const KEY_OPTIONS: &str = "restrict,port-forwarding";

/// A `[[remote]]` host as the pairing code carries it (`PairingPayload` in the iOS app reads
/// `name`, `host`, `port`, `user`, `host_keys` and `socket`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct HostEntry {
    pub name: String,
    /// `ssh -G`'s `hostname`: a default for the address the phone connects to.
    pub host: String,
    pub port: u16,
    pub user: String,
    /// `SHA256:` fingerprints of the host's keys, from this machine's known hosts.
    pub host_keys: Vec<String>,
    pub socket: Option<String>,
    /// The `ProxyJump` or `ProxyCommand` this machine's ssh config uses for the host: the phone
    /// can't, so its address must be one the phone reaches directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// Iroh peer-to-peer QUIC endpoint advertised by this host's daemon when running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iroh: Option<PairingIroh>,
    /// Why the host can't be in the code (no known host key, `ssh -G` failed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn default_ssh_port() -> u16 {
    22
}

/// Tailnet `wss://` endpoint descriptor inside [`PairingPayload`] and [`PairingRemote`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PairingTailnet {
    pub url: String,
}

/// Iroh peer-to-peer QUIC endpoint descriptor inside [`HostEntry`], [`PairingRemote`], and
/// [`PairingPayload`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PairingIroh {
    pub endpoint_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
}

impl PairingIroh {
    /// Validates and constructs a [`PairingIroh`] descriptor using `thurm-config`'s canonical
    /// `endpoint_id` and `relay_url` validators.
    pub fn new(endpoint_id: &str, relay_url: Option<&str>) -> Result<Self, String> {
        let canonical_id = thurm_config::validate_iroh_endpoint_id(endpoint_id)?;
        let canonical_relay = relay_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(thurm_config::validate_iroh_relay_url)
            .transpose()?;
        Ok(Self {
            endpoint_id: canonical_id,
            relay_url: canonical_relay,
        })
    }

    /// Validates this descriptor and returns its normalized form.
    pub fn validate(&self) -> Result<Self, String> {
        Self::new(&self.endpoint_id, self.relay_url.as_deref())
    }

    /// Extracts a validated [`PairingIroh`] from a daemon's [`thurm_proto::IrohStatus`] when the
    /// listener is running and exposes a valid `endpoint_id`.
    pub fn from_status(status: &thurm_proto::IrohStatus) -> Option<Self> {
        if !status.running {
            return None;
        }
        let endpoint_id = status.endpoint_id.as_deref()?;
        let canonical_id = thurm_config::validate_iroh_endpoint_id(endpoint_id).ok()?;
        let relay_url = status
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|r| thurm_config::validate_iroh_relay_url(r).ok());
        Some(Self {
            endpoint_id: canonical_id,
            relay_url,
        })
    }
}

/// A remote host entry embedded inside [`PairingPayload`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct PairingRemote {
    pub name: String,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub host_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailnet: Option<PairingTailnet>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tailnet_plain: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iroh: Option<PairingIroh>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_id: Option<String>,
}

/// Full QR / `thurm://pair?d=` pairing payload shared between macOS, CLI, and iOS.
///
/// Includes backward-compatible optional `iroh` (`endpoint_id`, optional `relay_url`), `sync_key`
/// (65-byte SEC1 P-256 base64), and `daemon_id` for signed host-book verification.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PairingPayload {
    pub v: u32,
    pub name: String,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub host_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailnet: Option<PairingTailnet>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tailnet_plain: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iroh: Option<PairingIroh>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remotes: Vec<PairingRemote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_id: Option<String>,
    /// The one-scan pairing endpoint of the host showing this code. A phone without it, or that
    /// does not know it, registers by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<thurm_iroh::pair::PairTicket>,
}

impl PairingPayload {
    pub const URL_PREFIX: &'static str = "thurm://pair?d=";

    /// Validates any `iroh` descriptors on the payload and its remotes.
    pub fn validate_iroh(&self) -> Result<(), String> {
        if let Some(iroh) = &self.iroh {
            iroh.validate()?;
        }
        for remote in &self.remotes {
            if let Some(iroh) = &remote.iroh {
                iroh.validate()
                    .map_err(|e| format!("remote {:?}: {e}", remote.name))?;
            }
        }
        Ok(())
    }

    pub fn to_link(&self) -> Result<String, String> {
        self.validate_iroh()?;
        if let Some(pair) = &self.pair {
            pair.validate()?;
        }
        let json = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        Ok(format!(
            "{}{}",
            Self::URL_PREFIX,
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
        ))
    }

    pub fn from_link(link: &str) -> Result<Self, String> {
        let b64 = link
            .trim()
            .strip_prefix(Self::URL_PREFIX)
            .ok_or_else(|| "not a thurm://pair?d= link".to_owned())?;
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(b64)
            .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(b64))
            .map_err(|e| format!("invalid pairing link base64: {e}"))?;
        let payload: Self =
            serde_json::from_slice(&json).map_err(|e| format!("invalid pairing payload: {e}"))?;
        payload.validate_iroh()?;
        Ok(payload)
    }
}

/// The code a host shows while it can pair in one scan: only how to reach its pairing endpoint,
/// so it stays small enough to scan easily and to fit a terminal. The phone gets the
/// [`PairingPayload`] from there. Apps that only know version 1 ask to be updated.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ShortCode {
    pub v: u32,
    /// The host's name, to show while connecting.
    pub name: String,
    pub pair: thurm_iroh::pair::PairTicket,
}

impl ShortCode {
    /// JSON short-code version used when a relay does not fit in one length byte.
    pub const VERSION: u32 = 2;
    /// Prefix for compact binary short codes (QR alphanumeric mode).
    pub const COMPACT_PREFIX: &'static str = "THURM://PAIR/";
    /// Binary format version byte inside [`Self::COMPACT_PREFIX`] codes.
    pub const COMPACT_VERSION: u8 = 3;
    /// Maximum UTF-8 byte length of the host name inside a compact code.
    pub const MAX_COMPACT_NAME_BYTES: usize = 512;

    pub fn new(name: impl Into<String>, pair: thurm_iroh::pair::PairTicket) -> Self {
        Self {
            v: Self::VERSION,
            name: name.into(),
            pair,
        }
    }

    /// Encodes the compact `THURM://PAIR/<base32>` link when the relay fits in one byte (or is
    /// absent) and the name is non-empty (after trimming) and fits in
    /// [`Self::MAX_COMPACT_NAME_BYTES`], and falls back to the v2 JSON `thurm://pair?d=` link
    /// otherwise.
    pub fn to_link(&self) -> Result<String, String> {
        self.pair.validate()?;
        if self.name.trim().is_empty() || self.name.len() > Self::MAX_COMPACT_NAME_BYTES {
            return self.to_v2_link();
        }
        let relay = match self.pair.relay_url.as_deref() {
            None => "",
            Some(url) => {
                let Some(stripped) = url.strip_prefix("https://") else {
                    return self.to_v2_link();
                };
                match stripped.strip_suffix('/') {
                    Some(host) if !host.contains('/') => host,
                    _ => stripped,
                }
            }
        };
        let Ok(relay_len) = u8::try_from(relay.len()) else {
            return self.to_v2_link();
        };
        let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(
            1 + 32 + 16 + 1 + relay.len() + self.name.len(),
        ));
        bytes.push(Self::COMPACT_VERSION);
        bytes.extend_from_slice(self.pair.endpoint_id.as_bytes());
        bytes.extend_from_slice(self.pair.secret.as_bytes());
        bytes.push(relay_len);
        bytes.extend_from_slice(relay.as_bytes());
        bytes.extend_from_slice(self.name.as_bytes());
        Ok(format!(
            "{}{}",
            Self::COMPACT_PREFIX,
            encode_base32_no_pad(&bytes)
        ))
    }

    fn to_v2_link(&self) -> Result<String, String> {
        let json = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        Ok(format!(
            "{}{}",
            PairingPayload::URL_PREFIX,
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
        ))
    }
}

/// RFC 4648 base32 encoding, uppercase, without padding.
fn encode_base32_no_pad(data: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::with_capacity((data.len() * 8).div_ceil(5));
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in data {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 0x1f) as usize] as char);
    }
    out
}

/// What `ssh -G` says about a host, as far as pairing cares.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Effective {
    pub hostname: String,
    pub user: String,
    pub port: u16,
    pub host_key_alias: Option<String>,
    /// `userknownhostsfile` then `globalknownhostsfile`, `~` expanded.
    pub known_hosts: Vec<String>,
    pub proxy: Option<String>,
}

pub fn parse_effective(out: &str, home: &str) -> Effective {
    let mut e = Effective {
        port: 22,
        ..Default::default()
    };
    let (mut user_files, mut global_files) = (Vec::new(), Vec::new());
    let mut proxy_command = None;
    for line in out.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        let value = value.trim();
        let set = |v: &str| (!v.is_empty() && v != "none").then(|| v.to_owned());
        match key.to_ascii_lowercase().as_str() {
            "hostname" => e.hostname = value.to_owned(),
            "user" => e.user = value.to_owned(),
            "port" => e.port = value.parse().unwrap_or(22),
            "hostkeyalias" => e.host_key_alias = set(value),
            "proxyjump" => e.proxy = set(value),
            "proxycommand" => proxy_command = set(value),
            "userknownhostsfile" => user_files = files(value, home),
            "globalknownhostsfile" => global_files = files(value, home),
            _ => {}
        }
    }
    e.proxy = e.proxy.or(proxy_command);
    e.known_hosts = user_files.into_iter().chain(global_files).collect();
    e
}

fn files(value: &str, home: &str) -> Vec<String> {
    value
        .split_whitespace()
        .filter(|f| *f != "none")
        .map(|f| match f.strip_prefix("~/") {
            Some(rest) => format!("{}/{rest}", home.trim_end_matches('/')),
            None => f.to_owned(),
        })
        .collect()
}

/// The name ssh looks the host up by in known hosts: the alias, else the host name, with the
/// port when it isn't 22 (`[box]:2222`).
pub fn known_hosts_name(e: &Effective) -> String {
    match &e.host_key_alias {
        Some(alias) => alias.clone(),
        None if e.port == 22 => e.hostname.clone(),
        None => format!("[{}]:{}", e.hostname, e.port),
    }
}

/// The fingerprints `ssh-keygen -F <name> -l` prints, without revoked keys and certificate
/// authorities (marked only on the `# Host … found: line N REVOKED|CA` comment before each).
pub fn parse_fingerprints(out: &str) -> (Vec<String>, Vec<String>) {
    let (mut keys, mut revoked) = (Vec::new(), Vec::new());
    let mut marker = "";
    for line in out.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            marker = line.rsplit(' ').next().unwrap_or("");
            continue;
        }
        let Some(fp) = line.split_whitespace().find(|t| t.starts_with("SHA256:")) else {
            continue;
        };
        match marker {
            "REVOKED" => revoked.push(fp.to_owned()),
            "CA" => {}
            _ => keys.push(fp.to_owned()),
        }
        marker = "";
    }
    (keys, revoked)
}

/// The host as the pairing code describes it: `ssh -G` for its address, user and port, and its
/// host keys from this machine's known hosts (hashed or not; that's what `ssh-keygen -F` is for).
pub fn host_entry(remote: &RemoteConfig, ssh: &Ssh) -> HostEntry {
    let mut entry = HostEntry {
        name: remote.name.clone(),
        socket: remote.socket.clone(),
        port: 22,
        ..Default::default()
    };
    if remote.mode == thurm_config::RemoteMode::Direct {
        entry.error = Some(format!(
            "{} uses mode = \"direct\" (no thurmd daemon for iOS pairing)",
            remote.name
        ));
        return entry;
    }
    let effective = match ssh.effective_config() {
        Ok(out) => parse_effective(&out, &home()),
        Err(e) => {
            entry.error = Some(e.to_string());
            return entry;
        }
    };
    let lookup = known_hosts_name(&effective);
    let (mut keys, mut revoked) = (Vec::new(), Vec::new());
    for file in &effective.known_hosts {
        if !Path::new(file).is_file() {
            continue;
        }
        let out = Command::new("ssh-keygen")
            .args(["-F", &lookup, "-l", "-f", file])
            .output();
        // Exit 1: not in this file.
        if let Ok(out) = out
            && out.status.success()
        {
            let (k, r) = parse_fingerprints(&String::from_utf8_lossy(&out.stdout));
            keys.extend(k);
            revoked.extend(r);
        }
    }
    let mut host_keys: Vec<String> = Vec::new();
    for k in keys {
        if !revoked.contains(&k) && !host_keys.contains(&k) {
            host_keys.push(k);
        }
    }
    if host_keys.is_empty() {
        entry.error = Some(format!(
            "no known host key for {lookup}: connect to it from this Mac once"
        ));
    }
    entry.host = effective.hostname;
    entry.port = effective.port;
    entry.user = effective.user;
    entry.proxy = effective.proxy;
    entry.host_keys = host_keys;
    entry
}

pub(crate) fn home() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/".into())
}

/// A device key line from the iOS app, checked like the Mac's `PhonePairing.validDeviceKey`:
/// an `ecdsa-sha2-nistp256` key with Thurm's comment, on one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceKey {
    /// `ecdsa-sha2-nistp256 AAAA…`
    pub key: String,
    pub device: String,
}

impl DeviceKey {
    pub fn parse(line: &str) -> Result<DeviceKey, String> {
        let line = line.trim();
        let invalid = || "not a Thurm device key (ecdsa-sha2-nistp256 … thurm-ios:<device>)";
        if line.chars().any(char::is_control) {
            return Err(invalid().into());
        }
        let parts: Vec<&str> = line.split(' ').collect();
        let [kind, blob, comment] = parts[..] else {
            return Err(invalid().into());
        };
        let device = comment
            .strip_prefix(COMMENT_PREFIX)
            .ok_or_else(invalid)?
            .to_owned();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(blob)
            .map_err(|_| invalid())?;
        if kind != "ecdsa-sha2-nistp256" || !is_p256_blob(&bytes) {
            return Err(invalid().into());
        }
        validate_device_name(&device)?;
        Ok(DeviceKey {
            key: format!("{kind} {blob}"),
            device,
        })
    }

    /// The line in `authorized_keys`.
    pub fn line(&self) -> String {
        format!("{KEY_OPTIONS} {} {COMMENT_PREFIX}{}", self.key, self.device)
    }
}

/// An ssh `ecdsa-sha2-nistp256` public key blob: the algorithm, the curve and an uncompressed
/// point (104 bytes). Whether the point is on the curve is sshd's to check.
fn is_p256_blob(blob: &[u8]) -> bool {
    let mut rest = blob;
    let mut string = || -> Option<&[u8]> {
        let len = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let s = rest.get(4..4 + len)?;
        rest = &rest[4 + len..];
        Some(s)
    };
    let ok = string() == Some(b"ecdsa-sha2-nistp256")
        && string() == Some(b"nistp256")
        && string().is_some_and(|p| p.len() == 65 && p[0] == 4);
    ok && rest.is_empty()
}

/// A device name goes to a remote shell as an argument, into `authorized_keys`, and into a Nix
/// string ([`nixos_snippet`]): one word of 1–128 bytes, without control characters, quotes,
/// backslashes, `$` or backticks (as Mac `PhonePairing.validDeviceKey` has it). Today's app names itself in `[A-Za-z0-9._-]`; builds before that used the phone's
/// name with spaces as dashes (`Nikola’s-iPhone`, `iPhone+work`), and still pair.
pub fn validate_device_name(device: &str) -> Result<(), String> {
    if device.is_empty()
        || device.len() > 128
        || device.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '\'' | '"' | '\\' | '$' | '`')
        })
    {
        return Err(format!("unsupported device name {device:?}"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingError {
    Invalid(String),
    /// `authorized_keys` (or `~/.ssh`) can't be written: a link, read-only, or managed by the
    /// system (NixOS `users.users.<name>.openssh.authorizedKeys`).
    NotWritable {
        nixos: bool,
    },
    /// `no-replace` guard rejected overwriting an existing different key for the same device name.
    WouldReplace,
    /// Push-registration revocation required for SSH key replacement could not be completed.
    PushCleanup(String),
    /// The key was added (nothing replaced), but an earlier replacement's cleanup is still
    /// pending: not a failure of this add, retried by the next one.
    CleanupPending(String),
    Ssh(SshError),
}

impl std::fmt::Display for PairingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PairingError::Invalid(m) => f.write_str(m),
            PairingError::NotWritable { .. } => f.write_str("authorized_keys is not writable"),
            PairingError::WouldReplace => {
                f.write_str("an existing different key for this device would be replaced")
            }
            PairingError::PushCleanup(m) | PairingError::CleanupPending(m) => f.write_str(m),
            PairingError::Ssh(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for PairingError {}

/// Exit status of [`EDIT`] when `authorized_keys` can't be written.
const NOT_WRITABLE: i32 = 4;
/// Exit status of [`EDIT`] when `$3` (`no-replace`) is set and a different key for `$2` exists.
const WOULD_REPLACE: i32 = 6;

/// Replaces the device's key in `authorized_keys`: on revoke (`$1` empty), drops every line Thurm
/// wrote for device `$2`; on authorize (`$1` non-empty), drops any existing Thurm line matching
/// either device `$2` (key rotation) or key blob `$1` (device rename), so renaming a phone never
/// leaves an unrevoked duplicate line behind. Appends `$1` (when given) with Thurm's options,
/// through a temporary file and `mv`.
/// Every other line stays byte for byte, a last line without a newline included (one is put before
/// the appended key only); a revoke that matches nothing leaves the file alone. A link (managed
/// elsewhere) or an unreadable file is not touched. `$4` (a key blob) limits a revoke to that key.
const EDIT: &str = concat!(
    // A/V/KB/NR/OK: the key, device, key blob, optional "no-replace" guard and only key to revoke
    // (`$1`/`$2` inside `ours` would be the function's args).
    "TH=\"${THURM_HOME:-$HOME}\"; D=\"$TH/.ssh\"; F=\"$D/authorized_keys\"; T=\"$F.thurm-$$\"; N=\"\n\"; A=\"$1\"; V=\"$2\"; NR=\"$3\"; OK=\"$4\"; KB=\"${A#ecdsa-sha2-nistp256 }\"; ",
    "nw() { [ -e /etc/NIXOS ] && echo nixos >&2; echo \"authorized_keys is not writable\" >&2; exit 4; }; ",
    "if [ -z \"$1\" ] && [ ! -e \"$F\" ] && [ ! -L \"$F\" ]; then exit 0; fi; ",
    "if [ -L \"$F\" ]; then nw; fi; ",
    "if [ -e \"$F\" ] && { [ ! -w \"$F\" ] || [ ! -r \"$F\" ]; }; then nw; fi; ",
    "umask 077; mkdir -p \"$D\" 2>/dev/null || nw; chmod 700 \"$D\" 2>/dev/null; ",
    // One edit at a time (two at once would each drop the other's key), by one protocol for
    // every editor of the file, from any host sharing it: a symlink to the holder,
    // `<pid>@<host>`, taken by `ln -s` atomically and removed by its holder's exit traps.
    // Where `flock` exists the editor also holds a kernel lock on a file beside it, and only
    // then reclaims a link whose holder on this host is gone: other flock editors wait on the
    // flock, while link-only editors can still release and re-acquire the link concurrently.
    // Re-checking `readlink` *after* `! kill -0` narrows that TOCTOU window (eliminating the
    // case where a cleanly-exiting link-only holder removes `$K` before its PID exits and
    // another link-only editor acquires `$K` before `! kill -0` runs; a residual check-then-rm
    // window still exists if a holder crashes or races between the second `readlink` and `rm`).
    // Without `flock`, a link is never taken over; one left by a holder killed outright fails
    // the edit, naming it. Waits THURM_PAIR_LOCK_WAIT seconds; THURM_PAIR_LOCK=link skips flock (tests).
    "W=\"${THURM_PAIR_LOCK_WAIT:-30}\"; I=0; H=\"$(uname -n)\"; K=\"$D/.authorized_keys.thurm-lk\"; FL=; ",
    "busy() { echo \"authorized_keys is being changed by another Thurm$1\" >&2; exit 5; }; ",
    "if [ \"${THURM_PAIR_LOCK:-}\" != link ] && command -v flock >/dev/null 2>&1; then ",
    "exec 9>>\"$D/.authorized_keys.thurm-lock\" || nw; ",
    "until flock -n 9; do I=$((I+1)); [ \"$I\" -lt \"$W\" ] || busy; sleep 1; done; FL=1; fi; ",
    "until ln -s \"$$@$H\" \"$K\" 2>/dev/null; do O=\"$(readlink \"$K\" 2>/dev/null)\"; I=$((I+1)); ",
    "[ \"$I\" -lt \"$W\" ] || busy \"; if none is, remove $K\"; ",
    "if [ -n \"$FL\" ] && [ -n \"$O\" ] && [ \"${O#*@}\" = \"$H\" ] && case \"${O%%@*}\" in \"\"|*[!0-9]*) false ;; *) ! kill -0 \"${O%%@*}\" 2>/dev/null ;; esac && [ \"$(readlink \"$K\" 2>/dev/null)\" = \"$O\" ]; then ",
    "rm -f \"$K\"; continue; fi; sleep 1; done; ",
    "unlock() { [ \"$(readlink \"$K\" 2>/dev/null)\" = \"$$@$H\" ] && rm -f \"$K\"; }; ",
    "trap unlock EXIT; trap \"exit 1\" INT TERM HUP; ",
    "ours() { case \"$L\" in \"restrict,port-forwarding ecdsa-sha2-nistp256 \"?*) ;; *) return 1 ;; esac; ",
    "R=\"${L#restrict,port-forwarding ecdsa-sha2-nistp256 }\"; B=\"${R%% *}\"; [ -n \"$B\" ] || return 1; ",
    "C=\"${R#\"$B\" }\"; case \"$C\" in *\" \"*) return 1 ;; thurm-ios:?*) ;; *) return 1 ;; esac; ",
    "D0=\"${C#thurm-ios:}\"; if [ -z \"$A\" ]; then [ \"$D0\" = \"$V\" ] && { [ -z \"$OK\" ] || [ \"$B\" = \"$OK\" ]; }; return $?; fi; ",
    "if [ \"$D0\" = \"$V\" ] && [ \"$B\" != \"$KB\" ]; then RK=1; return 0; fi; ",
    "[ \"$D0\" = \"$V\" ] || [ \"$B\" = \"$KB\" ]; }; ",
    // E: the line read had no newline (the last one). P: the last line written has none. M: a
    // line of the device was dropped. RK: an existing different key for the same device was replaced.
    "P=; M=; RK=; { if [ -f \"$F\" ]; then while :; do E=; IFS= read -r L || E=1; ",
    "if [ -n \"$E\" ] && [ -z \"$L\" ]; then break; fi; ",
    "if ours; then M=1; ",
    "elif [ -n \"$E\" ]; then printf \"%s\" \"$L\"; P=1; else printf \"%s$N\" \"$L\"; fi; ",
    "[ -z \"$E\" ] || break; done < \"$F\" || { rm -f \"$T\"; exit 1; }; fi; ",
    "if [ -n \"$1\" ]; then [ -z \"$P\" ] || printf \"$N\"; ",
    "printf \"%s$N\" \"restrict,port-forwarding $1 thurm-ios:$2\"; fi; ",
    "} > \"$T\" || { rm -f \"$T\"; nw; }; ",
    "if [ -n \"$NR\" ] && [ -n \"$RK\" ]; then rm -f \"$T\"; exit 6; fi; ",
    "if [ -z \"$1\" ] && [ -z \"$M\" ]; then rm -f \"$T\"; exit 0; fi; ",
    "chmod 600 \"$T\" && mv -f \"$T\" \"$F\" || { rm -f \"$T\"; nw; }; ",
    "if [ -n \"$RK\" ]; then printf \"replaced$N\"; fi"
);

/// Prints the device names of the keys Thurm wrote in `authorized_keys` (the lines [`EDIT`] would
/// replace), one per line; with `keys` as its argument, each after its key and a space. No file:
/// none; a file it can't read: an error (its keys may still let phones in).
const LIST: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; F=\"$TH/.ssh/authorized_keys\"; N=\"\n\"; ",
    "[ -e \"$F\" ] || exit 0; ",
    "[ -r \"$F\" ] || { echo \"authorized_keys is not readable\" >&2; exit 4; }; ",
    "while IFS= read -r L || [ -n \"$L\" ]; do ",
    "case \"$L\" in \"restrict,port-forwarding ecdsa-sha2-nistp256 \"?*) ;; *) continue ;; esac; ",
    "R=\"${L#restrict,port-forwarding ecdsa-sha2-nistp256 }\"; B=\"${R%% *}\"; C=\"${R#\"$B\" }\"; ",
    "case \"$C\" in *\" \"*) ;; thurm-ios:?*) [ \"$1\" != keys ] || printf \"%sthurm-device %s \" \"$N\" \"$B\"; ",
    "printf \"%s$N\" \"${C#thurm-ios:}\" ;; esac; done < \"$F\""
);

fn edit_inner(
    ssh: &dyn RemoteExec,
    key: &str,
    device: &str,
    no_replace: bool,
) -> Result<bool, PairingError> {
    let guard = if no_replace { "no-replace" } else { "" };
    run_edit(ssh, device, &[key, device, guard])
}

fn run_edit(ssh: &dyn RemoteExec, device: &str, args: &[&str]) -> Result<bool, PairingError> {
    validate_device_name(device).map_err(PairingError::Invalid)?;
    match ssh.run(EDIT, args, None, Duration::from_secs(30)) {
        Ok(out) => Ok(out.lines().any(|l| l.trim() == "replaced")),
        Err(SshError::Remote { code, stderr }) if code == NOT_WRITABLE => {
            Err(PairingError::NotWritable {
                nixos: stderr.lines().any(|l| l.trim() == "nixos"),
            })
        }
        Err(SshError::Remote { code, .. }) if code == WOULD_REPLACE => {
            Err(PairingError::WouldReplace)
        }
        Err(e) => Err(PairingError::Ssh(e)),
    }
}

fn edit(ssh: &dyn RemoteExec, key: &str, device: &str) -> Result<bool, PairingError> {
    edit_inner(ssh, key, device, false)
}

/// Adds the device key (or replaces the device's earlier one) in the host's `authorized_keys`.
pub fn authorize(ssh: &dyn RemoteExec, key: &DeviceKey) -> Result<(), PairingError> {
    authorize_with_status(ssh, key).map(|_| ())
}

/// Like [`authorize`], also reporting whether an existing *different* public key under the same
/// device name was replaced (so callers can revoke the replaced phone's push registration).
pub fn authorize_with_status(ssh: &dyn RemoteExec, key: &DeviceKey) -> Result<bool, PairingError> {
    edit(ssh, &key.key, &key.device)
}

/// What [`authorize_with_push_cleanup`] asks of the host's daemon.
pub trait PushCleanupClient {
    /// `RevokePhone`: drops every phone connection and forgets the push registrations (and Live
    /// Activities) under the phone name `device`. The phones that still hold a key reconnect
    /// and register again; the one whose key went cannot.
    fn revoke_phone(&self, device: &str) -> Result<(), String>;
}

/// A connection to a host's `thurmd` over a short-lived `ssh -N -L` tunnel through the same
/// [`Ssh`] target the key edit goes through, torn down on drop.
pub struct RemoteDaemonSession {
    client: Arc<Client>,
    tunnel: Option<(Child, PathBuf)>,
    remote_socket: Option<String>,
}

impl Drop for RemoteDaemonSession {
    fn drop(&mut self) {
        self.client.force_close();
        if let Some((mut child, sock)) = self.tunnel.take() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(sock);
        }
    }
}

/// Result of querying a remote daemon's Iroh status over an administrative session, pairing
/// `IrohStatus` with the daemon's listener-independent stable `DaemonId` and resolved remote Unix
/// socket from the same session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteIrohStatusResult {
    pub status: thurm_proto::IrohStatus,
    pub daemon_id: Option<String>,
    pub remote_socket: Option<String>,
}

/// Result of querying a remote daemon's stable `DaemonId` over an administrative SSH session
/// without calling `IrohStatus` (so older daemons that support `DaemonId` + `RevokePhone` but not
/// `IrohStatus` can still supply a verified revocation pin).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteDaemonIdentityResult {
    pub daemon_id: String,
    pub remote_socket: String,
}

/// Whether [`connect_remote_daemon_with_mode`] starts a stopped remote daemon before tunneling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteDaemonStartMode {
    /// Start `thurmd` via [`crate::start_daemon`] if it is not already running (for explicit
    /// mutations such as peer authorization and revocation).
    StartIfStopped,
    /// Connect only if `thurmd` is already listening on its socket, returning an unavailable
    /// error without invoking [`crate::start_daemon`] (for passive status discovery).
    RunningOnly,
}

impl RemoteDaemonSession {
    /// Wraps a connected daemon client (for tests and callers that opened one themselves).
    pub fn from_client(client: Arc<Client>) -> Self {
        Self {
            client,
            tunnel: None,
            remote_socket: None,
        }
    }

    /// Returns the resolved remote Unix socket path that this session's SSH tunnel connected to,
    /// if the session was opened via [`connect_remote_daemon_with_mode`].
    pub fn remote_socket(&self) -> Option<&str> {
        self.remote_socket.as_deref()
    }

    /// Queries `Request::DaemonId` on this session, returning the non-empty trimmed daemon ID.
    pub fn daemon_id(&self) -> Result<String, String> {
        match self
            .client
            .request_timeout(Request::DaemonId, Some(CLEANUP_TIMEOUT))
        {
            Ok(Response::Text(id)) => {
                let trimmed = id.trim();
                if trimmed.is_empty() {
                    Err("daemon returned an empty daemon_id".into())
                } else {
                    Ok(trimmed.to_owned())
                }
            }
            Ok(other) => Err(format!("unexpected daemon response: {other:?}")),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Queries `Request::DaemonId` on this session and verifies it equals `expected_daemon_id`.
    /// Fails closed if `expected_daemon_id` is blank, the daemon does not report a `daemon_id`,
    /// or the reported `daemon_id` differs.
    pub fn verify_daemon_id(&self, expected_daemon_id: &str) -> Result<String, String> {
        let expected = expected_daemon_id.trim();
        if expected.is_empty() {
            return Err("daemon identity mismatch: expected daemon_id is missing".into());
        }
        let actual = self.daemon_id().map_err(|e| {
            format!(
                "daemon identity mismatch: administrative connection did not report daemon_id ({e})"
            )
        })?;
        if actual != expected {
            return Err(format!(
                "daemon identity mismatch: administrative connection reached daemon {actual}, \
                 expected {expected}"
            ));
        }
        Ok(actual)
    }

    /// Queries `Request::IrohStatus` on this session, returning the full status or an error.
    pub fn iroh_status(&self) -> Result<thurm_proto::IrohStatus, String> {
        match self
            .client
            .request_timeout(Request::IrohStatus, Some(CLEANUP_TIMEOUT))
        {
            Ok(Response::IrohStatus(status)) => Ok(status),
            Ok(other) => Err(format!("unexpected daemon response: {other:?}")),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Queries `Request::IrohStatus` on this session and verifies that the daemon's reported
    /// `endpoint_id` matches `expected_endpoint_id`. Fails closed if missing or mismatched.
    pub fn verify_iroh_endpoint(
        &self,
        expected_endpoint_id: &str,
    ) -> Result<thurm_proto::IrohStatus, String> {
        let expected = thurm_config::validate_iroh_endpoint_id(expected_endpoint_id)?;
        let status = self.iroh_status()?;
        let actual = status
            .endpoint_id
            .as_deref()
            .and_then(|id| thurm_config::validate_iroh_endpoint_id(id).ok());
        match actual {
            Some(ref id) if id == &expected => Ok(status),
            Some(id) => Err(format!(
                "daemon identity mismatch: administrative connection reached Iroh endpoint {id}, \
                 expected {expected}"
            )),
            None => Err(format!(
                "daemon identity mismatch: administrative connection did not report an Iroh \
                 endpoint_id (expected {expected})"
            )),
        }
    }

    /// Queries `Request::DaemonId` and `Request::IrohStatus` on this session, verifying
    /// `expected_daemon_id` and/or `expected_endpoint_id` when supplied.
    ///
    /// When `expected_daemon_id` is supplied and verified on this session, an `IrohStatus` with
    /// `endpoint_id: None` (listener disabled) is accepted rather than rejected so callers can
    /// inspect and manage saved peers while the listener is stopped.
    pub fn iroh_status_checked(
        &self,
        expected_daemon_id: Option<&str>,
        expected_endpoint_id: Option<&str>,
    ) -> Result<RemoteIrohStatusResult, String> {
        let expected_ep = expected_endpoint_id
            .map(thurm_config::validate_iroh_endpoint_id)
            .transpose()?;
        let expected_did = expected_daemon_id.map(str::trim).filter(|s| !s.is_empty());
        let daemon_id = match expected_did {
            Some(exp_did) => Some(self.verify_daemon_id(exp_did)?),
            None => self.daemon_id().ok(),
        };
        let status = self.iroh_status()?;
        if let Some(ref exp_ep) = expected_ep {
            match status.endpoint_id.as_deref() {
                Some(raw_actual) => match thurm_config::validate_iroh_endpoint_id(raw_actual) {
                    Ok(ref id) if id == exp_ep => {}
                    Ok(id) => {
                        return Err(format!(
                            "daemon identity mismatch: administrative connection reached Iroh \
                             endpoint {id}, expected {exp_ep}"
                        ));
                    }
                    Err(_) => {
                        return Err(format!(
                            "daemon identity mismatch: administrative connection reported an \
                             invalid Iroh endpoint_id (expected {exp_ep})"
                        ));
                    }
                },
                None if expected_did.is_some() => {
                    // Verified `daemon_id` on this same session proves daemon identity even when
                    // the remote Iroh listener is disabled.
                }
                None => {
                    return Err(format!(
                        "daemon identity mismatch: administrative connection did not report an \
                         Iroh endpoint_id (expected {exp_ep})"
                    ));
                }
            }
        }
        Ok(RemoteIrohStatusResult {
            status,
            daemon_id,
            remote_socket: self.remote_socket.clone(),
        })
    }

    /// Queries `Request::IrohStatus` on this session, tolerating older daemons that do not
    /// implement it (returning `None`).
    pub fn query_iroh(&self) -> Option<PairingIroh> {
        match self
            .client
            .request_timeout(Request::IrohStatus, Some(IROH_QUERY_TIMEOUT))
        {
            Ok(Response::IrohStatus(status)) => PairingIroh::from_status(&status),
            _ => None,
        }
    }

    /// Authorizes an Iroh peer (`name`, `endpoint_id`) on this session's daemon via
    /// `Request::IrohAuthorizePeer`, validating inputs before sending. When
    /// `expected_daemon_endpoint_id` is given, verifies `Request::IrohStatus` on the same session
    /// matches it before mutating the allowlist.
    pub fn authorize_iroh_peer(
        &self,
        name: &str,
        endpoint_id: &str,
        expected_daemon_endpoint_id: Option<&str>,
    ) -> Result<thurm_proto::IrohStatus, String> {
        let trimmed_name = name.trim();
        validate_device_name(trimmed_name)?;
        let canonical_id = thurm_config::validate_iroh_endpoint_id(endpoint_id)?;
        if let Some(expected) = expected_daemon_endpoint_id {
            self.verify_iroh_endpoint(expected)?;
        }
        match self.client.request_timeout(
            Request::IrohAuthorizePeer {
                name: trimmed_name.to_owned(),
                endpoint_id: canonical_id,
            },
            Some(CLEANUP_TIMEOUT),
        ) {
            Ok(Response::IrohStatus(status)) => Ok(status),
            Ok(other) => Err(format!("unexpected daemon response: {other:?}")),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Revokes `device` via `Request::RevokePhone` on this session, failing closed unless
    /// `expected_daemon_id` is supplied and matches `Request::DaemonId` on this same session.
    ///
    /// When `expected_daemon_endpoint_id` is also supplied, checks `Request::IrohStatus` on this
    /// session: if `IrohStatus.endpoint_id` is `Some(...)`, it must match
    /// `expected_daemon_endpoint_id`; if `IrohStatus.endpoint_id` is `None` (listener stopped or
    /// disabled), the already-verified `expected_daemon_id` proves identity and revocation
    /// proceeds.
    pub fn revoke_phone_checked(
        &self,
        device: &str,
        expected_daemon_id: Option<&str>,
        expected_daemon_endpoint_id: Option<&str>,
    ) -> Result<(), String> {
        let trimmed_device = device.trim();
        validate_device_name(trimmed_device)?;
        let expected_did = expected_daemon_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "daemon identity mismatch: expected daemon_id is required for remote revocation"
                    .to_owned()
            })?;
        let expected_ep = expected_daemon_endpoint_id
            .map(thurm_config::validate_iroh_endpoint_id)
            .transpose()?;
        self.verify_daemon_id(expected_did)?;
        if let Some(ref exp_ep) = expected_ep {
            let status = self.iroh_status()?;
            if let Some(raw_actual) = status.endpoint_id.as_deref() {
                match thurm_config::validate_iroh_endpoint_id(raw_actual) {
                    Ok(ref id) if id == exp_ep => {}
                    Ok(id) => {
                        return Err(format!(
                            "daemon identity mismatch: administrative connection reached Iroh \
                             endpoint {id}, expected {exp_ep}"
                        ));
                    }
                    Err(_) => {
                        return Err(format!(
                            "daemon identity mismatch: administrative connection reported an \
                             invalid Iroh endpoint_id (expected {exp_ep})"
                        ));
                    }
                }
            }
        }
        self.revoke_phone(trimmed_device)
    }
}

impl PushCleanupClient for RemoteDaemonSession {
    fn revoke_phone(&self, device: &str) -> Result<(), String> {
        match self.client.request_timeout(
            Request::RevokePhone {
                name: device.to_owned(),
            },
            Some(CLEANUP_TIMEOUT),
        ) {
            Ok(Response::Ok) => Ok(()),
            Ok(other) => Err(format!("unexpected daemon response: {other:?}")),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// The most a cleanup step (the tunnel coming up, the daemon's Hello, a request) may take.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);
/// Bounded timeout for querying `Request::IrohStatus` during pairing host discovery.
const IROH_QUERY_TIMEOUT: Duration = Duration::from_secs(2);

enum TunnelDialAttempt {
    Connected(Arc<Client>),
    SocketNotReady(String),
    HandshakeFailed(String),
}

/// Opens a daemon client on `socket` with a bounded Hello, distinguishing a local tunnel socket
/// not yet accepting connections from a connected tunnel whose remote daemon failed Hello.
fn try_cleanup_client_timeout(socket: &Path, timeout: Duration) -> TunnelDialAttempt {
    let stream = match thurm_client::connect_daemon(socket) {
        Ok(s) => s,
        Err(e) => return TunnelDialAttempt::SocketNotReady(e.to_string()),
    };
    match Client::from_stream_timeout(
        stream,
        "thurm-pair-cleanup",
        false,
        &[],
        Some(timeout),
        |_| {},
        || {},
    ) {
        Ok(client) => TunnelDialAttempt::Connected(client),
        Err(e) => TunnelDialAttempt::HandshakeFailed(e.to_string()),
    }
}

/// Opens a daemon client on `socket` with a bounded Hello: a socket that accepts but never
/// answers must not hang pairing.
fn cleanup_client_timeout(socket: &Path, timeout: Duration) -> Result<Arc<Client>, String> {
    match try_cleanup_client_timeout(socket, timeout) {
        TunnelDialAttempt::Connected(client) => Ok(client),
        TunnelDialAttempt::SocketNotReady(e) | TunnelDialAttempt::HandshakeFailed(e) => Err(e),
    }
}

fn cleanup_client(socket: &Path) -> Result<Arc<Client>, String> {
    cleanup_client_timeout(socket, CLEANUP_TIMEOUT)
}

/// Queries `Request::IrohStatus` on a daemon socket (e.g., an active remote tunnel socket) with a
/// short timeout, tolerating older daemons that reject unknown requests. Returns `Some` only when
/// `status.running == true` and `status.endpoint_id` is valid.
pub fn query_iroh_on_socket(socket: &Path) -> Option<PairingIroh> {
    let client = cleanup_client_timeout(socket, IROH_QUERY_TIMEOUT).ok()?;
    let session = RemoteDaemonSession::from_client(client);
    session.query_iroh()
}

/// Queries `Request::IrohStatus` and `Request::DaemonId` on a local-peer daemon socket,
/// optionally verifying `expected_daemon_id` and/or `expected_daemon_endpoint_id`.
pub fn iroh_status_on_socket(
    socket: &Path,
    expected_daemon_id: Option<&str>,
    expected_daemon_endpoint_id: Option<&str>,
) -> Result<RemoteIrohStatusResult, String> {
    let expected_ep = expected_daemon_endpoint_id
        .map(thurm_config::validate_iroh_endpoint_id)
        .transpose()?;
    let client = cleanup_client(socket)?;
    let session = RemoteDaemonSession::from_client(client);
    session.iroh_status_checked(expected_daemon_id, expected_ep.as_deref())
}

/// Opens a short-lived SSH tunnel to an **already-running** remote daemon socket (via
/// [`connect_remote_daemon_if_running`], never invoking [`crate::start_daemon`]) and queries
/// `Request::IrohStatus` + `Request::DaemonId`, optionally verifying `expected_daemon_id` and/or
/// `expected_daemon_endpoint_id`.
pub fn iroh_status_on_remote(
    ssh: &Ssh,
    host_label: &str,
    configured_socket: Option<&str>,
    expected_daemon_id: Option<&str>,
    expected_daemon_endpoint_id: Option<&str>,
) -> Result<RemoteIrohStatusResult, String> {
    let expected_ep = expected_daemon_endpoint_id
        .map(thurm_config::validate_iroh_endpoint_id)
        .transpose()?;
    let session = connect_remote_daemon_if_running(ssh, host_label, configured_socket)?;
    session.iroh_status_checked(expected_daemon_id, expected_ep.as_deref())
}

/// Validates `name` and `endpoint_id`, connects to `socket`, optionally verifies
/// `expected_daemon_endpoint_id` via `Request::IrohStatus`, and sends
/// `Request::IrohAuthorizePeer { name, endpoint_id }`.
pub fn authorize_iroh_peer_on_socket(
    socket: &Path,
    name: &str,
    endpoint_id: &str,
    expected_daemon_endpoint_id: Option<&str>,
) -> Result<thurm_proto::IrohStatus, String> {
    let trimmed_name = name.trim();
    validate_device_name(trimmed_name)?;
    let canonical_id = thurm_config::validate_iroh_endpoint_id(endpoint_id)?;
    let expected = expected_daemon_endpoint_id
        .map(thurm_config::validate_iroh_endpoint_id)
        .transpose()?;
    let client = cleanup_client(socket)?;
    let session = RemoteDaemonSession::from_client(client);
    session.authorize_iroh_peer(trimmed_name, &canonical_id, expected.as_deref())
}

/// Validates `name` and `endpoint_id`, opens a short-lived SSH tunnel to the remote host's daemon
/// socket via [`connect_remote_daemon`], verifies `expected_daemon_endpoint_id` via
/// `Request::IrohStatus` when provided, and sends `Request::IrohAuthorizePeer`.
pub fn authorize_iroh_peer_on_remote(
    ssh: &Ssh,
    host_label: &str,
    configured_socket: Option<&str>,
    name: &str,
    endpoint_id: &str,
    expected_daemon_endpoint_id: Option<&str>,
) -> Result<thurm_proto::IrohStatus, String> {
    let trimmed_name = name.trim();
    validate_device_name(trimmed_name)?;
    let canonical_id = thurm_config::validate_iroh_endpoint_id(endpoint_id)?;
    let expected = expected_daemon_endpoint_id
        .map(thurm_config::validate_iroh_endpoint_id)
        .transpose()?;
    let session = connect_remote_daemon(ssh, host_label, configured_socket)?;
    session.authorize_iroh_peer(trimmed_name, &canonical_id, expected.as_deref())
}

/// Opens a short-lived SSH tunnel to an **already-running** remote daemon socket (via
/// [`connect_remote_daemon_if_running`], never invoking [`crate::start_daemon`]) and queries
/// ONLY `Request::DaemonId` (never `Request::IrohStatus`), returning the stable daemon identity
/// and resolved remote Unix socket path.
pub fn daemon_identity_on_remote(
    ssh: &Ssh,
    host_label: &str,
    configured_socket: Option<&str>,
) -> Result<RemoteDaemonIdentityResult, String> {
    let session = connect_remote_daemon_if_running(ssh, host_label, configured_socket)?;
    let daemon_id = session.daemon_id()?;
    let remote_socket = session
        .remote_socket()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("could not determine remote daemon socket on {host_label}"))?;
    Ok(RemoteDaemonIdentityResult {
        daemon_id,
        remote_socket,
    })
}

/// Resolves the remote daemon Unix socket path from `configured_socket` or `thurm remote-info`
/// over `ssh`.
pub fn resolve_remote_socket(
    ssh: &Ssh,
    host_label: &str,
    configured_socket: Option<&str>,
) -> Result<String, String> {
    match configured_socket {
        Some(s) => {
            if s.trim().is_empty() {
                Err(format!("configured remote socket for {host_label} is empty"))
            } else {
                Ok(s.to_owned())
            }
        }
        None => {
            let host = crate::probe(ssh).map_err(|e| e.to_string())?;
            if host.thurm.is_none() {
                return Err(format!("Thurm is not installed on {host_label}"));
            }
            host.info
                .map(|i| i.socket)
                .ok_or_else(|| format!("Thurm on {host_label} is too old; upgrade it first"))
        }
    }
}

/// Opens a short-lived SSH tunnel to the remote host's daemon socket via [`connect_remote_daemon`]
/// (starting the daemon on demand so saved registrations are loaded), verifies
/// `expected_remote_socket` BEFORE starting or dialing the daemon, verifies `expected_daemon_id`
/// via `Request::DaemonId` (and `expected_daemon_endpoint_id` when the listener reports one), and
/// sends `Request::RevokePhone { name: device }`.
pub fn revoke_phone_on_remote(
    ssh: &Ssh,
    host_label: &str,
    configured_socket: Option<&str>,
    device: &str,
    expected_daemon_id: Option<&str>,
    expected_daemon_endpoint_id: Option<&str>,
    expected_remote_socket: Option<&str>,
) -> Result<(), String> {
    let trimmed_device = device.trim();
    validate_device_name(trimmed_device)?;
    let expected_did = expected_daemon_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "daemon identity mismatch: expected daemon_id is required for remote revocation"
                .to_owned()
        })?;
    let expected_sock = expected_remote_socket
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "remote socket mismatch: expected_remote_socket is required for remote revocation"
                .to_owned()
        })?;
    let expected_ep = expected_daemon_endpoint_id
        .map(thurm_config::validate_iroh_endpoint_id)
        .transpose()?;
    let actual_sock = resolve_remote_socket(ssh, host_label, configured_socket)?;
    if actual_sock != expected_sock {
        return Err(format!(
            "remote socket mismatch: {host_label} now points to socket {actual_sock:?}, \
             expected {expected_sock:?}"
        ));
    }
    let session = connect_remote_daemon_with_resolved_socket(
        ssh,
        host_label,
        actual_sock,
        RemoteDaemonStartMode::StartIfStopped,
    )?;
    session.revoke_phone_checked(trimmed_device, Some(expected_did), expected_ep.as_deref())
}

/// Connects to the `thurmd` that `ssh` reaches, for push cleanup and explicit mutations: through
/// `ssh` itself (never a tunnel or tailnet route the remote may also have, which can lead to
/// another daemon), starting the daemon first if it is stopped so its saved registrations are
/// loaded.
pub fn connect_remote_daemon(
    ssh: &Ssh,
    host_label: &str,
    configured_socket: Option<&str>,
) -> Result<RemoteDaemonSession, String> {
    connect_remote_daemon_with_mode(
        ssh,
        host_label,
        configured_socket,
        RemoteDaemonStartMode::StartIfStopped,
    )
}

/// Connects to an already-running `thurmd` behind `ssh` without invoking [`crate::start_daemon`],
/// returning an unavailable error if no daemon is listening on the remote socket.
pub fn connect_remote_daemon_if_running(
    ssh: &Ssh,
    host_label: &str,
    configured_socket: Option<&str>,
) -> Result<RemoteDaemonSession, String> {
    connect_remote_daemon_with_mode(
        ssh,
        host_label,
        configured_socket,
        RemoteDaemonStartMode::RunningOnly,
    )
}

/// Connects to the `thurmd` that `ssh` reaches using the specified [`RemoteDaemonStartMode`].
pub fn connect_remote_daemon_with_mode(
    ssh: &Ssh,
    host_label: &str,
    configured_socket: Option<&str>,
    start_mode: RemoteDaemonStartMode,
) -> Result<RemoteDaemonSession, String> {
    let remote_socket = resolve_remote_socket(ssh, host_label, configured_socket)?;
    connect_remote_daemon_with_resolved_socket(ssh, host_label, remote_socket, start_mode)
}

fn connect_remote_daemon_with_resolved_socket(
    ssh: &Ssh,
    host_label: &str,
    remote_socket: String,
    start_mode: RemoteDaemonStartMode,
) -> Result<RemoteDaemonSession, String> {
    crate::ssh::prepare_dir().map_err(|e| e.to_string())?;
    let effective = ssh.effective_config().map_err(|e| e.to_string())?;
    crate::ssh::check_forwards(&effective)?;
    if start_mode == RemoteDaemonStartMode::StartIfStopped {
        crate::start_daemon(ssh, &remote_socket).map_err(|e| e.to_string())?;
    }

    static NEXT_TUNNEL: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT_TUNNEL.fetch_add(1, Ordering::Relaxed);
    let local_sock =
        thurm_config::remote_dir().join(format!("pair-cleanup-{}-{seq}.sock", std::process::id()));
    let _ = std::fs::remove_file(&local_sock);
    let mut cmd = ssh.try_admin_tunnel_command(&local_sock, &remote_socket)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start ssh tunnel to {host_label}: {e}"))?;
    let stderr = Arc::new(Mutex::new(String::new()));
    if let Some(mut pipe) = child.stderr.take() {
        let sink = stderr.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut s = sink.lock();
                s.push_str(&String::from_utf8_lossy(&buf[..n]));
                if s.len() > 8 * 1024 {
                    let cut = s.len() - 4 * 1024;
                    let cut = (cut..s.len()).find(|&i| s.is_char_boundary(i)).unwrap_or(0);
                    s.drain(..cut);
                }
            }
        });
    }
    let give_up = |child: &mut Child, why: String| {
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&local_sock);
        let detail = stderr.lock().trim().to_owned();
        if detail.is_empty() {
            why
        } else {
            format!("{why} ({detail})")
        }
    };

    let deadline = Instant::now() + CLEANUP_TIMEOUT;
    let dial_timeout = match start_mode {
        RemoteDaemonStartMode::StartIfStopped => CLEANUP_TIMEOUT,
        RemoteDaemonStartMode::RunningOnly => IROH_QUERY_TIMEOUT,
    };
    let mut last_err = String::from("timed out waiting for the remote daemon tunnel");
    let mut socket_not_ready_attempts: u32 = 0;
    let mut handshake_failures: u32 = 0;
    loop {
        if local_sock.exists() {
            match try_cleanup_client_timeout(&local_sock, dial_timeout) {
                TunnelDialAttempt::Connected(client) => {
                    return Ok(RemoteDaemonSession {
                        client,
                        tunnel: Some((child, local_sock)),
                        remote_socket: Some(remote_socket),
                    });
                }
                TunnelDialAttempt::SocketNotReady(e) => {
                    last_err = e;
                    if start_mode == RemoteDaemonStartMode::RunningOnly {
                        socket_not_ready_attempts += 1;
                        if socket_not_ready_attempts >= 6 {
                            return Err(give_up(
                                &mut child,
                                format!("Thurm daemon on {host_label} is unavailable: {last_err}"),
                            ));
                        }
                    }
                }
                TunnelDialAttempt::HandshakeFailed(e) => {
                    last_err = e;
                    if start_mode == RemoteDaemonStartMode::RunningOnly {
                        handshake_failures += 1;
                        if handshake_failures >= 2 {
                            return Err(give_up(
                                &mut child,
                                format!("Thurm daemon on {host_label} is unavailable: {last_err}"),
                            ));
                        }
                    }
                }
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(give_up(
                &mut child,
                format!("ssh tunnel to {host_label} exited ({status})"),
            ));
        }
        if Instant::now() >= deadline {
            return Err(give_up(&mut child, last_err));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Phone names on hosts whose key was (or may have been) replaced but whose push cleanup has not
/// been confirmed: written before the key edit, removed once the host's daemon has revoked.
/// Entries are keyed by [`journal_host_key`], where the host's ssh config leads.
/// Cleanup is a name-wide `RevokePhone`, harmless to repeat, so an entry for an edit that never
/// happened costs nothing but a reconnect.
#[derive(Clone, Debug)]
pub struct PendingPushRevokes {
    path: PathBuf,
}

impl Default for PendingPushRevokes {
    fn default() -> Self {
        Self::new(thurm_config::remote_dir().join("pending-push-revokes.json"))
    }
}

static PENDING_REVOKES_LOCK: Mutex<()> = Mutex::new(());
static PENDING_REVOKES_TMP: AtomicU64 = AtomicU64::new(1);

impl PendingPushRevokes {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn entry(host_key: &str, device: &str) -> String {
        format!("{host_key}\0{device}")
    }

    fn load_unlocked(&self) -> Result<BTreeSet<String>, String> {
        match std::fs::read(&self.path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Writes durably (fsync, then rename): an entry must survive a crash right after.
    fn save_unlocked(&self, set: &BTreeSet<String>) -> Result<(), String> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let seq = PENDING_REVOKES_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .path
            .with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(&serde_json::to_vec(set).map_err(|e| e.to_string())?)
            .and_then(|()| f.sync_all())
            .map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &self.path).map_err(|e| e.to_string())
    }

    /// Whether cleanup is pending for `device` on `host_key`. A record that exists but can't be
    /// read is an error: the caller stops rather than guess (skipping a cleanup, or rewriting the
    /// record and losing the other entries in it).
    pub fn contains(&self, host_key: &str, device: &str) -> Result<bool, String> {
        let _guard = PENDING_REVOKES_LOCK.lock();
        Ok(self
            .load_unlocked()?
            .contains(&Self::entry(host_key, device)))
    }

    /// Records `device` on `host_key` as pending. Fails, leaving the record as it is, when it
    /// can't be read.
    pub fn insert(&self, host_key: &str, device: &str) -> Result<(), String> {
        let _guard = PENDING_REVOKES_LOCK.lock();
        let mut set = self.load_unlocked()?;
        if set.insert(Self::entry(host_key, device)) {
            self.save_unlocked(&set)?;
        }
        Ok(())
    }

    pub fn remove(&self, host_key: &str, device: &str) -> Result<(), String> {
        let _guard = PENDING_REVOKES_LOCK.lock();
        let mut set = self.load_unlocked()?;
        if set.remove(&Self::entry(host_key, device)) {
            self.save_unlocked(&set)?;
        }
        Ok(())
    }
}

/// The journal key for a `[[remote]]` host: its name and where `ssh -G` says it leads, so a
/// cleanup left pending for one host is not replayed on another the alias is later pointed at.
pub fn journal_host_key(name: &str, ssh: &Ssh) -> Result<String, String> {
    let e = parse_effective(&ssh.effective_config().map_err(|e| e.to_string())?, &home());
    let alias = e.host_key_alias.as_deref().unwrap_or("");
    Ok(format!(
        "remote:{name}\0{}@{}:{}\0{alias}",
        e.user, e.hostname, e.port
    ))
}

/// Like [`journal_host_key`], computed from the **unbridged** `Ssh` target and anchored with a
/// stable WireGuard tunnel identity (`wg_profile`, `server_public_key_b64`) so retries and
/// mutual exclusion never depend on a transient `127.0.0.1:<ephemeral>` bridge port.
pub fn journal_host_key_for_wireguard(
    name: &str,
    unbridged_ssh: &Ssh,
    wg_profile: &str,
    server_public_key_b64: &str,
) -> Result<String, String> {
    let base = journal_host_key(name, unbridged_ssh)?;
    Ok(format!("{base}\0wg:{wg_profile}:{server_public_key_b64}"))
}

/// Holds one host and device's replacement (pending check, key edit, revoke, journal removal)
/// for its whole length: two overlapping replacements of the same phone would otherwise share
/// one journal entry, and the first to finish would clear the second's.
struct Transaction(String);

static TRANSACTIONS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static TRANSACTION_DONE: parking_lot::Condvar = parking_lot::Condvar::new();

impl Transaction {
    fn begin(host_key: &str, device: &str) -> Self {
        let id = PendingPushRevokes::entry(host_key, device);
        let mut running = TRANSACTIONS.lock();
        while running.contains(&id) {
            TRANSACTION_DONE.wait(&mut running);
        }
        running.insert(id.clone());
        Transaction(id)
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        TRANSACTIONS.lock().remove(&self.0);
        TRANSACTION_DONE.notify_all();
    }
}

/// What to do when another key has the device's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnConflict {
    /// Change nothing and return [`PairingError::WouldReplace`]: nobody agreed to replace it.
    Refuse,
    Replace,
}

/// Authorizes `key` on `ssh`; when that replaces another key under the same device name, the
/// host's daemon then revokes the name (`RevokePhone`), so the phone that held the old key loses
/// its push registration and its open connections. Returns whether a key was replaced.
///
/// - Another key under the name is replaced only with [`OnConflict::Replace`]. The check and the
///   edit are one locked step on the host, so a key added meanwhile counts too.
/// - A new name (or the same key again) needs no daemon, unless an earlier attempt's cleanup is
///   still pending, which this finishes.
/// - Replacing a key reaches the daemon first and changes nothing when it can't.
/// - The pending cleanup is recorded durably before the key edit, so an edit whose reply was
///   lost, or a crash after it, is cleaned up by the next attempt with the same key.
pub fn authorize_with_push_cleanup<F, C>(
    ssh: &dyn RemoteExec,
    key: &DeviceKey,
    host_label: &str,
    pending: &PendingPushRevokes,
    host_key: &str,
    on_conflict: OnConflict,
    open_daemon: F,
) -> Result<bool, PairingError>
where
    F: FnOnce() -> Result<C, String>,
    C: PushCleanupClient,
{
    let _transaction = Transaction::begin(host_key, &key.device);
    let was_pending = pending.contains(host_key, &key.device).map_err(|e| {
        PairingError::PushCleanup(format!(
            "{}'s key on {host_label} was not changed: the record of pending cleanups can't be \
             read ({e})",
            key.device
        ))
    })?;
    let cleanup_error = |e: String| {
        PairingError::PushCleanup(format!(
            "replaced {}'s key on {host_label}, but could not revoke the previous phone's \
             notifications ({e}); add the key again to finish",
            key.device
        ))
    };
    match edit_inner(ssh, &key.key, &key.device, true) {
        Ok(_) => {
            if !was_pending {
                return Ok(false);
            }
            // The key is in; what is left is an earlier replacement's cleanup.
            let still_pending = |e: String| {
                PairingError::CleanupPending(format!(
                    "added {}'s key on {host_label}; an earlier replacement still has to revoke                      the previous phone's notifications ({e}): add the key again to retry",
                    key.device
                ))
            };
            let daemon = open_daemon().map_err(still_pending)?;
            daemon.revoke_phone(&key.device).map_err(still_pending)?;
            let _ = pending.remove(host_key, &key.device);
            Ok(true)
        }
        Err(PairingError::WouldReplace) if on_conflict == OnConflict::Replace => {
            let daemon = open_daemon().map_err(|e| {
                PairingError::PushCleanup(format!(
                    "{}'s key on {host_label} was not replaced: its Thurm could not be reached \
                     to revoke the previous phone ({e})",
                    key.device
                ))
            })?;
            pending.insert(host_key, &key.device).map_err(|e| {
                PairingError::PushCleanup(format!(
                    "{}'s key on {host_label} was not replaced: could not record the cleanup \
                     ({e})",
                    key.device
                ))
            })?;
            edit_inner(ssh, &key.key, &key.device, false)?;
            daemon.revoke_phone(&key.device).map_err(cleanup_error)?;
            let _ = pending.remove(host_key, &key.device);
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

/// Removes the device's keys from the host's `authorized_keys`.
pub fn revoke(ssh: &dyn RemoteExec, device: &str) -> Result<(), PairingError> {
    edit(ssh, "", device).map(|_| ())
}

/// Removes only this key of the device from the host's `authorized_keys`.
pub fn revoke_key(ssh: &dyn RemoteExec, key: &DeviceKey) -> Result<(), PairingError> {
    let blob = key.key.split(' ').nth(1).unwrap_or_default();
    if blob.is_empty() {
        return Err(PairingError::Invalid("the key is empty".into()));
    }
    run_edit(ssh, &key.device, &["", &key.device, "", blob]).map(|_| ())
}

/// The devices with a key in the host's `authorized_keys`.
pub fn devices(ssh: &dyn RemoteExec) -> Result<Vec<String>, SshError> {
    let out = ssh.run(LIST, &[], None, Duration::from_secs(30))?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The same devices with their keys. Each record has a prefix, so that what a login prints is not
/// taken for a device.
pub fn device_keys(ssh: &dyn RemoteExec) -> Result<Vec<DeviceKey>, SshError> {
    let out = ssh.run(LIST, &["keys"], None, Duration::from_secs(30))?;
    Ok(out
        .lines()
        .filter_map(|l| l.trim().strip_prefix("thurm-device ")?.split_once(' '))
        .filter(|(blob, _)| !blob.is_empty())
        .map(|(blob, device)| DeviceKey {
            key: format!("ecdsa-sha2-nistp256 {blob}"),
            device: device.to_owned(),
        })
        .collect())
}

/// What to put in the NixOS configuration when the host's keys are managed there.
pub fn nixos_snippet(key: &DeviceKey) -> String {
    format!(
        "users.users.<name>.openssh.authorizedKeys.keys = [\n  {}\n];",
        nix_string(&key.line())
    )
}

/// `s` as a Nix double-quoted string: nothing in it can end the string or interpolate.
fn nix_string(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${");
    format!("\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBCX3gCbaYfg5u9YLs2Wl/JueENke93ZHXviQRq40gOlkHjaEa1MveakIBTyg0/VVXe/fFWxV3pteMd9Pe1sUf8g= thurm-ios:iPhone";

    #[test]
    fn effective_config_parsed() {
        let out = "user me\nhostname devbox.tail1234.ts.net\nport 2222\n\
                   globalknownhostsfile /etc/ssh/ssh_known_hosts /etc/ssh/ssh_known_hosts2\n\
                   userknownhostsfile ~/.ssh/known_hosts /Users/me/.ssh/known_hosts2\n\
                   proxyjump bastion\nforwardagent no\n";
        let e = parse_effective(out, "/Users/me/");
        assert_eq!(e.hostname, "devbox.tail1234.ts.net");
        assert_eq!((e.user.as_str(), e.port), ("me", 2222));
        assert_eq!(
            e.known_hosts,
            [
                "/Users/me/.ssh/known_hosts",
                "/Users/me/.ssh/known_hosts2",
                "/etc/ssh/ssh_known_hosts",
                "/etc/ssh/ssh_known_hosts2"
            ]
        );
        assert_eq!(e.proxy.as_deref(), Some("bastion"));
        assert_eq!(known_hosts_name(&e), "[devbox.tail1234.ts.net]:2222");

        let e = parse_effective("hostname box\nport 22\nproxycommand nc %h %p\n", "/h");
        assert_eq!(known_hosts_name(&e), "box");
        assert_eq!(e.proxy.as_deref(), Some("nc %h %p"));
        let e = parse_effective("hostname box\nport 2222\nhostkeyalias pi\n", "/h");
        assert_eq!(
            known_hosts_name(&e),
            "pi",
            "an alias is looked up without the port"
        );
        let e = parse_effective("hostname box\nhostkeyalias none\nproxyjump none\n", "/h");
        assert_eq!((e.host_key_alias, e.proxy, e.port), (None, None, 22));
    }

    #[test]
    fn fingerprints_parsed() {
        // `ssh-keygen -F box -l` of a plain and a hashed file look the same.
        let out = "# Host box found: line 1 \n\
                   box ED25519 SHA256:lBOVIvp/z0nqDwBoCI+aJr9wixgrTa0wELPnaW1olMM\n\
                   # Host box found: line 3 \n\
                   box ECDSA SHA256:q5OE3EiiWpgTWtcXhBrh6XKIX3ZzDNQAwQ/GQikWp3o\n";
        let (keys, revoked) = parse_fingerprints(out);
        assert_eq!(
            keys,
            [
                "SHA256:lBOVIvp/z0nqDwBoCI+aJr9wixgrTa0wELPnaW1olMM",
                "SHA256:q5OE3EiiWpgTWtcXhBrh6XKIX3ZzDNQAwQ/GQikWp3o"
            ]
        );
        assert!(revoked.is_empty());
        let out = "# Host [box]:2222 found: line 2 \n\
                   [box]:2222 RSA SHA256:abc\n\
                   # Host [box]:2222 found: line 4 REVOKED\n\
                   [box]:2222 ED25519 SHA256:old\n\
                   # Host [box]:2222 found: line 5 CA\n\
                   [box]:2222 ECDSA SHA256:ca\n";
        let (keys, revoked) = parse_fingerprints(out);
        assert_eq!(keys, ["SHA256:abc"]);
        assert_eq!(revoked, ["SHA256:old"]);
        assert_eq!(parse_fingerprints(""), (vec![], vec![]));
    }

    /// Against the real `ssh-keygen`: plain, hashed, `[host]:port` and a revoked key.
    #[test]
    fn host_keys_found_in_known_hosts() {
        let dir = std::env::temp_dir().join(format!("thurm-pair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut pubs = Vec::new();
        for (name, kind) in [("a", "ed25519"), ("b", "ecdsa"), ("c", "ed25519")] {
            let ok = Command::new("ssh-keygen")
                .args(["-q", "-t", kind, "-N", "", "-f"])
                .arg(dir.join(name))
                .status()
                .unwrap()
                .success();
            assert!(ok);
            let p = std::fs::read_to_string(dir.join(format!("{name}.pub"))).unwrap();
            pubs.push(p.split(' ').take(2).collect::<Vec<_>>().join(" "));
        }
        let known = dir.join("known_hosts");
        std::fs::write(
            &known,
            format!(
                "box {a}\nbox {b}\n[box]:2222 {c}\n@revoked [box]:2222 {c}\n",
                a = pubs[0],
                b = pubs[1],
                c = pubs[2]
            ),
        )
        .unwrap();
        let fp = |i: usize| {
            let out = Command::new("ssh-keygen")
                .arg("-lf")
                .arg(dir.join(format!("{}.pub", ["a", "b", "c"][i])))
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .split(' ')
                .nth(1)
                .unwrap()
                .to_owned()
        };
        let hashed = dir.join("hashed");
        std::fs::copy(&known, &hashed).unwrap();
        assert!(
            Command::new("ssh-keygen")
                .args(["-q", "-H", "-f"])
                .arg(&hashed)
                .output()
                .unwrap()
                .status
                .success()
        );
        let config = dir.join("config");
        let ssh_for = |port: u16, file: &Path| Ssh {
            target: "box".into(),
            config: config.clone(),
            program: "ssh".into(),
            extra: vec![
                "-p".into(),
                port.to_string(),
                "-o".into(),
                format!("UserKnownHostsFile={}", file.display()),
                "-o".into(),
                "GlobalKnownHostsFile=none".into(),
            ],
            ssh_agent: crate::SshAgentConfig::default(),
        };
        std::fs::write(&config, "").unwrap();
        let remote = RemoteConfig {
            name: "box".into(),
            host: "box".into(),
            socket: Some("/run/x.sock".into()),
            ..Default::default()
        };
        for file in [&known, &hashed] {
            let e = host_entry(&remote, &ssh_for(22, file));
            assert_eq!(e.host_keys, [fp(0), fp(1)], "{}", file.display());
            assert_eq!((e.host.as_str(), e.port), ("box", 22));
            assert_eq!(e.socket.as_deref(), Some("/run/x.sock"));
            assert!(e.error.is_none());
            // The port's own entry, and its key is revoked.
            let e = host_entry(&remote, &ssh_for(2222, file));
            assert!(e.host_keys.is_empty());
            assert!(e.error.unwrap().contains("[box]:2222"));
        }
        std::fs::write(&known, format!("[box]:2222 {}\n", pubs[0])).unwrap();
        assert_eq!(
            host_entry(&remote, &ssh_for(2222, &known)).host_keys,
            [fp(0)]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_keys_validated() {
        let k = DeviceKey::parse(&format!("  {KEY}\n")).unwrap();
        assert_eq!(k.device, "iPhone");
        assert!(k.key.starts_with("ecdsa-sha2-nistp256 AAAAE2"));
        assert!(
            k.line()
                .starts_with("restrict,port-forwarding ecdsa-sha2-nistp256 ")
        );
        assert!(k.line().ends_with(" thurm-ios:iPhone"));

        assert!(DeviceKey::parse(&KEY.replace("thurm-ios:", "")).is_err());
        assert!(DeviceKey::parse(&KEY.replace("thurm-ios:iPhone", "thurm-ios:")).is_err());
        assert!(DeviceKey::parse(&format!("command=\"x\" {KEY}")).is_err());
        assert!(DeviceKey::parse(&format!("{KEY}\nssh-ed25519 AAAA x")).is_err());
        assert!(DeviceKey::parse(&KEY.replace("iPhone", "i\tPhone")).is_err());
        assert!(DeviceKey::parse(&KEY.replace("iPhone", "Ann's")).is_err());
        assert!(
            DeviceKey::parse(
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINx8GUwWGlzynTf2livkowYPZiyb97ww3S3Lhj7csFN+ thurm-ios:x"
            )
            .is_err()
        );
        // 104 bytes of something else.
        let garbage = base64::engine::general_purpose::STANDARD.encode([0x41u8; 104]);
        assert!(DeviceKey::parse(&format!("ecdsa-sha2-nistp256 {garbage} thurm-ios:x")).is_err());
        // A key blob with bytes after the point.
        let parts: Vec<&str> = KEY.split(' ').collect();
        let mut blob = base64::engine::general_purpose::STANDARD
            .decode(parts[1])
            .unwrap();
        assert_eq!(blob.len(), 104);
        blob.push(0);
        let long = base64::engine::general_purpose::STANDARD.encode(&blob);
        assert!(DeviceKey::parse(&format!("{} {long} {}", parts[0], parts[2])).is_err());
    }

    /// The edit script, run by `/bin/sh` on a scratch home (the loopback tests run it over ssh).
    /// The home, and environment the remote script would get from sshd.
    struct Local<'a>(std::path::PathBuf, Vec<(&'a str, &'a str)>);

    impl RemoteExec for Local<'_> {
        fn run(
            &self,
            script: &str,
            args: &[&str],
            _input: Option<&[u8]>,
            _timeout: Duration,
        ) -> Result<String, SshError> {
            let out = Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .arg("thurm")
                .args(args)
                .env("THURM_HOME", &self.0)
                .envs(self.1.iter().copied())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            match out.status.code() {
                Some(0) => Ok(stdout),
                code => Err(SshError::Remote {
                    code: code.unwrap_or(-1),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                }),
            }
        }
    }

    /// An account whose login prints something first.
    struct Banner<'a>(&'a Local<'a>, &'a str);

    impl RemoteExec for Banner<'_> {
        fn run(
            &self,
            script: &str,
            args: &[&str],
            input: Option<&[u8]>,
            timeout: Duration,
        ) -> Result<String, SshError> {
            let out = self.0.run(script, args, input, timeout)?;
            Ok(format!("{}{out}", self.1))
        }
    }

    /// A device name can't end the Nix string or interpolate into the configuration.
    #[test]
    fn nixos_snippet_is_one_string_literal() {
        let base = DeviceKey::parse(KEY).unwrap();
        assert!(DeviceKey::parse(&KEY.replace("iPhone", "a\"${builtins.x}")).is_err());
        let k = DeviceKey {
            key: base.key.clone(),
            device: "a\"${builtins.x}".into(),
        };
        let snippet = nixos_snippet(&k);
        assert!(
            snippet.ends_with(" thurm-ios:a\\\"\\${builtins.x}\"\n];"),
            "{snippet}"
        );
        assert_eq!(nix_string("a\\b\"c${d}$e"), "\"a\\\\b\\\"c\\${d}$e\"");
        assert_eq!(
            nixos_snippet(&base),
            format!(
                "users.users.<name>.openssh.authorizedKeys.keys = [\n  \"{}\"\n];",
                base.line()
            )
        );
    }

    #[test]
    fn renaming_device_deduplicates_key_and_revokes_cleanly() {
        let home = std::env::temp_dir().join(format!("thurm-pair-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let local = Local(home.clone(), vec![]);
        let file = home.join(".ssh/authorized_keys");

        let k1 = DeviceKey::parse(KEY).unwrap();
        // Second distinct P-256 blob for a second uniquely-named phone.
        let mut blob2 = base64::engine::general_purpose::STANDARD
            .decode(KEY.split(' ').nth(1).unwrap())
            .unwrap();
        blob2[103] ^= 0x01;
        let k2 = DeviceKey::parse(&format!(
            "ecdsa-sha2-nistp256 {} thurm-ios:iPhone-9c04",
            base64::engine::general_purpose::STANDARD.encode(&blob2)
        ))
        .unwrap();

        authorize(&local, &k1).unwrap();
        authorize(&local, &k2).unwrap();
        assert_eq!(device_keys(&local).unwrap(), [k1.clone(), k2.clone()]);
        // The second banner has no newline of its own.
        let chatty = Banner(&local, "Welcome iPhone\nLast login: iPad");
        assert_eq!(device_keys(&chatty).unwrap(), [k1.clone(), k2.clone()]);
        assert_eq!(devices(&local).unwrap(), ["iPhone", "iPhone-9c04"]);
        // A line without its key lets nobody in, and holds no name.
        let whole = std::fs::read_to_string(&file).unwrap();
        let broken = "restrict,port-forwarding ecdsa-sha2-nistp256  thurm-ios:iPad";
        std::fs::write(&file, format!("{whole}{broken}\n")).unwrap();
        assert_eq!(device_keys(&local).unwrap(), [k1.clone(), k2.clone()]);
        std::fs::write(&file, whole).unwrap();

        // Renaming k1 from generic "iPhone" to unique "iPhone-7f3a" removes the old "iPhone" line
        // so revoking "iPhone-7f3a" leaves zero entries for k1.
        let renamed = DeviceKey {
            key: k1.key.clone(),
            device: "iPhone-7f3a".into(),
        };
        authorize(&local, &renamed).unwrap();
        let content = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(!lines.contains(&k1.line().as_str()));
        assert!(lines.contains(&renamed.line().as_str()));
        assert!(lines.contains(&k2.line().as_str()));

        // Revoking "iPhone-7f3a" removes only k1, preserving k2 ("iPhone-9c04").
        revoke(&local, "iPhone-7f3a").unwrap();
        assert_eq!(devices(&local).unwrap(), ["iPhone-9c04"]);
        let content = std::fs::read_to_string(&file).unwrap();
        assert!(!content.contains(&k1.key));
        assert!(content.contains(&k2.line()));
        let _ = std::fs::remove_dir_all(&home);
    }

    const LINK: (&str, &str) = ("THURM_PAIR_LOCK", "link");

    fn has_flock() -> bool {
        Command::new("/bin/sh")
            .args(["-c", "command -v flock"])
            .output()
            .unwrap()
            .status
            .success()
    }

    fn hostname() -> String {
        let out = Command::new("uname").arg("-n").output().unwrap().stdout;
        String::from_utf8(out).unwrap().trim().to_owned()
    }

    /// Edits at the same moment (two Macs adding phones) each keep the other's key: editors
    /// with `flock` and without it mixed on one file (hosts sharing a home), and all without.
    #[test]
    fn concurrent_edits_keep_every_key() {
        for mixed in [true, false] {
            let home =
                std::env::temp_dir().join(format!("thurm-pairlock-{}-{mixed}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).unwrap();
            let names: Vec<String> = (0..8).map(|i| format!("dev{i}")).collect();
            let threads: Vec<_> = names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let home = home.clone();
                    let env = if mixed && i % 2 == 0 {
                        vec![]
                    } else {
                        vec![LINK]
                    };
                    let mut blob = base64::engine::general_purpose::STANDARD
                        .decode(KEY.split(' ').nth(1).unwrap())
                        .unwrap();
                    blob[103] ^= (i as u8) + 1;
                    let k = DeviceKey::parse(&format!(
                        "ecdsa-sha2-nistp256 {} thurm-ios:{name}",
                        base64::engine::general_purpose::STANDARD.encode(&blob)
                    ))
                    .unwrap();
                    std::thread::spawn(move || authorize(&Local(home, env), &k).unwrap())
                })
                .collect();
            for t in threads {
                t.join().unwrap();
            }
            let mut listed = devices(&Local(home.clone(), vec![])).unwrap();
            listed.sort();
            assert_eq!(
                listed, names,
                "no key lost to another edit (mixed: {mixed})"
            );
            let link = home.join(".ssh/.authorized_keys.thurm-lk");
            assert!(link.symlink_metadata().is_err(), "the lock is released");
            let _ = std::fs::remove_dir_all(&home);
        }
    }

    /// A held lock is waited for. One whose holder is gone is reclaimed only by an editor
    /// holding `flock` (two reclaiming at once could each remove the other's fresh lock), and
    /// never one held from another host.
    #[test]
    fn a_held_lock_is_waited_for_and_reclaimed_only_safely() {
        let home = std::env::temp_dir().join(format!("thurm-pairheld-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        let link = ssh.join(".authorized_keys.thurm-lk");
        let file = ssh.join("authorized_keys");
        let key = |name: &str| DeviceKey::parse(&KEY.replace("iPhone", name)).unwrap();
        let host = hostname();
        let listed = |name: &str| {
            devices(&Local(home.clone(), vec![]))
                .unwrap()
                .contains(&name.to_owned())
        };

        // Held from another host, released while the edit waits: it goes ahead then, with or
        // without flock.
        for env in [vec![], vec![LINK]] {
            std::os::unix::fs::symlink("1@elsewhere", &link).unwrap();
            let released = link.clone();
            let holder = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                std::fs::remove_file(released).unwrap();
            });
            let name = format!("waited{}", env.len());
            let started = std::time::Instant::now();
            authorize(&Local(home.clone(), env), &key(&name)).unwrap();
            assert!(
                started.elapsed() >= Duration::from_millis(2500),
                "went ahead under a held lock after {:?}",
                started.elapsed()
            );
            holder.join().unwrap();
            assert!(listed(&name));
        }

        // Left by a holder on this host that is gone. Without flock: not taken over; the edit
        // gives up, names the lock, and changes nothing.
        let mut gone = Command::new("true").spawn().unwrap();
        let pid = gone.id();
        gone.wait().unwrap();
        std::os::unix::fs::symlink(format!("{pid}@{host}"), &link).unwrap();
        let before = std::fs::read_to_string(&file).unwrap();
        let env = vec![LINK, ("THURM_PAIR_LOCK_WAIT", "2")];
        let err = authorize(&Local(home.clone(), env), &key("late"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("being changed by another Thurm"), "{err}");
        assert!(err.contains(".authorized_keys.thurm-lk"), "{err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        assert!(link.symlink_metadata().is_ok(), "the lock is left alone");

        if has_flock() {
            // With flock: reclaimed at once.
            let started = std::time::Instant::now();
            authorize(&Local(home.clone(), vec![]), &key("reclaimed")).unwrap();
            assert!(started.elapsed() < Duration::from_secs(2));
            assert!(listed("reclaimed"));
            assert!(link.symlink_metadata().is_err());

            // Another process holding the flock is waited for.
            let mut holder = Command::new("flock")
                .arg(ssh.join(".authorized_keys.thurm-lock"))
                .args(["sleep", "3"])
                .spawn()
                .unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let started = std::time::Instant::now();
            authorize(&Local(home.clone(), vec![]), &key("flocked")).unwrap();
            assert!(started.elapsed() >= Duration::from_secs(2));
            holder.wait().unwrap();
            assert!(listed("flocked"));
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Reproducing the mixed flock + link-only TOCTOU race deterministically:
    /// if a flock editor reads an exiting link-only holder's PID (`O = <dead>@<host>`),
    /// and a new live link-only editor replaces `$K` before reclaim runs, the flock editor
    /// must re-check `readlink` after `! kill -0` and leave the new live lock untouched.
    /// Non-numeric PID targets are likewise never blindly unlinked.
    #[test]
    fn reclaim_rechecks_link_target_after_dead_pid_check() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("thurm-pair-toctou-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let ssh = home.join(".ssh");
        let bin = base.join("bin");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::create_dir_all(&bin).unwrap();

        let host = hostname();
        let link = ssh.join(".authorized_keys.thurm-lk");
        let key = |name: &str| DeviceKey::parse(&KEY.replace("iPhone", name)).unwrap();

        let mut gone = Command::new("true").spawn().unwrap();
        let dead_pid = gone.id();
        gone.wait().unwrap();
        let live_pid = std::process::id();

        let write_exec = |name: &str, body: &str| {
            let p = bin.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        // Shim `flock` so this deterministic test runs on both macOS and Linux.
        write_exec("flock", "#!/bin/sh\nexit 0\n");

        // Shim `readlink`: first call returns `<dead_pid>@<host>` (simulating reading an exiting
        // link-only holder just before it unlinks `$K` and another live editor acquires `$K`);
        // subsequent calls return the real symlink target (`<live_pid>@<host>`).
        let real_readlink = String::from_utf8(
            Command::new("/bin/sh")
                .args(["-c", "command -v readlink"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let state_file = base.join("readlink-called");
        write_exec(
            "readlink",
            &format!(
                "#!/bin/sh\nif [ ! -f \"{}\" ]; then\n  : > \"{}\"\n  printf '%s\\n' \"{dead_pid}@{host}\"\n  exit 0\nfi\nexec \"{real_readlink}\" \"$@\"\n",
                state_file.display(),
                state_file.display(),
            ),
        );

        let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let test_path = format!("{}:{orig_path}", bin.display());

        // Case 1: `$K` actually belongs to a live holder, while first `readlink` saw a dead PID.
        // The flock editor must NOT unlink `$K` and must fail with busy.
        std::os::unix::fs::symlink(format!("{live_pid}@{host}"), &link).unwrap();
        let env = vec![
            ("PATH", test_path.as_str()),
            ("THURM_PAIR_LOCK_WAIT", "2"),
        ];
        let err = authorize(&Local(home.clone(), env.clone()), &key("raced"))
            .unwrap_err()
            .to_string();
        assert!(state_file.exists(), "shim readlink must have executed");
        assert!(err.contains("being changed by another Thurm"), "{err}");
        assert_eq!(
            std::fs::read_link(&link).unwrap().to_string_lossy(),
            format!("{live_pid}@{host}"),
            "live holder's lock must never be deleted when target changed before reclaim"
        );
        std::fs::remove_file(&link).unwrap();

        // Case 2: Non-numeric PID target must not be blindly reclaimed.
        let _ = std::fs::remove_file(bin.join("readlink"));
        std::os::unix::fs::symlink(format!("notapid@{host}"), &link).unwrap();
        let err = authorize(&Local(home.clone(), env.clone()), &key("badpid"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("being changed by another Thurm"), "{err}");
        assert_eq!(
            std::fs::read_link(&link).unwrap().to_string_lossy(),
            format!("notapid@{host}"),
            "corrupted non-numeric lock target must not be deleted"
        );
        std::fs::remove_file(&link).unwrap();

        // Case 3: Genuine stale lock (`<dead_pid>@<host>` unchanged across both reads) IS reclaimed.
        std::os::unix::fs::symlink(format!("{dead_pid}@{host}"), &link).unwrap();
        authorize(&Local(home.clone(), env), &key("reclaimed")).unwrap();
        assert!(
            devices(&Local(home.clone(), vec![]))
                .unwrap()
                .contains(&"reclaimed".to_owned())
        );
        assert!(link.symlink_metadata().is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scripts_are_safe_to_quote() {
        crate::ssh::quote(EDIT).unwrap();
        crate::ssh::quote(LIST).unwrap();
        assert!(EDIT.contains(crate::ssh::PRELUDE));
        assert!(LIST.contains(crate::ssh::PRELUDE));
    }

    #[test]
    fn authorize_revoke_and_list_keep_other_lines() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("thurm-pairhome-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let local = Local(home.clone(), vec![]);
        let file = home.join(".ssh/authorized_keys");
        let key = DeviceKey::parse(KEY).unwrap();

        // No file yet: revoking is a no-op, listing finds nothing, authorizing creates it.
        revoke(&local, "iPhone").unwrap();
        assert!(!file.exists());
        assert!(devices(&local).unwrap().is_empty());
        authorize(&local, &key).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), key.line() + "\n");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(&home.join(".ssh")), 0o700);

        // Other lines (no trailing newline, odd characters) stay as they are; a distinct key
        // under another device name is preserved.
        let other_key = "ecdsa-sha2-nistp256 AAAAotherKeyBlobForDistinctPhone";
        let old = format!("{KEY_OPTIONS} {other_key} thurm-ios:iPhone-old");
        let other = format!(
            "command=\"echo \\\"hi\\\" %s\",no-pty ssh-ed25519 AAAA  me@laptop\n  # a comment\n\n{old}"
        );
        std::fs::write(&file, &other).unwrap();
        authorize(&local, &key).unwrap();
        authorize(&local, &key).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text, format!("{other}\n{}\n", key.line()));
        assert_eq!(devices(&local).unwrap(), ["iPhone-old", "iPhone"]);

        // Re-authorizing the SAME key under a new device name replaces the old line so revoking
        // the new name does not leave the same key authorized under its previous name.
        let renamed = DeviceKey {
            key: key.key.clone(),
            device: "iPhone-7f3a".into(),
        };
        authorize(&local, &renamed).unwrap();
        assert_eq!(devices(&local).unwrap(), ["iPhone-old", "iPhone-7f3a"]);
        authorize(&local, &key).unwrap();
        assert_eq!(devices(&local).unwrap(), ["iPhone-old", "iPhone"]);

        // Another device of a similar name is not this one.
        revoke(&local, "iPhone").unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("{other}\n")
        );
        revoke(&local, "iPhone-old").unwrap();
        assert!(devices(&local).unwrap().is_empty());

        // Only lines Thurm wrote are the device's: anything that merely ends in
        // ` thurm-ios:iPhone` survives re-pairing and revoking, and isn't listed.
        let lookalikes = format!(
            "# retired: thurm-ios:iPhone\n\
             ssh-ed25519 AAAAC3Nz admin thurm-ios:iPhone\n\
             ssh-ed25519 AAAAC3Nz thurm-ios:iPhone\n\
             {KEY_OPTIONS} {} extra thurm-ios:iPhone\n\
             no-pty {} thurm-ios:iPhone\n",
            key.key, key.key
        );
        std::fs::write(&file, &lookalikes).unwrap();
        assert!(devices(&local).unwrap().is_empty());
        authorize(&local, &key).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("{lookalikes}{}\n", key.line())
        );
        assert_eq!(devices(&local).unwrap(), ["iPhone"]);
        revoke(&local, "iPhone").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), lookalikes);
        let inode = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&file).unwrap());
        revoke(&local, "iPhone").unwrap();
        assert_eq!(
            std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&file).unwrap()),
            inode,
            "nothing of the device's left: the file is not rewritten"
        );
        assert!(
            std::fs::read_dir(home.join(".ssh")).unwrap().all(|e| {
                let name = e.unwrap().file_name().to_string_lossy().into_owned();
                // flock's lock file stays; it locks nothing once its holder is gone.
                !name.contains(".thurm-") || name == ".authorized_keys.thurm-lock"
            }),
            "no temporary file or link lock left"
        );

        // A last line without a newline keeps it that way: revoking another device in the
        // middle, and revoking one that isn't there (the file isn't even replaced).
        use std::os::unix::fs::MetadataExt;
        let last = "ssh-ed25519 AAAA one\nssh-rsa BBBB two";
        std::fs::write(
            &file,
            format!(
                "ssh-ed25519 AAAA one\n{KEY_OPTIONS} {} thurm-ios:iPad\nssh-rsa BBBB two",
                key.key
            ),
        )
        .unwrap();
        revoke(&local, "iPad").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), last);
        let inode = std::fs::metadata(&file).unwrap().ino();
        revoke(&local, "nowhere").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), last);
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), inode);

        // An unreadable file is an error, not "no devices": its keys may still let phones in.
        std::fs::write(&file, key.line() + "\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            let err = devices(&local).unwrap_err();
            assert!(err.to_string().contains("not readable"), "{err}");
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Managed elsewhere: a link, or a read-only file.
        std::fs::remove_file(&file).unwrap();
        let managed = home.join("managed_keys");
        std::fs::write(&managed, "ssh-ed25519 AAAA nix\n").unwrap();
        std::os::unix::fs::symlink(&managed, &file).unwrap();
        assert!(matches!(
            authorize(&local, &key),
            Err(PairingError::NotWritable { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(&managed).unwrap(),
            "ssh-ed25519 AAAA nix\n"
        );
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, "ssh-ed25519 AAAA x\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
        // root writes read-only files.
        if unsafe { libc::geteuid() } != 0 {
            let err = authorize(&local, &key).unwrap_err();
            assert_eq!(err.to_string(), "authorized_keys is not writable");
            assert_eq!(
                std::fs::read_to_string(&file).unwrap(),
                "ssh-ed25519 AAAA x\n"
            );
        }

        assert!(matches!(
            revoke(&local, "a b"),
            Err(PairingError::Invalid(_))
        ));
        assert!(matches!(
            revoke(&local, "a'b"),
            Err(PairingError::Invalid(_))
        ));

        // Names from older app builds (the phone's own name, spaces as dashes) pair, are
        // listed by `devices()`, and revoke.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(DeviceKey::parse(&KEY.replace("iPhone", "iPhone+work")).is_ok());
        assert!(DeviceKey::parse(&KEY.replace("iPhone", "Nikola’s-iPhone")).is_ok());
        assert!(DeviceKey::parse(&KEY.replace("iPhone", "Nikola's-iPhone")).is_err());
        let legacy_line = format!("{KEY_OPTIONS} {} thurm-ios:iPhone+work\n", key.key);
        let keep_line = "ssh-ed25519 AAAA keep@laptop\n";
        std::fs::write(&file, format!("{keep_line}{legacy_line}")).unwrap();
        assert_eq!(devices(&local).unwrap(), ["iPhone+work"]);
        revoke(&local, "iPhone+work").unwrap();
        assert!(devices(&local).unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), keep_line);

        // `authorize_with_status` reports `true` only when a *different* key under the same name
        // is replaced (not on initial add, re-add of the same key, or renaming the same key).
        let mut blob2 = base64::engine::general_purpose::STANDARD
            .decode(KEY.split(' ').nth(1).unwrap())
            .unwrap();
        blob2[103] ^= 0x02;
        let other_same_name = DeviceKey::parse(&format!(
            "ecdsa-sha2-nistp256 {} thurm-ios:iPhone",
            base64::engine::general_purpose::STANDARD.encode(&blob2)
        ))
        .unwrap();
        assert!(!authorize_with_status(&local, &key).unwrap());
        assert!(!authorize_with_status(&local, &key).unwrap());
        let renamed_same = DeviceKey {
            key: key.key.clone(),
            device: "iPhone-new".into(),
        };
        assert!(!authorize_with_status(&local, &renamed_same).unwrap());
        assert!(!authorize_with_status(&local, &key).unwrap());
        assert!(authorize_with_status(&local, &other_same_name).unwrap());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn revoking_one_key_keeps_the_devices_other_key() {
        let home = std::env::temp_dir().join(format!("thurm-pair-one-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let local = Local(home.clone(), vec![]);
        let file = home.join(".ssh/authorized_keys");
        let key = DeviceKey::parse(KEY).unwrap();
        let mut blob = base64::engine::general_purpose::STANDARD
            .decode(KEY.split(' ').nth(1).unwrap())
            .unwrap();
        blob[103] ^= 0x05;
        let other = DeviceKey {
            key: format!(
                "ecdsa-sha2-nistp256 {}",
                base64::engine::general_purpose::STANDARD.encode(&blob)
            ),
            device: key.device.clone(),
        };
        std::fs::write(&file, format!("{}\n{}\n", key.line(), other.line())).unwrap();
        revoke_key(&local, &key).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), other.line() + "\n");
        revoke_key(&local, &key).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), other.line() + "\n");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn authorize_with_push_cleanup_fails_closed_records_first_and_retries() {
        use std::sync::atomic::AtomicBool;

        let home = std::env::temp_dir().join(format!("thurm-pair-cleanup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let local = Local(home.clone(), vec![]);
        let pending = PendingPushRevokes::new(home.join("pending.json"));
        let file = home.join(".ssh/authorized_keys");

        let k1 = DeviceKey::parse(KEY).unwrap();
        let mut blob2 = base64::engine::general_purpose::STANDARD
            .decode(KEY.split(' ').nth(1).unwrap())
            .unwrap();
        blob2[103] ^= 0x05;
        let k2 = DeviceKey::parse(&format!(
            "ecdsa-sha2-nistp256 {} thurm-ios:iPhone",
            base64::engine::general_purpose::STANDARD.encode(&blob2)
        ))
        .unwrap();

        #[derive(Clone, Default)]
        struct FakeDaemon {
            revoked: Arc<Mutex<Vec<String>>>,
            fail: Arc<AtomicBool>,
            /// What `pending` held when `RevokePhone` came: it is recorded before the edit.
            pending_seen: Arc<Mutex<Vec<bool>>>,
            probe: Option<(PendingPushRevokes, String)>,
        }
        impl PushCleanupClient for FakeDaemon {
            fn revoke_phone(&self, device: &str) -> Result<(), String> {
                if let Some((p, host)) = &self.probe {
                    self.pending_seen
                        .lock()
                        .push(p.contains(host, device).unwrap());
                }
                if self.fail.load(Ordering::SeqCst) {
                    return Err("the daemon went away".into());
                }
                self.revoked.lock().push(device.to_owned());
                Ok(())
            }
        }
        let host = "remote:devbox";
        let no_daemon = || -> Result<FakeDaemon, String> { panic!("no daemon needed") };

        // A new name needs no daemon.
        assert!(
            !authorize_with_push_cleanup(
                &local,
                &k1,
                "devbox",
                &pending,
                host,
                OnConflict::Replace,
                no_daemon
            )
            .unwrap()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), k1.line() + "\n");

        // Without consent the other key stays, and the daemon is not even asked.
        let refused = authorize_with_push_cleanup(
            &local,
            &k2,
            "devbox",
            &pending,
            host,
            OnConflict::Refuse,
            no_daemon,
        );
        assert!(
            matches!(refused, Err(PairingError::WouldReplace)),
            "{refused:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), k1.line() + "\n");
        assert!(!pending.contains(host, &k2.device).unwrap());

        // Replacing it with the daemon out of reach changes nothing.
        let err = authorize_with_push_cleanup(
            &local,
            &k2,
            "devbox",
            &pending,
            host,
            OnConflict::Replace,
            || Err::<FakeDaemon, _>("unreachable".into()),
        )
        .unwrap_err();
        assert!(matches!(err, PairingError::PushCleanup(_)), "{err:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), k1.line() + "\n");
        assert!(!pending.contains(host, "iPhone").unwrap());

        // The key changes, the revoke fails: the cleanup stays recorded (it was before the edit).
        let fake = FakeDaemon {
            probe: Some((pending.clone(), host.to_owned())),
            ..Default::default()
        };
        fake.fail.store(true, Ordering::SeqCst);
        let err = authorize_with_push_cleanup(
            &local,
            &k2,
            "devbox",
            &pending,
            host,
            OnConflict::Replace,
            || Ok(fake.clone()),
        )
        .unwrap_err();
        assert!(matches!(err, PairingError::PushCleanup(_)), "{err:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), k2.line() + "\n");
        assert_eq!(*fake.pending_seen.lock(), [true]);
        assert!(pending.contains(host, "iPhone").unwrap());

        // The same key again (nothing left to replace) finishes the cleanup.
        fake.fail.store(false, Ordering::SeqCst);
        assert!(
            authorize_with_push_cleanup(
                &local,
                &k2,
                "devbox",
                &pending,
                host,
                OnConflict::Replace,
                || Ok(fake.clone())
            )
            .unwrap()
        );
        assert_eq!(*fake.revoked.lock(), ["iPhone"]);
        assert!(!pending.contains(host, "iPhone").unwrap());

        // Done: adding it once more needs no daemon.
        assert!(
            !authorize_with_push_cleanup(
                &local,
                &k2,
                "devbox",
                &pending,
                host,
                OnConflict::Replace,
                no_daemon
            )
            .unwrap()
        );

        // A replacement whose edit commits but whose reply is lost (an ssh error here) is
        // still cleaned up by the next attempt.
        let lossy = Local(home.clone(), vec![]);
        pending.insert(host, "iPhone").unwrap();
        assert!(
            authorize_with_push_cleanup(
                &lossy,
                &k2,
                "devbox",
                &pending,
                host,
                OnConflict::Replace,
                || Ok(fake.clone())
            )
            .unwrap()
        );
        assert_eq!(*fake.revoked.lock(), ["iPhone", "iPhone"]);

        // An earlier replacement's cleanup that still fails doesn't fail this add (nothing was
        // replaced by it): it says so, and stays pending for the next one.
        pending.insert(host, "iPhone").unwrap();
        let away = authorize_with_push_cleanup(
            &local,
            &k2,
            "devbox",
            &pending,
            host,
            OnConflict::Replace,
            || Err::<FakeDaemon, _>("unreachable".into()),
        )
        .unwrap_err();
        assert!(matches!(away, PairingError::CleanupPending(_)), "{away:?}");
        assert!(away.to_string().starts_with("added iPhone's key"), "{away}");
        assert!(pending.contains(host, "iPhone").unwrap());
        pending.remove(host, "iPhone").unwrap();

        // A record that can't be read stops the next replacement before any key changes, and
        // is left as it is (its other entries are not lost).
        let journal = home.join("pending.json");
        pending.insert(host, "iPad").unwrap();
        std::fs::write(&journal, b"{not json").unwrap();
        let err = authorize_with_push_cleanup(
            &local,
            &k1,
            "devbox",
            &pending,
            host,
            OnConflict::Replace,
            || Ok(fake.clone()),
        )
        .unwrap_err();
        assert!(matches!(err, PairingError::PushCleanup(_)), "{err:?}");
        assert!(pending.insert(host, "iPhone").is_err());
        assert!(pending.remove(host, "iPad").is_err());
        assert_eq!(std::fs::read(&journal).unwrap(), b"{not json");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), k2.line() + "\n");

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn replacements_of_one_phone_on_one_host_run_one_at_a_time() {
        use std::sync::atomic::AtomicUsize;
        let inside = Arc::new(AtomicUsize::new(0));
        let overlapped = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|i| {
                let (inside, overlapped) = (inside.clone(), overlapped.clone());
                std::thread::spawn(move || {
                    // Same host and phone: serialized. Another phone: not held up.
                    let _t = Transaction::begin("remote:tx-test", "iPhone");
                    let _other = Transaction::begin("remote:tx-test", &format!("iPad{i}"));
                    if inside.fetch_add(1, Ordering::SeqCst) != 0 {
                        overlapped.fetch_add(1, Ordering::SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                    inside.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(overlapped.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn journal_host_key_for_wireguard_is_stable_across_ephemeral_bridges() {
        let (peer_a, _peer_b) = thurm_wg::testing::make_peer_pair(1280);
        let peer_a = Arc::new(peer_a);
        let pub_b = peer_a.config().peer.public_key.to_base64();
        let raw_ssh = Ssh::new("me@10.66.66.1").unwrap();

        let (bridged_1, bridge_1) =
            crate::wireguard::ssh_over_wireguard(&raw_ssh, Arc::clone(&peer_a)).unwrap();
        let (bridged_2, bridge_2) =
            crate::wireguard::ssh_over_wireguard(&raw_ssh, Arc::clone(&peer_a)).unwrap();
        assert_ne!(bridge_1.local_port(), bridge_2.local_port());

        // Bridged Ssh differs in ephemeral Port, while unbridged + WireGuard identity stays identical.
        let k_bridged_1 = journal_host_key("homelab", &bridged_1).unwrap();
        let k_bridged_2 = journal_host_key("homelab", &bridged_2).unwrap();
        assert_ne!(k_bridged_1, k_bridged_2);

        let k_wg_1 = journal_host_key_for_wireguard("homelab", &raw_ssh, "home", &pub_b).unwrap();
        let k_wg_2 = journal_host_key_for_wireguard("homelab", &raw_ssh, "home", &pub_b).unwrap();
        assert_eq!(k_wg_1, k_wg_2);
        assert!(k_wg_1.contains(&pub_b));
        assert!(!k_wg_1.contains("127.0.0.1"));

        drop(bridge_1);
        drop(bridge_2);
    }

    #[test]
    fn host_entry_rejects_direct_mode_hosts() {
        let remote = RemoteConfig {
            name: "directbox".into(),
            host: "me@directbox".into(),
            mode: thurm_config::RemoteMode::Direct,
            forward_links: false,
            ..Default::default()
        };
        let ssh = Ssh::new("me@directbox").unwrap();
        let entry = host_entry(&remote, &ssh);
        assert!(entry.host_keys.is_empty());
        assert!(
            entry
                .error
                .as_deref()
                .is_some_and(|e| e.contains("direct")),
            "{entry:?}"
        );
    }

    #[test]
    fn pairing_payload_roundtrips_with_and_without_sync_fields() {
        let legacy_json =
            r#"{"v":1,"name":"studio","host":"studio.ts.net","user":"me","host_keys":[]}"#;
        let legacy: PairingPayload = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.port, 22);
        assert_eq!(legacy.iroh, None);
        assert_eq!(legacy.sync_key, None);
        assert_eq!(legacy.daemon_id, None);
        assert_eq!(legacy.pair, None);
        assert!(serde_json::to_value(&legacy).unwrap().get("pair").is_none());
        let legacy_link = legacy.to_link().unwrap();
        assert_eq!(PairingPayload::from_link(&legacy_link).unwrap(), legacy);

        let valid_id_a = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        let valid_id_b = "1b4b2c3d4e5f60718293a4b5c6d7e8f90123456789abcdef0123456789abcdef";

        let modern = PairingPayload {
            v: 1,
            name: "studio".into(),
            host: "studio.ts.net".into(),
            port: 2222,
            user: "me".into(),
            host_keys: vec!["SHA256:abc".into()],
            tailnet: Some(PairingTailnet {
                url: "wss://studio.ts.net/v1/connect".into(),
            }),
            tailnet_plain: vec!["ws://100.64.0.1:7297/v1/connect".into()],
            iroh: Some(PairingIroh::new(valid_id_a, Some("https://relay.example.com")).unwrap()),
            relay: Some("https://relay.example.com".into()),
            code: Some("pair-1".into()),
            remotes: vec![PairingRemote {
                name: "devbox".into(),
                host: "devbox.ts.net".into(),
                port: 22,
                user: "alice".into(),
                host_keys: vec![],
                socket: None,
                tailnet: Some(PairingTailnet {
                    url: "wss://devbox.ts.net/v1/connect".into(),
                }),
                tailnet_plain: vec![],
                iroh: Some(PairingIroh::new(valid_id_b, None).unwrap()),
                daemon_id: Some("did-devbox".into()),
            }],
            sync_key: Some("BTestSec1PubKey==".into()),
            daemon_id: Some("did-studio".into()),
            pair: Some(thurm_iroh::pair::PairTicket {
                endpoint_id: valid_id_a.parse().unwrap(),
                relay_url: Some("https://relay.example.com/".into()),
                secret: thurm_iroh::pair::PairSecret::generate().unwrap(),
            }),
        };
        let link = modern.to_link().unwrap();
        assert_eq!(PairingPayload::from_link(&link).unwrap(), modern);

        // The short code says only where to pair, whatever else the host offers.
        let pair = modern.pair.clone().unwrap();
        let short = ShortCode::new("studio", pair.clone()).to_link().unwrap();
        assert!(short.starts_with(ShortCode::COMPACT_PREFIX), "{short}");
        assert!(short.len() < 160, "{}", short.len());

        let mut insecure = modern;
        insecure.pair.as_mut().unwrap().relay_url = Some("http://relay.example.com".into());
        assert!(insecure.to_link().is_err());
    }

    #[test]
    fn compact_short_code_vectors_and_v2_fallback() {
        // Shared with Swift tests in thurm-ios ThurmTests/PairingFlowTests.swift.
        let ep_id = "030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122"
            .parse()
            .unwrap();
        let secret = thurm_iroh::pair::PairSecret::decode("oKGio6SlpqeoqaqrrK2urw").unwrap();
        let ticket = |relay: Option<&str>| thurm_iroh::pair::PairTicket {
            endpoint_id: ep_id,
            relay_url: relay.map(str::to_owned),
            secret: secret.clone(),
        };

        let cases = [
            (
                "n0 relay",
                "studio",
                Some("https://euw1-1.relay.n0.iroh.link./"),
                "THURM://PAIR/AMBQIBIGA4EASCQLBQGQ4DYQCEJBGFAVCYLRQGI2DMOB2HQ7EAQSFIFBUKR2JJNGU6UKTKVLVSW25LY2MV2XOMJNGEXHEZLMMF4S43RQFZUXE33IFZWGS3TLFZZXI5LENFXQ",
            ),
            (
                "no relay",
                "mac",
                None,
                "THURM://PAIR/AMBQIBIGA4EASCQLBQGQ4DYQCEJBGFAVCYLRQGI2DMOB2HQ7EAQSFIFBUKR2JJNGU6UKTKVLVSW25LYANVQWG",
            ),
            (
                "relay with path",
                "box",
                Some("https://relay.example.com/iroh"),
                "THURM://PAIR/AMBQIBIGA4EASCQLBQGQ4DYQCEJBGFAVCYLRQGI2DMOB2HQ7EAQSFIFBUKR2JJNGU6UKTKVLVSW25LYWOJSWYYLZFZSXQYLNOBWGKLTDN5WS62LSN5UGE33Y",
            ),
            (
                "relay with path and trailing slash",
                "box",
                Some("https://relay.example.com/iroh/"),
                "THURM://PAIR/AMBQIBIGA4EASCQLBQGQ4DYQCEJBGFAVCYLRQGI2DMOB2HQ7EAQSFIFBUKR2JJNGU6UKTKVLVSW25LYXOJSWYYLZFZSXQYLNOBWGKLTDN5WS62LSN5UC6YTPPA",
            ),
            (
                "non-ASCII name",
                "café",
                Some("https://relay.example.com/"),
                "THURM://PAIR/AMBQIBIGA4EASCQLBQGQ4DYQCEJBGFAVCYLRQGI2DMOB2HQ7EAQSFIFBUKR2JJNGU6UKTKVLVSW25LYROJSWYYLZFZSXQYLNOBWGKLTDN5WWGYLGYOUQ",
            ),
        ];
        for (label, name, relay, expected) in cases {
            let link = ShortCode::new(name, ticket(relay)).to_link().unwrap();
            assert_eq!(link, expected, "{label}");
        }

        // Exactly 255 bytes after stripping "https://" fits in one length byte (compact v3).
        let base = "https://relay.example.com/";
        let max_relay = format!("{base}{}", "a".repeat(255 - (base.len() - "https://".len())));
        let compact = ShortCode::new("box", ticket(Some(&max_relay)))
            .to_link()
            .unwrap();
        assert!(compact.starts_with(ShortCode::COMPACT_PREFIX));

        // 256 bytes after stripping "https://" falls back to the v2 JSON code.
        let long_relay = format!("{base}{}", "a".repeat(256 - (base.len() - "https://".len())));
        let long_ticket = ticket(Some(&long_relay));
        let fallback = ShortCode::new("box", long_ticket.clone()).to_link().unwrap();
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(fallback.strip_prefix(PairingPayload::URL_PREFIX).unwrap())
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&json).unwrap(),
            serde_json::json!({"v": 2, "name": "box", "pair": long_ticket})
        );

        // Exactly 512 UTF-8 bytes fits in compact v3; 513 bytes falls back to v2.
        let max_name = "🇺🇸".repeat(64);
        assert_eq!(max_name.len(), ShortCode::MAX_COMPACT_NAME_BYTES);
        assert!(
            ShortCode::new(&max_name, ticket(None))
                .to_link()
                .unwrap()
                .starts_with(ShortCode::COMPACT_PREFIX)
        );
        let over_name = format!("{max_name}a");
        assert!(
            ShortCode::new(&over_name, ticket(None))
                .to_link()
                .unwrap()
                .starts_with(PairingPayload::URL_PREFIX)
        );

        // Empty or whitespace-only names fall back to v2 and preserve the original name.
        for empty in ["", "   "] {
            let empty_ticket = ticket(None);
            let link = ShortCode::new(empty, empty_ticket.clone())
                .to_link()
                .unwrap();
            let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(link.strip_prefix(PairingPayload::URL_PREFIX).unwrap())
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&json).unwrap(),
                serde_json::json!({"v": 2, "name": empty, "pair": empty_ticket})
            );
        }
    }

    #[test]
    fn pairing_iroh_validation_and_host_entry_serialization() {
        let valid_id = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";

        // Rejects invalid endpoint_ids and relay URLs.
        assert!(PairingIroh::new("not-hex", None).is_err());
        assert!(PairingIroh::new(&valid_id.to_ascii_uppercase(), None).is_err());
        assert!(PairingIroh::new(&"0".repeat(64), None).is_err());
        assert!(PairingIroh::new(&format!("{valid_id}\u{202e}"), None).is_err());
        assert!(PairingIroh::new(valid_id, Some("http://insecure.example.com")).is_err());
        assert!(PairingIroh::new(valid_id, Some("https://user@relay.example.com")).is_err());
        assert!(PairingIroh::new(valid_id, Some("https://relay.example.com?q=1")).is_err());

        // Blank relay URL normalizes to None.
        let normalized = PairingIroh::new(&format!("  {valid_id}  "), Some("   ")).unwrap();
        assert_eq!(normalized.endpoint_id, valid_id);
        assert_eq!(normalized.relay_url, None);

        // Rejects malformed iroh payloads in from_link / to_link.
        let bad_payload = PairingPayload {
            v: 1,
            name: "studio".into(),
            host: String::new(),
            port: 22,
            user: "me".into(),
            host_keys: vec![],
            tailnet: None,
            tailnet_plain: vec![],
            iroh: Some(PairingIroh {
                endpoint_id: "BAD".into(),
                relay_url: None,
            }),
            relay: None,
            code: None,
            remotes: vec![],
            sync_key: None,
            daemon_id: None,
            pair: None,
        };
        assert!(bad_payload.to_link().is_err());
        let raw_bad = serde_json::to_vec(&bad_payload).unwrap();
        let bad_link = format!(
            "{}{}",
            PairingPayload::URL_PREFIX,
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw_bad)
        );
        assert!(PairingPayload::from_link(&bad_link).is_err());

        // PairingIroh::from_status requires running == true and valid endpoint_id.
        let stopped = thurm_proto::IrohStatus {
            enabled: true,
            running: false,
            endpoint_id: Some(valid_id.into()),
            ..Default::default()
        };
        assert_eq!(PairingIroh::from_status(&stopped), None);
        let running = thurm_proto::IrohStatus {
            enabled: true,
            running: true,
            endpoint_id: Some(valid_id.into()),
            relay_url: Some("https://relay.example.com".into()),
            ..Default::default()
        };
        assert_eq!(
            PairingIroh::from_status(&running),
            Some(PairingIroh {
                endpoint_id: valid_id.into(),
                relay_url: Some("https://relay.example.com".into()),
            })
        );

        // HostEntry omits `iroh` when None and serializes it when Some.
        let without = HostEntry {
            name: "box".into(),
            ..Default::default()
        };
        let without_json = serde_json::to_value(&without).unwrap();
        assert!(without_json.get("iroh").is_none());

        let with = HostEntry {
            name: "box".into(),
            iroh: Some(PairingIroh::new(valid_id, Some("https://relay.example.com")).unwrap()),
            ..Default::default()
        };
        let with_json = serde_json::to_value(&with).unwrap();
        assert_eq!(with_json["iroh"]["endpoint_id"], valid_id);
        assert_eq!(with_json["iroh"]["relay_url"], "https://relay.example.com");
    }

    #[test]
    fn query_and_authorize_iroh_over_daemon_socket_tolerate_old_daemons() {
        use std::os::unix::net::UnixListener;
        use thurm_proto::{Envelope, PROTOCOL_VERSION, ServerMessage, codec};

        let valid_id = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        let phone_id = "1b4b2c3d4e5f60718293a4b5c6d7e8f90123456789abcdef0123456789abcdef";

        let dir = std::env::temp_dir().join(format!("thurm-pair-iroh-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("daemon.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = std::thread::spawn(move || {
            for round in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
                    let result = match env.request {
                        Request::Hello { .. } => Ok(Response::Hello {
                            version: PROTOCOL_VERSION,
                            daemon_pid: std::process::id(),
                            restored: false,
                            build: "test".into(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|s| (*s).to_owned())
                                .collect(),
                        }),
                        Request::IrohStatus if round == 0 => Ok(Response::IrohStatus(
                            thurm_proto::IrohStatus {
                                enabled: true,
                                running: true,
                                endpoint_id: Some(valid_id.into()),
                                relay_url: Some("https://relay.example.com".into()),
                                paired_peers: vec![],
                                error: None,
                            },
                        )),
                        // Round 1 simulates an older daemon that rejects unknown IrohStatus.
                        Request::IrohStatus => Err("this daemon does not know the request".into()),
                        Request::IrohAuthorizePeer { name, endpoint_id } => {
                            assert_eq!(name, "iPhone-7f3a");
                            assert_eq!(endpoint_id, phone_id);
                            Ok(Response::IrohStatus(thurm_proto::IrohStatus {
                                enabled: true,
                                running: true,
                                endpoint_id: Some(valid_id.into()),
                                relay_url: None,
                                paired_peers: vec![thurm_proto::IrohPeerInfo {
                                    name: Some(name),
                                    endpoint_id,
                                    source: "paired".into(),
                                }],
                                error: None,
                            }))
                        }
                        other => Err(format!("unexpected request: {other:?}")),
                    };
                    if codec::write_message(
                        &mut stream,
                        &ServerMessage::Response { id: env.id, result },
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            }
        });

        // Round 0: running daemon returns PairingIroh.
        assert_eq!(
            query_iroh_on_socket(&sock),
            Some(PairingIroh {
                endpoint_id: valid_id.into(),
                relay_url: Some("https://relay.example.com".into()),
            })
        );

        // Round 1: older daemon error degrades gracefully to None.
        assert_eq!(query_iroh_on_socket(&sock), None);

        // Invalid inputs fail closed before opening any socket.
        assert!(authorize_iroh_peer_on_socket(&sock, "bad'name", phone_id, None).is_err());
        assert!(authorize_iroh_peer_on_socket(&sock, "iPhone-7f3a", "not-hex", None).is_err());

        // Round 2: valid authorize_iroh_peer_on_socket succeeds.
        let status = authorize_iroh_peer_on_socket(&sock, "iPhone-7f3a", phone_id, None).unwrap();
        assert_eq!(status.paired_peers.len(), 1);
        assert_eq!(status.paired_peers[0].endpoint_id, phone_id);

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_iroh_endpoint_fails_closed_before_mutating_wrong_daemon() {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use thurm_proto::{Envelope, PROTOCOL_VERSION, ServerMessage, codec};

        let expected_id = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        let wrong_id = "2222222222222222222222222222222222222222222222222222222222222222";
        let phone_id = "1b4b2c3d4e5f60718293a4b5c6d7e8f90123456789abcdef0123456789abcdef";

        let dir = std::env::temp_dir().join(format!("thurm-pair-iroh-verify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("daemon.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let authorize_calls = Arc::new(AtomicUsize::new(0));
        let revoke_calls = Arc::new(AtomicUsize::new(0));
        let auth_c = Arc::clone(&authorize_calls);
        let rev_c = Arc::clone(&revoke_calls);

        let server = std::thread::spawn(move || {
            for round in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
                    let result = match env.request {
                        Request::Hello { .. } => Ok(Response::Hello {
                            version: PROTOCOL_VERSION,
                            daemon_pid: std::process::id(),
                            restored: false,
                            build: "test".into(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|s| (*s).to_owned())
                                .collect(),
                        }),
                        Request::DaemonId => {
                            let reported = if round == 5 { "daemon-wrong" } else { "daemon-ok" };
                            Ok(Response::Text(reported.into()))
                        }
                        Request::IrohStatus => {
                            let reported = match round {
                                0 | 3 => Some(wrong_id.to_owned()),
                                1 => None,
                                _ => Some(expected_id.to_owned()),
                            };
                            Ok(Response::IrohStatus(thurm_proto::IrohStatus {
                                enabled: true,
                                running: reported.is_some(),
                                endpoint_id: reported,
                                relay_url: None,
                                paired_peers: vec![],
                                error: None,
                            }))
                        }
                        Request::IrohAuthorizePeer { name, endpoint_id } => {
                            auth_c.fetch_add(1, Ordering::SeqCst);
                            Ok(Response::IrohStatus(thurm_proto::IrohStatus {
                                enabled: true,
                                running: true,
                                endpoint_id: Some(expected_id.into()),
                                relay_url: None,
                                paired_peers: vec![thurm_proto::IrohPeerInfo {
                                    name: Some(name),
                                    endpoint_id,
                                    source: "paired".into(),
                                }],
                                error: None,
                            }))
                        }
                        Request::RevokePhone { .. } => {
                            rev_c.fetch_add(1, Ordering::SeqCst);
                            Ok(Response::Ok)
                        }
                        other => Err(format!("unexpected request: {other:?}")),
                    };
                    if codec::write_message(
                        &mut stream,
                        &ServerMessage::Response { id: env.id, result },
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            }
        });

        // Round 0: mismatched daemon endpoint_id -> fails closed without calling IrohAuthorizePeer.
        let err = authorize_iroh_peer_on_socket(&sock, "iPhone", phone_id, Some(expected_id))
            .unwrap_err();
        assert!(err.contains("mismatch"), "{err}");
        assert_eq!(authorize_calls.load(Ordering::SeqCst), 0);

        // Round 1: daemon without endpoint_id -> fails closed without calling IrohAuthorizePeer.
        let err = authorize_iroh_peer_on_socket(&sock, "iPhone", phone_id, Some(expected_id))
            .unwrap_err();
        assert!(err.contains("did not report"), "{err}");
        assert_eq!(authorize_calls.load(Ordering::SeqCst), 0);

        // Round 2: matching daemon endpoint_id -> authorizes cleanly.
        let status =
            authorize_iroh_peer_on_socket(&sock, "iPhone", phone_id, Some(expected_id)).unwrap();
        assert_eq!(authorize_calls.load(Ordering::SeqCst), 1);
        assert_eq!(status.paired_peers.len(), 1);

        // Round 3: revoke_phone_checked rejects mismatched endpoint_id (and missing daemon_id)
        // without calling RevokePhone.
        let client3 = cleanup_client(&sock).unwrap();
        let session3 = RemoteDaemonSession::from_client(client3);
        let err = session3
            .revoke_phone_checked("iPhone", None, Some(expected_id))
            .unwrap_err();
        assert!(err.contains("daemon_id is required"), "{err}");
        let err = session3
            .revoke_phone_checked("iPhone", Some("daemon-ok"), Some(expected_id))
            .unwrap_err();
        assert!(err.contains("mismatch"), "{err}");
        assert_eq!(revoke_calls.load(Ordering::SeqCst), 0);
        drop(session3);

        // Round 4: revoke_phone_checked succeeds when both daemon_id and endpoint_id match.
        let client4 = cleanup_client(&sock).unwrap();
        let session4 = RemoteDaemonSession::from_client(client4);
        session4
            .revoke_phone_checked("iPhone", Some("daemon-ok"), Some(expected_id))
            .unwrap();
        assert_eq!(revoke_calls.load(Ordering::SeqCst), 1);
        drop(session4);

        // Round 5: revoke_phone_checked rejects mismatched daemon_id without calling RevokePhone.
        let client5 = cleanup_client(&sock).unwrap();
        let session5 = RemoteDaemonSession::from_client(client5);
        let err = session5
            .revoke_phone_checked("iPhone", Some("daemon-ok"), Some(expected_id))
            .unwrap_err();
        assert!(err.contains("mismatch"), "{err}");
        assert_eq!(revoke_calls.load(Ordering::SeqCst), 1);
        drop(session5);

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fake SSH harness with a pure-Rust `-N -L local:remote` Unix socket forwarder so tests can
    /// exercise `iroh_status_on_remote` and `revoke_phone_on_remote` without external binaries.
    struct FakeSshTunnelHarness {
        ssh: Ssh,
        exec_log: PathBuf,
        stop: Arc<std::sync::atomic::AtomicBool>,
        forwarder: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeSshTunnelHarness {
        fn new(dir: &Path) -> Self {
            use std::os::unix::fs::PermissionsExt;
            use std::os::unix::net::{UnixListener, UnixStream};
            use std::sync::atomic::AtomicBool;

            let exec_log = dir.join("exec.log");
            let tunnel_log = dir.join("tunnels.log");
            let script = dir.join("fake-ssh");
            let body = format!(
                "#!/bin/sh\n\
                 is_g=0; spec=\"\"\n\
                 while [ $# -gt 0 ]; do\n\
                   case \"$1\" in\n\
                     -G) is_g=1; shift ;;\n\
                     -L) spec=\"$2\"; shift 2 ;;\n\
                     *) shift ;;\n\
                   esac\n\
                 done\n\
                 if [ \"$is_g\" = 1 ]; then\n\
                   printf 'hostname fake.example\\nuser me\\nport 22\\n'\n\
                   exit 0\n\
                 fi\n\
                 if [ -n \"$spec\" ]; then\n\
                   printf '%s\\n' \"$spec\" >> \"{}\"\n\
                   sleep 30\n\
                   exit 0\n\
                 fi\n\
                 printf '%s\\n' \"$*\" >> \"{}\"\n\
                 exit 0\n",
                tunnel_log.display(),
                exec_log.display()
            );
            std::fs::write(&script, body).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let cfg = dir.join("ssh_config");
            std::fs::write(&cfg, "").unwrap();
            let ssh = Ssh {
                target: "me@fake.example".into(),
                config: cfg,
                program: script,
                extra: vec![],
                ssh_agent: crate::SshAgentConfig::default(),
            };

            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let log_bg = tunnel_log.clone();
            let forwarder = std::thread::spawn(move || {
                let mut seen = 0usize;
                while !stop_bg.load(Ordering::Acquire) {
                    if let Ok(content) = std::fs::read_to_string(&log_bg) {
                        let lines: Vec<String> = content
                            .lines()
                            .filter(|l| !l.trim().is_empty())
                            .map(str::to_owned)
                            .collect();
                        while seen < lines.len() {
                            let spec = lines[seen].clone();
                            seen += 1;
                            if let Some((local_s, remote_s)) = spec.split_once(':') {
                                let local_path = PathBuf::from(local_s);
                                let remote_path = PathBuf::from(remote_s);
                                let stop_l = Arc::clone(&stop_bg);
                                std::thread::spawn(move || {
                                    let _ = std::fs::remove_file(&local_path);
                                    let Ok(ln) = UnixListener::bind(&local_path) else {
                                        return;
                                    };
                                    let _ = ln.set_nonblocking(true);
                                    while !stop_l.load(Ordering::Acquire) && local_path.exists() {
                                        match ln.accept() {
                                            Ok((client, _)) => {
                                                let _ = client.set_nonblocking(false);
                                                let remote_p = remote_path.clone();
                                                std::thread::spawn(move || {
                                                    let Ok(server) = UnixStream::connect(&remote_p)
                                                    else {
                                                        // Simulate OpenSSH closing the forwarded
                                                        // channel when nothing listens remotely.
                                                        drop(client);
                                                        return;
                                                    };
                                                    let (Ok(mut c_r), Ok(mut s_w)) =
                                                        (client.try_clone(), server.try_clone())
                                                    else {
                                                        return;
                                                    };
                                                    let mut c_w = client;
                                                    let mut s_r = server;
                                                    let t1 = std::thread::spawn(move || {
                                                        let _ = std::io::copy(&mut c_r, &mut s_w);
                                                        let _ =
                                                            s_w.shutdown(std::net::Shutdown::Write);
                                                    });
                                                    let _ = std::io::copy(&mut s_r, &mut c_w);
                                                    let _ = c_w.shutdown(std::net::Shutdown::Write);
                                                    let _ = t1.join();
                                                });
                                            }
                                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                                std::thread::sleep(Duration::from_millis(10));
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                });
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });

            Self {
                ssh,
                exec_log,
                stop,
                forwarder: Some(forwarder),
            }
        }

        fn exec_log_contents(&self) -> String {
            std::fs::read_to_string(&self.exec_log).unwrap_or_default()
        }
    }

    impl Drop for FakeSshTunnelHarness {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.forwarder.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn iroh_status_on_remote_returns_unavailable_for_stopped_daemon_without_starting() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-pair-nostart-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let harness = FakeSshTunnelHarness::new(&dir);
        let stopped_socket = dir.join("stopped-daemon.sock");

        let started = Instant::now();
        let err = iroh_status_on_remote(
            &harness.ssh,
            "devbox",
            Some(stopped_socket.to_str().unwrap()),
            None,
            None,
        )
        .unwrap_err();
        let elapsed = started.elapsed();

        assert!(
            err.contains("unavailable"),
            "expected unavailable error for stopped daemon, got: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "no-start status query should fail fast, took {elapsed:?}"
        );
        assert!(
            harness.exec_log_contents().is_empty(),
            "iroh_status_on_remote must never invoke start_daemon, saw exec log: {:?}",
            harness.exec_log_contents()
        );

        drop(harness);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queued_revoke_fails_closed_when_only_socket_changes_under_same_ssh_account() {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use thurm_proto::{Envelope, PROTOCOL_VERSION, ServerMessage, codec};

        let dir = std::env::temp_dir().join(format!("tp-sp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let harness = FakeSshTunnelHarness::new(&dir);

        let ep_a = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        let sock_a = dir.join("a.sock");
        let sock_b = dir.join("b.sock");
        let stop = Arc::new(AtomicBool::new(false));
        let revokes_b = Arc::new(AtomicUsize::new(0));

        let spawn_daemon = |sock: PathBuf,
                            did: &'static str,
                            ep: Option<&'static str>,
                            revoke_counter: Arc<AtomicUsize>,
                            stop_flag: Arc<AtomicBool>| {
            let ln = UnixListener::bind(&sock).unwrap();
            ln.set_nonblocking(true).unwrap();
            std::thread::spawn(move || {
                while !stop_flag.load(Ordering::Acquire) {
                    match ln.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream)
                            {
                                let result = match env.request {
                                    Request::Hello { .. } => Ok(Response::Hello {
                                        version: PROTOCOL_VERSION,
                                        daemon_pid: std::process::id(),
                                        restored: false,
                                        build: "test".into(),
                                        capabilities: thurm_proto::CAPABILITIES
                                            .iter()
                                            .map(|s| (*s).to_owned())
                                            .collect(),
                                    }),
                                    Request::DaemonId => Ok(Response::Text(did.into())),
                                    Request::IrohStatus => Ok(Response::IrohStatus(
                                        thurm_proto::IrohStatus {
                                            enabled: ep.is_some(),
                                            running: ep.is_some(),
                                            endpoint_id: ep.map(str::to_owned),
                                            relay_url: None,
                                            paired_peers: vec![],
                                            error: None,
                                        },
                                    )),
                                    Request::RevokePhone { .. } => {
                                        revoke_counter.fetch_add(1, Ordering::SeqCst);
                                        Ok(Response::Ok)
                                    }
                                    other => Err(format!("unexpected request: {other:?}")),
                                };
                                if codec::write_message(
                                    &mut stream,
                                    &ServerMessage::Response { id: env.id, result },
                                )
                                .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let revokes_a = Arc::new(AtomicUsize::new(0));
        // Both daemons intentionally share the same DaemonId (e.g., shared THURM_STATE_DIR with
        // distinct THURM_CONFIG_DIR) and sock_b has Iroh disabled, proving the verified remote
        // socket pin catches socket repointing even when DaemonId matches.
        let t_a = spawn_daemon(
            sock_a.clone(),
            "daemon-shared-state",
            Some(ep_a),
            Arc::clone(&revokes_a),
            Arc::clone(&stop),
        );
        let t_b = spawn_daemon(
            sock_b.clone(),
            "daemon-shared-state",
            None,
            Arc::clone(&revokes_b),
            Arc::clone(&stop),
        );

        // 1. Discover daemon_id + resolved remote_socket on socket A.
        let discovered = iroh_status_on_remote(
            &harness.ssh,
            "box",
            Some(sock_a.to_str().unwrap()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(discovered.daemon_id.as_deref(), Some("daemon-shared-state"));
        assert_eq!(
            discovered.remote_socket.as_deref(),
            Some(sock_a.to_str().unwrap())
        );

        // 2. Retrying queued revocation after changing ONLY `socket` to sock_b (same SSH
        //    destination AND same DaemonId!) MUST fail closed on remote socket mismatch before
        //    calling start_daemon or sending RevokePhone.
        let err = revoke_phone_on_remote(
            &harness.ssh,
            "box",
            Some(sock_b.to_str().unwrap()),
            "iPhone",
            discovered.daemon_id.as_deref(),
            Some(ep_a),
            discovered.remote_socket.as_deref(),
        )
        .unwrap_err();
        assert!(err.contains("remote socket mismatch"), "{err}");
        assert_eq!(revokes_b.load(Ordering::SeqCst), 0);
        assert!(
            harness.exec_log_contents().is_empty(),
            "mismatched socket must fail before start_daemon: {:?}",
            harness.exec_log_contents()
        );

        // 3. Missing expected_remote_socket also fails closed.
        let missing_err = revoke_phone_on_remote(
            &harness.ssh,
            "box",
            Some(sock_a.to_str().unwrap()),
            "iPhone",
            discovered.daemon_id.as_deref(),
            Some(ep_a),
            None,
        )
        .unwrap_err();
        assert!(missing_err.contains("expected_remote_socket"), "{missing_err}");
        assert_eq!(revokes_a.load(Ordering::SeqCst), 0);

        stop.store(true, Ordering::Release);
        t_a.join().unwrap();
        t_b.join().unwrap();
        drop(harness);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revoke_through_ssh_while_iroh_listener_disabled_succeeds_and_removes_peer() {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::AtomicBool;
        use thurm_proto::{Envelope, PROTOCOL_VERSION, ServerMessage, codec};

        let dir = std::env::temp_dir().join(format!("tp-di-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let harness = FakeSshTunnelHarness::new(&dir);

        let server_ep = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        let phone_ep = "1b4b2c3d4e5f60718293a4b5c6d7e8f90123456789abcdef0123456789abcdef";
        let sock = dir.join("d.sock");
        let stop = Arc::new(AtomicBool::new(false));
        let listener_enabled = Arc::new(AtomicBool::new(true));
        let peers = Arc::new(Mutex::new(vec![thurm_proto::IrohPeerInfo {
            name: Some("iPhone".into()),
            endpoint_id: phone_ep.into(),
            source: "paired".into(),
        }]));

        let ln = UnixListener::bind(&sock).unwrap();
        ln.set_nonblocking(true).unwrap();
        let stop_bg = Arc::clone(&stop);
        let enabled_bg = Arc::clone(&listener_enabled);
        let peers_bg = Arc::clone(&peers);
        let daemon = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match ln.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
                            let result = match env.request {
                                Request::Hello { .. } => Ok(Response::Hello {
                                    version: PROTOCOL_VERSION,
                                    daemon_pid: std::process::id(),
                                    restored: false,
                                    build: "test".into(),
                                    capabilities: thurm_proto::CAPABILITIES
                                        .iter()
                                        .map(|s| (*s).to_owned())
                                        .collect(),
                                }),
                                Request::DaemonId => Ok(Response::Text("daemon-stable-1".into())),
                                Request::IrohStatus => {
                                    let on = enabled_bg.load(Ordering::Acquire);
                                    Ok(Response::IrohStatus(thurm_proto::IrohStatus {
                                        enabled: on,
                                        running: on,
                                        endpoint_id: on.then(|| server_ep.to_owned()),
                                        relay_url: None,
                                        paired_peers: peers_bg.lock().clone(),
                                        error: None,
                                    }))
                                }
                                Request::RevokePhone { name } => {
                                    peers_bg
                                        .lock()
                                        .retain(|p| p.name.as_deref() != Some(name.as_str()));
                                    Ok(Response::Ok)
                                }
                                other => Err(format!("unexpected request: {other:?}")),
                            };
                            if codec::write_message(
                                &mut stream,
                                &ServerMessage::Response { id: env.id, result },
                            )
                            .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let sock_str = sock.to_str().unwrap();

        // 1. Listener enabled: discover daemon_id and observe saved peer.
        let before = iroh_status_on_remote(&harness.ssh, "box", Some(sock_str), None, None)
            .unwrap();
        assert_eq!(before.daemon_id.as_deref(), Some("daemon-stable-1"));
        assert_eq!(before.status.endpoint_id.as_deref(), Some(server_ep));
        assert_eq!(before.status.paired_peers.len(), 1);

        // 2. Disable the remote Iroh listener (`IrohStatus.endpoint_id == None`).
        listener_enabled.store(false, Ordering::Release);

        // 3. Status query with verified daemon_id still succeeds and surfaces saved peers.
        let while_off = iroh_status_on_remote(
            &harness.ssh,
            "box",
            Some(sock_str),
            Some("daemon-stable-1"),
            Some(server_ep),
        )
        .unwrap();
        assert!(!while_off.status.running);
        assert_eq!(while_off.status.endpoint_id, None);
        assert_eq!(while_off.status.paired_peers.len(), 1);

        // 4. Revoke through SSH while Iroh listener is disabled succeeds when daemon_id and
        //    remote_socket both match!
        assert_eq!(before.remote_socket.as_deref(), Some(sock_str));
        revoke_phone_on_remote(
            &harness.ssh,
            "box",
            Some(sock_str),
            "iPhone",
            Some("daemon-stable-1"),
            Some(server_ep),
            before.remote_socket.as_deref(),
        )
        .unwrap();

        // 5. Re-enable the listener and confirm the peer is absent.
        listener_enabled.store(true, Ordering::Release);
        let after = iroh_status_on_remote(
            &harness.ssh,
            "box",
            Some(sock_str),
            Some("daemon-stable-1"),
            Some(server_ep),
        )
        .unwrap();
        assert!(after.status.running);
        assert_eq!(after.status.endpoint_id.as_deref(), Some(server_ep));
        assert!(
            after.status.paired_peers.is_empty(),
            "revoked peer must remain absent after re-enabling Iroh listener"
        );

        stop.store(true, Ordering::Release);
        daemon.join().unwrap();
        drop(harness);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_identity_on_remote_succeeds_when_daemon_rejects_iroh_status() {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use thurm_proto::{Envelope, PROTOCOL_VERSION, ServerMessage, codec};

        let dir = std::env::temp_dir().join(format!("tp-od-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let harness = FakeSshTunnelHarness::new(&dir);
        let sock = dir.join("o.sock");
        let stop = Arc::new(AtomicBool::new(false));
        let revokes = Arc::new(AtomicUsize::new(0));

        let ln = UnixListener::bind(&sock).unwrap();
        ln.set_nonblocking(true).unwrap();
        let stop_bg = Arc::clone(&stop);
        let revokes_bg = Arc::clone(&revokes);
        let daemon = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match ln.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
                            let result = match env.request {
                                Request::Hello { .. } => Ok(Response::Hello {
                                    version: PROTOCOL_VERSION,
                                    daemon_pid: std::process::id(),
                                    restored: false,
                                    build: "0.39.0".into(),
                                    capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
                                }),
                                Request::DaemonId => Ok(Response::Text("old-tailnet-daemon".into())),
                                Request::IrohStatus => {
                                    Err("daemon does not know the request".into())
                                }
                                Request::RevokePhone { .. } => {
                                    revokes_bg.fetch_add(1, Ordering::SeqCst);
                                    Ok(Response::Ok)
                                }
                                other => Err(format!("unexpected request: {other:?}")),
                            };
                            if codec::write_message(
                                &mut stream,
                                &ServerMessage::Response { id: env.id, result },
                            )
                            .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let sock_str = sock.to_str().unwrap();
        // IrohStatus fails on this older daemon, but daemon_identity_on_remote succeeds without
        // invoking start_daemon and provides both daemon_id and remote_socket for RevokePhone.
        assert!(iroh_status_on_remote(&harness.ssh, "old", Some(sock_str), None, None).is_err());
        let id_res = daemon_identity_on_remote(&harness.ssh, "old", Some(sock_str)).unwrap();
        assert_eq!(id_res.daemon_id, "old-tailnet-daemon");
        assert_eq!(id_res.remote_socket, sock_str);
        assert!(harness.exec_log_contents().is_empty());

        revoke_phone_on_remote(
            &harness.ssh,
            "old",
            Some(sock_str),
            "iPhone",
            Some(&id_res.daemon_id),
            None,
            Some(&id_res.remote_socket),
        )
        .unwrap();
        assert_eq!(revokes.load(Ordering::SeqCst), 1);

        stop.store(true, Ordering::Release);
        daemon.join().unwrap();
        drop(harness);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revoke_phone_on_remote_preserves_exact_trailing_whitespace_in_socket_pins() {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use thurm_proto::{Envelope, PROTOCOL_VERSION, ServerMessage, codec};

        let dir = std::env::temp_dir().join(format!("tp-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let harness = FakeSshTunnelHarness::new(&dir);
        let sock_plain = dir.join("d.sock");
        let sock_trailing = dir.join("d.sock ");
        let stop = Arc::new(AtomicBool::new(false));
        let revokes_plain = Arc::new(AtomicUsize::new(0));
        let revokes_trailing = Arc::new(AtomicUsize::new(0));

        let spawn_mock = |path: PathBuf, stop: Arc<AtomicBool>, revokes: Arc<AtomicUsize>| {
            let ln = UnixListener::bind(&path).unwrap();
            ln.set_nonblocking(true).unwrap();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match ln.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
                                let result = match env.request {
                                    Request::Hello { .. } => Ok(Response::Hello {
                                        version: PROTOCOL_VERSION,
                                        daemon_pid: std::process::id(),
                                        restored: false,
                                        build: "0.40.0".into(),
                                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
                                    }),
                                    Request::DaemonId => Ok(Response::Text("shared-daemon-id".into())),
                                    Request::RevokePhone { .. } => {
                                        revokes.fetch_add(1, Ordering::SeqCst);
                                        Ok(Response::Ok)
                                    }
                                    other => Err(format!("unexpected request: {other:?}")),
                                };
                                if codec::write_message(
                                    &mut stream,
                                    &ServerMessage::Response { id: env.id, result },
                                )
                                .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let t_plain = spawn_mock(sock_plain.clone(), Arc::clone(&stop), Arc::clone(&revokes_plain));
        let t_trailing = spawn_mock(
            sock_trailing.clone(),
            Arc::clone(&stop),
            Arc::clone(&revokes_trailing),
        );

        let plain_str = sock_plain.to_str().unwrap();
        let trailing_str = sock_trailing.to_str().unwrap();
        assert_eq!(trailing_str, format!("{plain_str} "));

        // Blank socket still fails closed.
        assert!(resolve_remote_socket(&harness.ssh, "box", Some("   \t ")).is_err());

        // Discovery preserves the exact trailing space.
        let id_trailing = daemon_identity_on_remote(&harness.ssh, "box", Some(trailing_str)).unwrap();
        assert_eq!(id_trailing.daemon_id, "shared-daemon-id");
        assert_eq!(id_trailing.remote_socket, trailing_str);

        // Pin for `d.sock ` MUST reject `d.sock` even though both share the same DaemonId!
        let err_plain = revoke_phone_on_remote(
            &harness.ssh,
            "box",
            Some(plain_str),
            "iPhone",
            Some(&id_trailing.daemon_id),
            None,
            Some(&id_trailing.remote_socket),
        )
        .unwrap_err();
        assert!(err_plain.contains("remote socket mismatch"), "{err_plain}");
        assert_eq!(revokes_plain.load(Ordering::SeqCst), 0);
        assert_eq!(revokes_trailing.load(Ordering::SeqCst), 0);

        // Pin for `d.sock` MUST also reject `d.sock `.
        let err_trailing = revoke_phone_on_remote(
            &harness.ssh,
            "box",
            Some(trailing_str),
            "iPhone",
            Some("shared-daemon-id"),
            None,
            Some(plain_str),
        )
        .unwrap_err();
        assert!(err_trailing.contains("remote socket mismatch"), "{err_trailing}");
        assert_eq!(revokes_plain.load(Ordering::SeqCst), 0);
        assert_eq!(revokes_trailing.load(Ordering::SeqCst), 0);

        // Exact match (`d.sock ` == `d.sock `) succeeds on the trailing-space daemon ONLY.
        revoke_phone_on_remote(
            &harness.ssh,
            "box",
            Some(trailing_str),
            "iPhone",
            Some(&id_trailing.daemon_id),
            None,
            Some(&id_trailing.remote_socket),
        )
        .unwrap();
        assert_eq!(revokes_plain.load(Ordering::SeqCst), 0);
        assert_eq!(revokes_trailing.load(Ordering::SeqCst), 1);

        stop.store(true, Ordering::Release);
        t_plain.join().unwrap();
        t_trailing.join().unwrap();
        drop(harness);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
