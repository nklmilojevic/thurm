//! Cryptographically signed, secret-free cross-device host-book store (`<state_dir>/host_book*.json`).
//!
//! Locking discipline:
//! - Never perform disk I/O or subprocess execution (`ssh -G` / `ssh-keygen`) while holding
//!   `Daemon::host_book`, `Daemon::panes`, `Daemon::clients`, or `Daemon::config`.
//! - Writes are coalesced onto `Daemon::save_pool` and serialized under `Daemon::host_book_save_lock`.
//!
//! Filesystem hardening:
//! - Enforces `0o700` state directory and `0o600` file mode.
//! - Opens files strictly with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, verifies `S_ISREG`, UID
//!   ownership, single hard link (`st_nlink == 1`), and strict `0o600` permissions on key material.
//! - Uses `flock(LOCK_EX)` on `.host_book.lock`, `fsync` on temp file and directory, and atomic
//!   `renameat`.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering, compiler_fence};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use p256::ecdsa::signature::{Signer as _, Verifier as _};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use thurm_config::{RemoteConfig, RemoteMode, TailnetTarget};
use thurm_proto::{
    HOST_BOOK_ID_MAX_BYTES, HOST_BOOK_MAX_HOST_KEYS, HOST_BOOK_MAX_RECORDS,
    HOST_BOOK_MAX_TAILNET_URLS, HostBookPatch, HostBookWriterInfo, SignedHostBook,
    SyncedHostRecord, TrustedWriter, canonical_host_book_bytes, canonical_host_book_patch_bytes,
    normalize_record, validate_host_book_patch, validate_signed_host_book,
    validate_synced_host_record,
    validate_trusted_writer,
};

const KEY_FILE: &str = "host_book_key.json";
const BOOK_FILE: &str = "host_book.json";
const WRITERS_FILE: &str = "host_book_writers.json";
const LOCK_FILE: &str = ".host_book.lock";
const DAEMON_ID_FILE: &str = "daemon-id";
const STORE_VERSION: u32 = 1;
const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TRUSTED_WRITERS: usize = 128;

#[derive(Serialize, Deserialize)]
struct PersistedKey {
    version: u32,
    book_id: String,
    private_scalar_b64: String,
    public_sec1_b64: String,
}

impl Drop for PersistedKey {
    fn drop(&mut self) {
        zeroize_string(&mut self.private_scalar_b64);
    }
}

#[derive(Serialize, Deserialize, Default)]
struct PersistedWriters {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    writers: Vec<TrustedWriter>,
}

fn default_version() -> u32 {
    STORE_VERSION
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

fn zeroize_string(s: &mut String) {
    let bytes = unsafe { s.as_bytes_mut() };
    zeroize_bytes(bytes);
    s.clear();
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u64::MAX as u128) as u64)
}

fn read_random(buf: &mut [u8]) -> io::Result<()> {
    File::open("/dev/urandom")?.read_exact(buf)
}

/// Samples a fresh P-256 signing key directly from `/dev/urandom` via rejection sampling.
fn generate_signing_key() -> io::Result<SigningKey> {
    let mut scalar = [0u8; 32];
    for _ in 0..64 {
        read_random(&mut scalar)?;
        let res = SigningKey::from_slice(&scalar);
        if let Ok(key) = res {
            zeroize_bytes(&mut scalar);
            return Ok(key);
        }
    }
    zeroize_bytes(&mut scalar);
    Err(io::Error::other(
        "failed to sample valid P-256 private scalar from /dev/urandom",
    ))
}

fn signing_key_to_sec1_b64(sk: &SigningKey) -> String {
    STANDARD.encode(sk.verifying_key().to_sec1_point(false).as_bytes())
}

/// Decodes a 65-byte uncompressed SEC1 P-256 public key (`0x04 || X || Y`) from standard base64
/// and validates it lies on the P-256 curve, returning `(normalized_base64, VerifyingKey)`.
pub fn decode_sec1_pubkey(raw_b64: &str) -> Result<(String, VerifyingKey), String> {
    let trimmed = raw_b64.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_whitespace) {
        return Err("invalid P-256 public key encoding".into());
    }
    let bytes = STANDARD
        .decode(trimmed)
        .map_err(|_| "invalid P-256 public key base64".to_owned())?;
    if bytes.len() != 65 || bytes[0] != 0x04 {
        return Err("P-256 public key must be 65-byte uncompressed SEC1 (0x04...)".into());
    }
    let vk = VerifyingKey::from_sec1_bytes(&bytes)
        .map_err(|_| "P-256 public key is not a valid curve point".to_owned())?;
    let normalized = STANDARD.encode(vk.to_sec1_point(false).as_bytes());
    Ok((normalized, vk))
}

/// Parses an OpenSSH `ecdsa-sha2-nistp256 AAAA... [comment]` key line or blob into a normalized
/// 65-byte uncompressed SEC1 standard-base64 P-256 public key.
pub fn parse_openssh_p256_to_sec1_b64(line: &str) -> Result<String, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err("invalid OpenSSH P-256 key".into());
    }
    let parts: Vec<&str> = trimmed.split_ascii_whitespace().collect();
    let blob_b64 = match parts.as_slice() {
        ["ecdsa-sha2-nistp256", blob] => *blob,
        ["ecdsa-sha2-nistp256", blob, _comment] => *blob,
        [opts, "ecdsa-sha2-nistp256", blob, _comment] if *opts == "restrict,port-forwarding" => {
            *blob
        }
        _ => return Err("expected ecdsa-sha2-nistp256 public key".into()),
    };
    let blob = STANDARD
        .decode(blob_b64)
        .map_err(|_| "invalid OpenSSH P-256 key base64".to_owned())?;
    let mut rest = blob.as_slice();
    let mut read_string = || -> Option<&[u8]> {
        let len = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let s = rest.get(4..4 + len)?;
        rest = &rest[4 + len..];
        Some(s)
    };
    if read_string() != Some(b"ecdsa-sha2-nistp256")
        || read_string() != Some(b"nistp256")
    {
        return Err("OpenSSH key is not ecdsa-sha2-nistp256 nistp256".into());
    }
    let Some(point) = read_string() else {
        return Err("OpenSSH P-256 key is truncated".into());
    };
    if !rest.is_empty() || point.len() != 65 || point[0] != 0x04 {
        return Err("OpenSSH P-256 key point is malformed".into());
    }
    let vk = VerifyingKey::from_sec1_bytes(point)
        .map_err(|_| "OpenSSH P-256 key point is not on curve".to_owned())?;
    Ok(STANDARD.encode(vk.to_sec1_point(false).as_bytes()))
}

/// Normalizes either a base64 65-byte SEC1 P-256 public key or an OpenSSH `ecdsa-sha2-nistp256`
/// public key into normalized 65-byte SEC1 standard base64.
pub fn normalize_p256_pubkey_b64(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.starts_with("ecdsa-sha2-nistp256 ")
        || trimmed.starts_with("restrict,port-forwarding ecdsa-sha2-nistp256 ")
    {
        parse_openssh_p256_to_sec1_b64(trimmed)
    } else {
        decode_sec1_pubkey(trimmed).map(|(b64, _)| b64)
    }
}

/// Verifies a [`SignedHostBook`]'s structure and ECDSA P-256 signature over canonical bytes.
pub fn verify_signed_host_book(book: &SignedHostBook) -> Result<(), String> {
    validate_signed_host_book(book)?;
    let (_, vk) = decode_sec1_pubkey(&book.signing_pubkey)?;
    let sig_bytes = STANDARD
        .decode(book.signature.trim())
        .map_err(|_| "invalid host book signature base64".to_owned())?;
    if sig_bytes.len() != 64 {
        return Err("host book signature must be 64 raw (r || s) bytes".into());
    }
    let sig = Signature::from_slice(&sig_bytes)
        .map_err(|_| "invalid host book ECDSA signature".to_owned())?;
    let bytes = canonical_host_book_bytes(book)
        .map_err(|e| format!("canonicalize host book: {e}"))?;
    vk.verify(&bytes, &sig)
        .map_err(|_| "host book signature verification failed".to_owned())
}

/// Verifies a [`HostBookPatch`]'s structure and ECDSA P-256 signature over canonical patch bytes,
/// returning the normalized writer SEC1 base64 public key.
pub fn verify_patch_signature(patch: &HostBookPatch) -> Result<String, String> {
    validate_host_book_patch(patch)?;
    let (normalized_pubkey, vk) = decode_sec1_pubkey(&patch.writer_pubkey)?;
    let sig_bytes = STANDARD
        .decode(patch.signature.trim())
        .map_err(|_| "invalid host book patch signature base64".to_owned())?;
    if sig_bytes.len() != 64 {
        return Err("host book patch signature must be 64 raw (r || s) bytes".into());
    }
    let sig = Signature::from_slice(&sig_bytes)
        .map_err(|_| "invalid host book patch ECDSA signature".to_owned())?;
    let bytes = canonical_host_book_patch_bytes(patch)
        .map_err(|e| format!("canonicalize host book patch: {e}"))?;
    vk.verify(&bytes, &sig)
        .map_err(|_| "host book patch signature verification failed".to_owned())?;
    Ok(normalized_pubkey)
}

/// Secret-free snapshot of a Mac `[[remote]]` resolved off-lock before merging into [`HostBookStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRemote {
    pub id: String,
    pub name: String,
    pub ssh_host: Option<String>,
    pub ssh_port: Option<u16>,
    pub ssh_user: Option<String>,
    pub ssh_target: Option<String>,
    pub ssh_socket: Option<String>,
    pub ssh_host_keys: Vec<String>,
    pub tailnet_url: Option<String>,
    pub plain_urls: Vec<String>,
    pub daemon_id: Option<String>,
    pub icon: Option<String>,
    pub forward_links: bool,
    pub enabled: bool,
}

/// Resolves Mac `[[remote]]` entries off-lock (running `ssh -G` and `ssh-keygen -F` under
/// `SPAWN_LOCK`) without exporting any secrets (`wireguard`, `identity_file`, `clipboard_read`,
/// push secrets, or `mode = "direct"` credentials).
pub fn resolve_mac_remotes(remotes: &[RemoteConfig], local_book_id: &str) -> Vec<ResolvedRemote> {
    let mut out = Vec::new();
    for r in remotes {
        if r.mode != RemoteMode::Thurmd {
            continue;
        }
        // Legacy Host Book records carry SSH and tailnet routes only; skip Iroh-only remotes
        // that have neither route so we never export an unroutable entry.
        if r.ssh_target().is_none() && r.tailnet_target().is_none() {
            continue;
        }
        let name = r.name.trim();
        if name.is_empty()
            || name.eq_ignore_ascii_case(thurm_config::LOCAL_HOST)
            || r.daemon_id.as_deref().map(str::trim) == Some(local_book_id)
        {
            continue;
        }
        if out.len() >= HOST_BOOK_MAX_RECORDS {
            break;
        }
        let daemon_id = r
            .daemon_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= HOST_BOOK_ID_MAX_BYTES)
            .map(str::to_owned);
        let id = daemon_id
            .clone()
            .unwrap_or_else(|| format!("name:{name}"));

        let ssh_target = r.ssh_target().map(str::to_owned);
        let (ssh_host, ssh_port, ssh_user, ssh_host_keys) = match ssh_target.as_deref() {
            Some(target) => resolve_ssh_metadata_locked(target),
            None => (None, None, None, Vec::new()),
        };

        let (tailnet_url, plain_urls) = match r.tailnet_target() {
            Some(TailnetTarget::Url { url, tls: true, .. }) => (Some(url), Vec::new()),
            Some(TailnetTarget::Url {
                url, tls: false, ..
            }) => (None, vec![url]),
            Some(TailnetTarget::Name(n)) => {
                let candidate = format!("wss://{n}{}", thurm_proto::tailnet::CONNECT_PATH);
                (Some(candidate), Vec::new())
            }
            None => (None, Vec::new()),
        };

        let candidate = SyncedHostRecord {
            id: id.clone(),
            name: name.to_owned(),
            ssh_host: ssh_host.clone(),
            ssh_port,
            ssh_user: ssh_user.clone(),
            ssh_target: ssh_target.clone(),
            ssh_socket: r
                .socket
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            ssh_host_keys: ssh_host_keys.clone(),
            tailnet_url: tailnet_url.clone(),
            plain_urls: plain_urls.clone(),
            daemon_id: daemon_id.clone(),
            icon: r
                .icon
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            forward_links: r.effective_forward_links(),
            enabled: r.enabled,
            rev: 1,
            updated_at_ms: 0,
            writer_id: "local".into(),
            deleted: false,
        };
        if validate_synced_host_record(&candidate).is_err() {
            continue;
        }
        out.push(ResolvedRemote {
            id: candidate.id,
            name: candidate.name,
            ssh_host: candidate.ssh_host,
            ssh_port: candidate.ssh_port,
            ssh_user: candidate.ssh_user,
            ssh_target: candidate.ssh_target,
            ssh_socket: candidate.ssh_socket,
            ssh_host_keys: candidate.ssh_host_keys,
            tailnet_url: candidate.tailnet_url,
            plain_urls: candidate.plain_urls,
            daemon_id: candidate.daemon_id,
            icon: candidate.icon,
            forward_links: candidate.forward_links,
            enabled: candidate.enabled,
        });
    }
    out
}

fn resolve_ssh_metadata_locked(
    target: &str,
) -> (Option<String>, Option<u16>, Option<String>, Vec<String>) {
    let Ok(ssh) = thurm_remote::ssh::Ssh::new(target) else {
        return (None, None, None, Vec::new());
    };
    if ssh.config == thurm_remote::ssh::generated_config_path()
        && thurm_remote::ssh::prepare_dir().is_err()
    {
        return (None, None, None, Vec::new());
    }
    let Ok(args) = ssh.try_base_args() else {
        return (None, None, None, Vec::new());
    };
    let mut cmd = std::process::Command::new(&ssh.program);
    cmd.args(args).arg("-G").arg("--").arg(&ssh.target);
    let Ok(out) = crate::pty::output_locked(&mut cmd) else {
        return (None, None, None, Vec::new());
    };
    if !out.status.success() {
        return (None, None, None, Vec::new());
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let effective = thurm_remote::pairing::parse_effective(
        &String::from_utf8_lossy(&out.stdout),
        &home,
    );
    let lookup = thurm_remote::pairing::known_hosts_name(&effective);
    let mut keys = Vec::new();
    let mut revoked = Vec::new();
    if !lookup.is_empty() {
        for file in &effective.known_hosts {
            if !Path::new(file).is_file() {
                continue;
            }
            let mut kg = std::process::Command::new("ssh-keygen");
            kg.args(["-F", &lookup, "-l", "-f", file]);
            if let Ok(kg_out) = crate::pty::output_locked(&mut kg)
                && kg_out.status.success()
            {
                let (k, r) = thurm_remote::pairing::parse_fingerprints(
                    &String::from_utf8_lossy(&kg_out.stdout),
                );
                keys.extend(k);
                revoked.extend(r);
            }
        }
    }
    let mut host_keys = Vec::new();
    for k in keys {
        if !revoked.contains(&k) && !host_keys.contains(&k) {
            host_keys.push(k);
            if host_keys.len() >= HOST_BOOK_MAX_HOST_KEYS {
                break;
            }
        }
    }
    host_keys.sort();
    (
        (!effective.hostname.is_empty()).then_some(effective.hostname),
        (effective.port != 0).then_some(effective.port),
        (!effective.user.is_empty()).then_some(effective.user),
        host_keys,
    )
}

/// Persisted snapshot ready to write atomically off-lock by `Daemon::save_pool`.
pub struct HostBookWriteBatch {
    pub state_dir: PathBuf,
    pub book_bytes: Option<Vec<u8>>,
    pub writers_bytes: Option<Vec<u8>>,
    book_gen: Option<u64>,
    writers_gen: Option<u64>,
}

/// In-memory signed host-book and trusted-writer store backed by `<state_dir>/host_book*.json`.
pub struct HostBookStore {
    state_dir: PathBuf,
    signing_key: Option<SigningKey>,
    public_sec1_b64: String,
    book: SignedHostBook,
    writers: BTreeMap<String, TrustedWriter>,
    book_dirty: bool,
    writers_dirty: bool,
    book_gen: u64,
    writers_gen: u64,
}

impl HostBookStore {
    /// Loads (or initializes) the host-book store from `state_dir`.
    /// Logs and falls back to an in-memory store if `state_dir` is temporarily unusable.
    /// If key generation also fails, leaves `signing_key` as `None` so all signing/serving
    /// operations fail closed rather than ever falling back to a hardcoded scalar.
    pub fn load(state_dir: &Path) -> Self {
        match Self::try_load(state_dir) {
            Ok(store) => store,
            Err(e) => {
                log::warn!(
                    "host_book: using ephemeral in-memory store for {}: {e}",
                    state_dir.display()
                );
                let sk = generate_signing_key().ok();
                let pub_b64 = sk
                    .as_ref()
                    .map(signing_key_to_sec1_b64)
                    .unwrap_or_default();
                let book_id = fallback_book_id();
                let mut store = Self {
                    state_dir: state_dir.to_path_buf(),
                    signing_key: sk,
                    public_sec1_b64: pub_b64.clone(),
                    book: SignedHostBook {
                        book_id,
                        revision: 0,
                        updated_at_ms: now_ms(),
                        signing_pubkey: pub_b64,
                        signature: String::new(),
                        records: Vec::new(),
                    },
                    writers: BTreeMap::new(),
                    book_dirty: false,
                    writers_dirty: false,
                    book_gen: 0,
                    writers_gen: 0,
                };
                if store.signing_key.is_some() {
                    let _ = store.sign_book();
                }
                store
            }
        }
    }

    /// Strict fallible loader (used by tests to assert symlink/permission rejection).
    pub fn try_load(state_dir: &Path) -> io::Result<Self> {
        ensure_private_state_dir(state_dir)?;
        let dir_fd = open_dir_nofollow(state_dir)?;
        let _lock = lock_dir(&dir_fd)?;

        let (signing_key, public_sec1_b64, book_id) = load_or_create_key_locked(&dir_fd)?;

        let mut writers = BTreeMap::new();
        if let Some(raw) = read_private_file(&dir_fd, WRITERS_FILE, false)? {
            match serde_json::from_slice::<PersistedWriters>(&raw) {
                Ok(parsed) if parsed.version == STORE_VERSION => {
                    for mut w in parsed.writers {
                        if writers.len() >= MAX_TRUSTED_WRITERS {
                            break;
                        }
                        if validate_trusted_writer(&w).is_ok()
                            && let Ok(norm) = normalize_p256_pubkey_b64(&w.pubkey)
                        {
                            w.label = w.label.trim().to_owned();
                            w.pubkey = norm.clone();
                            writers.insert(norm, w);
                        }
                    }
                }
                Ok(parsed) => {
                    log::warn!(
                        "ignoring {}/{WRITERS_FILE} with unsupported version {}",
                        state_dir.display(),
                        parsed.version
                    );
                }
                Err(e) => {
                    log::warn!(
                        "ignoring unreadable {}/{WRITERS_FILE}: {e}",
                        state_dir.display()
                    );
                }
            }
        }

        let mut loaded_book = None;
        if let Some(raw) = read_private_file(&dir_fd, BOOK_FILE, false)? {
            match serde_json::from_slice::<SignedHostBook>(&raw) {
                Ok(mut parsed) if parsed.book_id == book_id => {
                    for rec in &mut parsed.records {
                        normalize_record(rec);
                    }
                    if verify_signed_host_book(&parsed).is_ok()
                        && parsed.signing_pubkey == public_sec1_b64
                    {
                        loaded_book = Some(parsed);
                    } else {
                        log::warn!(
                            "ignoring {}/{BOOK_FILE} with invalid or mismatched signature",
                            state_dir.display()
                        );
                    }
                }
                Ok(_) => {
                    log::warn!("ignoring host_book.json with mismatched book_id");
                }
                Err(e) => {
                    log::warn!(
                        "ignoring unreadable {}/{BOOK_FILE}: {e}",
                        state_dir.display()
                    );
                }
            }
        }

        let need_initial_write = loaded_book.is_none();
        let book = loaded_book.unwrap_or_else(|| SignedHostBook {
            book_id,
            revision: 0,
            updated_at_ms: now_ms(),
            signing_pubkey: public_sec1_b64.clone(),
            signature: String::new(),
            records: Vec::new(),
        });

        let mut store = Self {
            state_dir: state_dir.to_path_buf(),
            signing_key: Some(signing_key),
            public_sec1_b64,
            book,
            writers,
            book_dirty: false,
            writers_dirty: false,
            book_gen: 0,
            writers_gen: 0,
        };
        store
            .sign_book()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if need_initial_write {
            let bytes = serde_json::to_vec(&store.book)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            write_file_under_lock(&dir_fd, BOOK_FILE, &bytes)?;
        }
        Ok(store)
    }

    pub fn book_id(&self) -> &str {
        &self.book.book_id
    }

    #[allow(dead_code)]
    pub fn public_sec1_b64(&self) -> &str {
        &self.public_sec1_b64
    }

    pub fn signed_book(&self) -> Result<&SignedHostBook, String> {
        if self.signing_key.is_none() || self.book.signature.is_empty() {
            return Err("host-book signing key unavailable".into());
        }
        Ok(&self.book)
    }

    #[cfg(test)]
    pub fn writers(&self) -> Vec<TrustedWriter> {
        self.writers.values().cloned().collect()
    }

    pub fn list_writer_infos(&self) -> Vec<HostBookWriterInfo> {
        let mut out: Vec<HostBookWriterInfo> = self
            .writers
            .values()
            .map(|w| HostBookWriterInfo {
                name: w.label.clone(),
                pubkey: w.pubkey.clone(),
                added_at_ms: w.added_at_ms,
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.pubkey.cmp(&b.pubkey)));
        out
    }

    #[cfg(test)]
    pub(crate) fn clear_signing_key_for_test(&mut self) {
        self.signing_key = None;
        self.public_sec1_b64.clear();
        self.book.signing_pubkey.clear();
        self.book.signature.clear();
    }

    pub fn sign_book(&mut self) -> Result<(), String> {
        let Some(signing_key) = self.signing_key.as_ref() else {
            return Err("host-book signing key unavailable".into());
        };
        for r in &mut self.book.records {
            normalize_record(r);
        }
        self.book
            .records
            .sort_by(|a, b| a.id.as_bytes().cmp(b.id.as_bytes()));
        self.book.signing_pubkey = self.public_sec1_b64.clone();
        let bytes = canonical_host_book_bytes(&self.book)
            .map_err(|e| format!("canonicalize host book: {e}"))?;
        let sig: Signature = signing_key.sign(&bytes);
        self.book.signature = STANDARD.encode(sig.to_bytes());
        Ok(())
    }

    fn mark_book_dirty(&mut self) {
        self.book_dirty = true;
        self.book_gen = self.book_gen.wrapping_add(1);
    }

    fn mark_writers_dirty(&mut self) {
        self.writers_dirty = true;
        self.writers_gen = self.writers_gen.wrapping_add(1);
    }

    /// Synchronizes resolved Mac `[[remote]]` entries into the host book, returning `Some(book)`
    /// when records changed and `book.revision` was incremented.
    pub fn sync_local_records(&mut self, resolved: Vec<ResolvedRemote>) -> Option<SignedHostBook> {
        self.signing_key.as_ref()?;
        let now = now_ms();
        let mut by_id: BTreeMap<String, SyncedHostRecord> = self
            .book
            .records
            .iter()
            .cloned()
            .map(|mut r| {
                normalize_record(&mut r);
                (r.id.clone(), r)
            })
            .collect();

        let mut active_ids = std::collections::HashSet::with_capacity(resolved.len());
        let mut changed = false;

        for item in resolved {
            active_ids.insert(item.id.clone());
            // If this remote previously had a fallback `"name:<name>"` local entry before learning
            // its `daemon_id`, tombstone the legacy entry so no duplicate remains.
            if item.daemon_id.is_some() {
                let legacy_id = format!("name:{}", item.name);
                if legacy_id != item.id
                    && let Some(old) = by_id.get_mut(&legacy_id)
                    && old.writer_id == "local"
                    && !old.deleted
                {
                    old.deleted = true;
                    old.rev = old.rev.saturating_add(1);
                    old.updated_at_ms = now;
                    changed = true;
                }
            }

            let mut next = SyncedHostRecord {
                id: item.id.clone(),
                name: item.name,
                ssh_host: item.ssh_host,
                ssh_port: item.ssh_port,
                ssh_user: item.ssh_user,
                ssh_target: item.ssh_target,
                ssh_socket: item.ssh_socket,
                ssh_host_keys: item.ssh_host_keys,
                tailnet_url: item.tailnet_url,
                plain_urls: item.plain_urls,
                daemon_id: item.daemon_id,
                icon: item.icon,
                forward_links: item.forward_links,
                enabled: item.enabled,
                rev: 1,
                updated_at_ms: now,
                writer_id: "local".into(),
                deleted: false,
            };
            normalize_record(&mut next);

            match by_id.get_mut(&item.id) {
                Some(existing) => {
                    if !same_record_content(existing, &next) {
                        next.rev = existing.rev.saturating_add(1);
                        *existing = next;
                        changed = true;
                    }
                }
                None => {
                    if by_id.len() >= HOST_BOOK_MAX_RECORDS && !evict_oldest_tombstone(&mut by_id) {
                        continue;
                    }
                    by_id.insert(item.id, next);
                    changed = true;
                }
            }
        }

        // Tombstone local Mac records removed from `[[remote]]` config (preserving external records).
        for (id, rec) in &mut by_id {
            if rec.writer_id == "local" && !rec.deleted && !active_ids.contains(id) {
                rec.deleted = true;
                rec.rev = rec.rev.saturating_add(1);
                rec.updated_at_ms = now;
                changed = true;
            }
        }

        if !changed {
            return None;
        }
        self.book.records = by_id.into_values().collect();
        self.book.revision = self.book.revision.saturating_add(1);
        self.book.updated_at_ms = now;
        if let Err(e) = self.sign_book() {
            log::warn!("host_book: failed to re-sign after config sync: {e}");
            return None;
        }
        self.mark_book_dirty();
        Some(self.book.clone())
    }

    /// Verifies and merges an incoming [`HostBookPatch`], returning `(signed_book, changed)`.
    ///
    /// - Always validates patch structure and ECDSA P-256 signature.
    /// - When `!is_local_peer`, requires `patch.writer_pubkey` to be present in
    ///   `host_book_writers.json` and rejects new/winning records whose `writer_id` does not match
    ///   the authenticated `writer_pubkey`.
    /// - Merges deterministically by `(rev, updated_at_ms, writer_id)` (including tombstones).
    pub fn apply_patch(
        &mut self,
        patch: HostBookPatch,
        is_local_peer: bool,
    ) -> Result<(SignedHostBook, bool), String> {
        if self.signing_key.is_none() {
            return Err("host-book signing key unavailable".into());
        }
        validate_host_book_patch(&patch)?;
        if patch.book_id != self.book.book_id {
            return Err("host book id mismatch".into());
        }
        let writer_b64 = verify_patch_signature(&patch)?;
        if !is_local_peer && !self.writers.contains_key(&writer_b64) {
            return Err("writer key is not trusted for host-book sync".into());
        }

        let mut working: BTreeMap<String, SyncedHostRecord> = self
            .book
            .records
            .iter()
            .cloned()
            .map(|mut r| {
                normalize_record(&mut r);
                (r.id.clone(), r)
            })
            .collect();

        let mut changed = false;
        for mut incoming in patch.records {
            normalize_record(&mut incoming);
            if incoming.plain_urls.len() > HOST_BOOK_MAX_TAILNET_URLS {
                return Err("plain_urls exceeds max".into());
            }
            if let Some(existing) = working.get(&incoming.id) {
                if record_version_key(&incoming) > record_version_key(existing) {
                    if !is_local_peer && incoming.writer_id != writer_b64 {
                        return Err(
                            "patch record writer_id must match authenticated writer_pubkey".into(),
                        );
                    }
                    working.insert(incoming.id.clone(), incoming);
                    changed = true;
                }
            } else {
                if !is_local_peer && incoming.writer_id != writer_b64 {
                    return Err(
                        "patch record writer_id must match authenticated writer_pubkey".into(),
                    );
                }
                if working.len() >= HOST_BOOK_MAX_RECORDS && !evict_oldest_tombstone(&mut working) {
                    return Err(format!(
                        "host book exceeds maximum of {HOST_BOOK_MAX_RECORDS} records"
                    ));
                }
                working.insert(incoming.id.clone(), incoming);
                changed = true;
            }
        }

        if !changed {
            return Ok((self.book.clone(), false));
        }

        self.book.records = working.into_values().collect();
        self.book.revision = self.book.revision.saturating_add(1);
        self.book.updated_at_ms = now_ms();
        self.sign_book()?;
        self.mark_book_dirty();
        Ok((self.book.clone(), true))
    }

    pub fn trust_writer(&mut self, mut writer: TrustedWriter) -> Result<(), String> {
        validate_trusted_writer(&writer)?;
        let normalized_pubkey = normalize_p256_pubkey_b64(&writer.pubkey)?;
        writer.label = writer.label.trim().to_owned();
        writer.pubkey = normalized_pubkey.clone();
        if writer.added_at_ms == 0 {
            writer.added_at_ms = now_ms();
        }
        if !self.writers.contains_key(&normalized_pubkey)
            && self.writers.len() >= MAX_TRUSTED_WRITERS
        {
            return Err(format!(
                "trusted writers limit ({MAX_TRUSTED_WRITERS}) reached"
            ));
        }
        self.writers.insert(normalized_pubkey, writer);
        self.mark_writers_dirty();
        Ok(())
    }

    pub fn untrust_writer(&mut self, pubkey: &str) -> Result<bool, String> {
        let normalized = normalize_p256_pubkey_b64(pubkey)?;
        let removed = self.writers.remove(&normalized).is_some();
        if removed {
            self.mark_writers_dirty();
        }
        Ok(removed)
    }

    /// Removes all [`TrustedWriter`] entries matching `label == name` (for atomic `RevokePhone`
    /// linkage). Returns the number of revoked writers.
    pub fn revoke_writers_named(&mut self, name: &str) -> usize {
        let target = name.trim();
        let before = self.writers.len();
        self.writers.retain(|_, w| w.label != target);
        let removed = before - self.writers.len();
        if removed > 0 {
            self.mark_writers_dirty();
        }
        removed
    }

    /// Snapshots dirty serialized payloads under lock so `Daemon::save_pool` can write atomically
    /// off-lock. Does NOT clear dirty flags — callers must call [`Self::mark_batch_flushed`] only
    /// after [`write_batch`] succeeds on disk.
    pub fn take_dirty_write_batch(&self) -> Result<Option<HostBookWriteBatch>, String> {
        if !self.book_dirty && !self.writers_dirty {
            return Ok(None);
        }
        let (book_bytes, book_gen) = if self.book_dirty {
            (
                Some(
                    serde_json::to_vec(&self.book)
                        .map_err(|e| format!("serialize host_book.json: {e}"))?,
                ),
                Some(self.book_gen),
            )
        } else {
            (None, None)
        };
        let (writers_bytes, writers_gen) = if self.writers_dirty {
            let payload = PersistedWriters {
                version: STORE_VERSION,
                writers: self.writers.values().cloned().collect(),
            };
            (
                Some(
                    serde_json::to_vec(&payload)
                        .map_err(|e| format!("serialize host_book_writers.json: {e}"))?,
                ),
                Some(self.writers_gen),
            )
        } else {
            (None, None)
        };
        Ok(Some(HostBookWriteBatch {
            state_dir: self.state_dir.clone(),
            book_bytes,
            writers_bytes,
            book_gen,
            writers_gen,
        }))
    }

    /// Clears dirty flags for components whose generation still matches `batch`.
    /// Must only be called AFTER [`write_batch`] succeeds.
    pub fn mark_batch_flushed(&mut self, batch: &HostBookWriteBatch) {
        if batch.book_gen.is_some_and(|g| g == self.book_gen) {
            self.book_dirty = false;
        }
        if batch.writers_gen.is_some_and(|g| g == self.writers_gen) {
            self.writers_dirty = false;
        }
    }
}

/// Persists a [`HostBookWriteBatch`] atomically off-lock (`0o600`, `O_NOFOLLOW`, `flock`, `fsync`,
/// `renameat`).
pub fn write_batch(batch: &HostBookWriteBatch) -> io::Result<()> {
    if batch.book_bytes.is_none() && batch.writers_bytes.is_none() {
        return Ok(());
    }
    ensure_private_state_dir(&batch.state_dir)?;
    let dir_fd = open_dir_nofollow(&batch.state_dir)?;
    let _lock = lock_dir(&dir_fd)?;
    if let Some(bytes) = &batch.book_bytes {
        write_file_under_lock(&dir_fd, BOOK_FILE, bytes)?;
    }
    if let Some(bytes) = &batch.writers_bytes {
        write_file_under_lock(&dir_fd, WRITERS_FILE, bytes)?;
    }
    Ok(())
}

fn record_version_key(r: &SyncedHostRecord) -> (u64, u64, &str) {
    (r.rev, r.updated_at_ms, r.writer_id.as_str())
}

fn same_record_content(a: &SyncedHostRecord, b: &SyncedHostRecord) -> bool {
    a.name == b.name
        && a.ssh_host == b.ssh_host
        && a.ssh_port == b.ssh_port
        && a.ssh_user == b.ssh_user
        && a.ssh_target == b.ssh_target
        && a.ssh_socket == b.ssh_socket
        && a.ssh_host_keys == b.ssh_host_keys
        && a.tailnet_url == b.tailnet_url
        && a.plain_urls == b.plain_urls
        && a.daemon_id == b.daemon_id
        && a.icon == b.icon
        && a.forward_links == b.forward_links
        && a.enabled == b.enabled
        && a.deleted == b.deleted
}

fn evict_oldest_tombstone(map: &mut BTreeMap<String, SyncedHostRecord>) -> bool {
    let oldest = map
        .iter()
        .filter(|(_, r)| r.deleted)
        .min_by_key(|(id, r)| (r.updated_at_ms, r.rev, (*id).clone()))
        .map(|(id, _)| id.clone());
    if let Some(id) = oldest {
        map.remove(&id);
        true
    } else {
        false
    }
}

fn fallback_book_id() -> String {
    let mut bytes = [0u8; 16];
    if read_random(&mut bytes).is_ok() {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    } else {
        format!("book-{}-{}", std::process::id(), now_ms())
    }
}

fn load_or_create_book_id_locked(dir_fd: &OwnedFd) -> io::Result<String> {
    if let Some(raw) = read_private_file(dir_fd, DAEMON_ID_FILE, false)? {
        let id = String::from_utf8_lossy(&raw).trim().to_owned();
        if !id.is_empty() && id.len() <= HOST_BOOK_ID_MAX_BYTES && !id.chars().any(char::is_whitespace)
        {
            return Ok(id);
        }
    }
    let mut bytes = [0u8; 16];
    read_random(&mut bytes)?;
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut file_bytes = id.as_bytes().to_vec();
    file_bytes.push(b'\n');
    write_file_under_lock(dir_fd, DAEMON_ID_FILE, &file_bytes)?;
    Ok(id)
}

fn load_or_create_key_locked(dir_fd: &OwnedFd) -> io::Result<(SigningKey, String, String)> {
    if let Some(raw) = read_private_file(dir_fd, KEY_FILE, true)? {
        let mut parsed: PersistedKey = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad {KEY_FILE}: {e}")))?;
        if parsed.version != STORE_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported {KEY_FILE} version {}", parsed.version),
            ));
        }
        let mut scalar = STANDARD.decode(parsed.private_scalar_b64.trim()).map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidData, format!("bad key scalar: {e}"))
        })?;
        let sk_res = SigningKey::from_slice(&scalar);
        zeroize_bytes(&mut scalar);
        let sk = sk_res.map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidData, format!("invalid P-256 key: {e}"))
        })?;
        let pub_b64 = signing_key_to_sec1_b64(&sk);
        if parsed.book_id.is_empty() || parsed.book_id.len() > HOST_BOOK_ID_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid book_id in key file",
            ));
        }
        let book_id = std::mem::take(&mut parsed.book_id);
        return Ok((sk, pub_b64, book_id));
    }

    let book_id = load_or_create_book_id_locked(dir_fd)?;
    let sk = generate_signing_key()?;
    let pub_b64 = signing_key_to_sec1_b64(&sk);
    let mut raw_scalar = sk.to_bytes().to_vec();
    let persisted = PersistedKey {
        version: STORE_VERSION,
        book_id: book_id.clone(),
        private_scalar_b64: STANDARD.encode(&raw_scalar),
        public_sec1_b64: pub_b64.clone(),
    };
    zeroize_bytes(&mut raw_scalar);
    let mut json = serde_json::to_vec(&persisted)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    drop(persisted);
    let write_res = write_file_under_lock(dir_fd, KEY_FILE, &json);
    zeroize_bytes(&mut json);
    write_res?;
    Ok((sk, pub_b64, book_id))
}

fn cstr_from_os(s: &std::ffi::OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        )
    })
}

fn ensure_private_state_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing symlinked or non-directory state_dir",
        ));
    }
    if meta.uid() == unsafe { libc::geteuid() } && (meta.mode() & 0o077) != 0 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn open_dir_nofollow(dir: &Path) -> io::Result<OwnedFd> {
    let c_dir = cstr_from_os(dir.as_os_str())?;
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "state_dir is not a directory",
        ));
    }
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "state_dir has untrusted owner",
        ));
    }
    Ok(owned)
}

fn lock_dir(dir_fd: &OwnedFd) -> io::Result<OwnedFd> {
    let c_lock = CString::new(LOCK_FILE).expect("static lock name");
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_lock.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "host_book lock file is not a regular file",
        ));
    }
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "host_book lock file has untrusted owner",
        ));
    }
    loop {
        if unsafe { libc::flock(owned.as_raw_fd(), libc::LOCK_EX) } == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
    Ok(owned)
}

fn read_private_file(
    dir_fd: &OwnedFd,
    filename: &str,
    require_strict_0600: bool,
) -> io::Result<Option<Vec<u8>>> {
    let c_name = CString::new(filename)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid filename"))?;
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(err);
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{filename} is not a regular file"),
        ));
    }
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{filename} has untrusted owner"),
        ));
    }
    if st.st_nlink != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{filename} must not have multiple hard links"),
        ));
    }
    if require_strict_0600 && (st.st_mode & 0o077) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{filename} permissions are too permissive"),
        ));
    }
    if st.st_size < 0 || (st.st_size as usize) > MAX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{filename} exceeds size cap"),
        ));
    }
    let mut buf = Vec::new();
    file.take((MAX_FILE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{filename} exceeds size cap"),
        ));
    }
    Ok(Some(buf))
}

fn write_file_under_lock(dir_fd: &OwnedFd, filename: &str, data: &[u8]) -> io::Result<()> {
    let c_dst = CString::new(filename)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid filename"))?;
    let mut dst_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            c_dst.as_ptr(),
            &mut dst_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        if (dst_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to replace symlinked or non-regular {filename}"),
            ));
        }
        if dst_st.st_uid != unsafe { libc::geteuid() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing to replace untrusted {filename}"),
            ));
        }
    } else {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::NotFound {
            return Err(err);
        }
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let (tmp_fd, c_tmp) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(".{filename}.tmp.{}-{seq}", std::process::id());
            let c_tmp = CString::new(tmp_name.as_bytes()).expect("valid tmp name");
            let fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                created = Some((unsafe { OwnedFd::from_raw_fd(fd) }, c_tmp));
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(err);
        }
        created.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("could not allocate unique temp file for {filename}"),
            )
        })?
    };

    let res = (|| -> io::Result<()> {
        if unsafe { libc::fchmod(tmp_fd.as_raw_fd(), 0o600 as libc::mode_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut written = 0usize;
        while written < data.len() {
            let n = unsafe {
                libc::write(
                    tmp_fd.as_raw_fd(),
                    data[written..].as_ptr().cast(),
                    data.len() - written,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "write returned 0 bytes",
                ));
            }
            written += n as usize;
        }
        if unsafe { libc::fsync(tmp_fd.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let raw_fd = tmp_fd.into_raw_fd();
        if unsafe { libc::close(raw_fd) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                c_tmp.as_ptr(),
                dir_fd.as_raw_fd(),
                c_dst.as_ptr(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fsync(dir_fd.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();

    if res.is_err() {
        unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0) };
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_state_dir(name: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "thurm-hostbook-{name}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn sign_patch_with(
        sk: &SigningKey,
        book_id: &str,
        base_revision: u64,
        records: Vec<SyncedHostRecord>,
    ) -> HostBookPatch {
        let writer_pubkey = signing_key_to_sec1_b64(sk);
        let mut patch = HostBookPatch {
            book_id: book_id.to_owned(),
            writer_pubkey,
            base_revision,
            records,
            signature: String::new(),
        };
        let bytes = canonical_host_book_patch_bytes(&patch).unwrap();
        let sig: Signature = sk.sign(&bytes);
        patch.signature = STANDARD.encode(sig.to_bytes());
        patch
    }

    #[test]
    fn keygen_persists_0600_signs_verifies_and_reloads() {
        let state_dir = temp_state_dir("keygen");
        let store = HostBookStore::try_load(&state_dir).unwrap();
        verify_signed_host_book(store.signed_book().unwrap()).unwrap();

        for name in [KEY_FILE, BOOK_FILE] {
            let mode = std::fs::metadata(state_dir.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{name} mode must be 0600");
        }
        let dir_mode = std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);

        let reloaded = HostBookStore::try_load(&state_dir).unwrap();
        assert_eq!(reloaded.book_id(), store.book_id());
        assert_eq!(reloaded.public_sec1_b64(), store.public_sec1_b64());
        verify_signed_host_book(reloaded.signed_book().unwrap()).unwrap();

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn refuses_symlinks_and_permissive_key_file() {
        let state_dir = temp_state_dir("symlink");
        std::fs::create_dir_all(&state_dir).unwrap();
        let outside = state_dir.join("outside.txt");
        std::fs::write(&outside, b"untouched").unwrap();
        std::os::unix::fs::symlink(&outside, state_dir.join(KEY_FILE)).unwrap();

        let err = HostBookStore::try_load(&state_dir).err().unwrap();
        assert!(
            matches!(
                err.raw_os_error(),
                Some(libc::ELOOP) | Some(libc::EMLINK)
            ) || err.kind() == io::ErrorKind::InvalidInput,
            "unexpected error for symlinked key file: {err}"
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");

        // Now create valid store, then loosen key permissions to 0644 -> must fail closed.
        let _ = std::fs::remove_dir_all(&state_dir);
        let _store = HostBookStore::try_load(&state_dir).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            std::fs::set_permissions(
                state_dir.join(KEY_FILE),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            let err = HostBookStore::try_load(&state_dir).err().unwrap();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn openssh_ecdsa_nistp256_parser_extracts_65_byte_sec1_point() {
        let line = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBCX3gCbaYfg5u9YLs2Wl/JueENke93ZHXviQRq40gOlkHjaEa1MveakIBTyg0/VVXe/fFWxV3pteMd9Pe1sUf8g= thurm-ios:iPhone";
        let sec1 = parse_openssh_p256_to_sec1_b64(line).unwrap();
        let raw = STANDARD.decode(&sec1).unwrap();
        assert_eq!(raw.len(), 65);
        assert_eq!(raw[0], 0x04);
        assert_eq!(normalize_p256_pubkey_b64(line).unwrap(), sec1);
        assert_eq!(normalize_p256_pubkey_b64(&sec1).unwrap(), sec1);

        // Wrong algorithm / trailing bytes / off-curve point rejected.
        assert!(
            parse_openssh_p256_to_sec1_b64(
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINx8GUwWGlzynTf2livkowYPZiyb97ww3S3Lhj7csFN+ thurm-ios:x"
            )
            .is_err()
        );
        let garbage = STANDARD.encode([0x04u8; 104]);
        assert!(parse_openssh_p256_to_sec1_b64(&format!("ecdsa-sha2-nistp256 {garbage}")).is_err());
    }

    #[test]
    fn patch_verification_anti_rollback_tombstone_merge_and_writer_revocation() {
        let state_dir = temp_state_dir("patch");
        let mut store = HostBookStore::try_load(&state_dir).unwrap();
        let phone_sk = generate_signing_key().unwrap();
        let phone_pub = signing_key_to_sec1_b64(&phone_sk);
        let other_sk = generate_signing_key().unwrap();

        let rec_v1 = SyncedHostRecord {
            id: "dev-1".into(),
            name: "devbox".into(),
            ssh_host: Some("devbox.tail.ts.net".into()),
            ssh_port: Some(22),
            ssh_user: Some("alice".into()),
            ssh_target: None,
            ssh_socket: None,
            ssh_host_keys: vec!["SHA256:aaa".into()],
            tailnet_url: Some("wss://devbox.tail.ts.net/v1/connect".into()),
            plain_urls: vec![],
            daemon_id: Some("dev-1".into()),
            icon: None,
            forward_links: false,
            enabled: true,
            rev: 2,
            updated_at_ms: 1000,
            writer_id: phone_pub.clone(),
            deleted: false,
        };

        // Untrusted writer is rejected for non-local clients.
        let untrusted_patch = sign_patch_with(&phone_sk, store.book_id(), 0, vec![rec_v1.clone()]);
        assert!(store.apply_patch(untrusted_patch.clone(), false).is_err());

        // Trust writer via OpenSSH key format.
        store
            .trust_writer(TrustedWriter {
                label: "My-iPhone".into(),
                pubkey: phone_pub.clone(),
                added_at_ms: 500,
            })
            .unwrap();

        // Tampered patch fails signature verification.
        let mut tampered = untrusted_patch.clone();
        tampered.records[0].name = "evil".into();
        assert!(store.apply_patch(tampered, false).is_err());

        // Spoofed writer_id fails closed for non-local clients.
        let mut spoofed_writer = rec_v1.clone();
        spoofed_writer.writer_id = "local".into();
        let spoof_patch = sign_patch_with(&phone_sk, store.book_id(), 0, vec![spoofed_writer]);
        assert!(store.apply_patch(spoof_patch, false).is_err());

        // Valid patch merges and bumps book revision.
        let (book1, changed) = store.apply_patch(untrusted_patch, false).unwrap();
        assert!(changed);
        assert_eq!(book1.revision, 1);
        assert_eq!(book1.records.len(), 1);
        verify_signed_host_book(&book1).unwrap();

        // Rollback patch (rev 1 < existing rev 2) does not overwrite.
        let mut older = rec_v1.clone();
        older.rev = 1;
        older.name = "stale".into();
        let rollback_patch = sign_patch_with(&phone_sk, store.book_id(), 1, vec![older]);
        let (book_after_rb, changed_rb) = store.apply_patch(rollback_patch, false).unwrap();
        assert!(!changed_rb);
        assert_eq!(book_after_rb.records[0].name, "devbox");

        // Tie-break on equal rev uses (updated_at_ms, writer_id) deterministically, and tombstones propagate.
        let mut tombstone = rec_v1.clone();
        tombstone.rev = 2;
        tombstone.updated_at_ms = 2000;
        tombstone.deleted = true;
        let del_patch = sign_patch_with(&phone_sk, store.book_id(), 1, vec![tombstone]);
        let (book2, changed2) = store.apply_patch(del_patch, false).unwrap();
        assert!(changed2);
        assert_eq!(book2.revision, 2);
        assert!(book2.records[0].deleted);

        // Revoking by device label immediately blocks subsequent pushes from that writer key.
        let _other_pub = signing_key_to_sec1_b64(&other_sk);
        assert_eq!(store.revoke_writers_named("My-iPhone"), 1);
        let mut rev3 = rec_v1;
        rev3.rev = 3;
        let blocked_patch = sign_patch_with(&phone_sk, store.book_id(), 2, vec![rev3]);
        assert!(store.apply_patch(blocked_patch, false).is_err());

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn mac_remote_export_strips_secrets_skips_direct_and_records_tombstones() {
        let state_dir = temp_state_dir("mac-sync");
        let mut store = HostBookStore::try_load(&state_dir).unwrap();

        let remotes = vec![
            RemoteConfig {
                name: "wg-box".into(),
                host: String::new(),
                tailnet: Some("wss://wg-box.tail.ts.net/v1/connect".into()),
                wireguard: Some("home-wg".into()),
                clipboard_read: thurm_config::ClipboardRead::Always,
                daemon_id: Some("did-wg".into()),
                forward_links: true,
                enabled: true,
                ..Default::default()
            },
            RemoteConfig {
                name: "direct-box".into(),
                host: "me@direct.example".into(),
                mode: RemoteMode::Direct,
                identity_file: Some("/Users/alice/.ssh/secret_id_ed25519".into()),
                ..Default::default()
            },
            RemoteConfig {
                name: "local".into(),
                tailnet: Some("wss://self.tail.ts.net/v1/connect".into()),
                ..Default::default()
            },
        ];

        let resolved = resolve_mac_remotes(&remotes, store.book_id());
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "wg-box");

        let book1 = store.sync_local_records(resolved.clone()).unwrap();
        let json = serde_json::to_string(&book1).unwrap();
        assert!(!json.contains("home-wg"), "wireguard profile leaked: {json}");
        assert!(!json.contains("secret_id_ed25519"), "direct identity_file leaked: {json}");
        assert!(!json.contains("direct-box"), "direct remote should not export: {json}");
        assert!(!json.contains("Always"), "clipboard_read leaked: {json}");

        // Idempotent second sync returns None.
        assert!(store.sync_local_records(resolved).is_none());

        // Removing the remote records a tombstone.
        let book2 = store.sync_local_records(Vec::new()).unwrap();
        assert_eq!(book2.records.len(), 1);
        assert!(book2.records[0].deleted);

        // Persistence roundtrip via write_batch: dirty stays set until mark_batch_flushed.
        let batch = store.take_dirty_write_batch().unwrap().unwrap();
        write_batch(&batch).unwrap();
        store.mark_batch_flushed(&batch);
        assert!(store.take_dirty_write_batch().unwrap().is_none());
        let reloaded = HostBookStore::try_load(&state_dir).unwrap();
        assert_eq!(reloaded.signed_book().unwrap().revision, book2.revision);
        assert!(reloaded.signed_book().unwrap().records[0].deleted);

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn unavailable_signing_key_fails_closed_without_hardcoded_fallback() {
        let state_dir = temp_state_dir("no-key");
        let mut store = HostBookStore::try_load(&state_dir).unwrap();

        // Confirm normal key never matches hardcoded scalar [1u8; 32].
        let hardcoded_sk = SigningKey::from_slice(&[1u8; 32]).unwrap();
        let hardcoded_pub = signing_key_to_sec1_b64(&hardcoded_sk);
        assert_ne!(store.public_sec1_b64(), hardcoded_pub);

        let mut seed = [0u8; 32];
        seed[31] = 9;
        let phone_sk = SigningKey::from_slice(&seed).unwrap();
        let phone_pub = signing_key_to_sec1_b64(&phone_sk);
        store
            .trust_writer(TrustedWriter {
                label: "iPhone".into(),
                pubkey: phone_pub.clone(),
                added_at_ms: 100,
            })
            .unwrap();

        store.clear_signing_key_for_test();
        assert_eq!(
            store.sign_book().unwrap_err(),
            "host-book signing key unavailable"
        );
        assert_eq!(
            store.signed_book().unwrap_err(),
            "host-book signing key unavailable"
        );

        let rec = SyncedHostRecord {
            id: "id-1".into(),
            name: "box1".into(),
            ssh_host: Some("box1.ts.net".into()),
            ssh_port: Some(22),
            ssh_user: Some("alice".into()),
            ssh_target: None,
            ssh_socket: None,
            ssh_host_keys: Vec::new(),
            tailnet_url: Some("wss://box1.ts.net/v1/connect".into()),
            plain_urls: Vec::new(),
            daemon_id: None,
            icon: None,
            forward_links: false,
            enabled: true,
            rev: 1,
            updated_at_ms: 200,
            writer_id: phone_pub,
            deleted: false,
        };
        let patch = sign_patch_with(&phone_sk, store.book_id(), 0, vec![rec]);
        assert_eq!(
            store.apply_patch(patch, false).unwrap_err(),
            "host-book signing key unavailable"
        );

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn failed_write_batch_keeps_dirty_flags_for_retry_and_concurrent_writes_stay_dirty() {
        let state_dir = temp_state_dir("dirty-retry");
        let mut store = HostBookStore::try_load(&state_dir).unwrap();

        let mut seed = [0u8; 32];
        seed[31] = 21;
        let phone_sk = SigningKey::from_slice(&seed).unwrap();
        let phone_pub = signing_key_to_sec1_b64(&phone_sk);
        store
            .trust_writer(TrustedWriter {
                label: "iPhone 16".into(),
                pubkey: phone_pub.clone(),
                added_at_ms: 100,
            })
            .unwrap();
        let batch1 = store.take_dirty_write_batch().unwrap().unwrap();
        write_batch(&batch1).unwrap();
        store.mark_batch_flushed(&batch1);
        assert!(store.take_dirty_write_batch().unwrap().is_none());

        // Revoke writer and simulate a failed write_batch (never calling mark_batch_flushed).
        assert_eq!(store.revoke_writers_named("iPhone 16"), 1);
        let mut failing_batch = store.take_dirty_write_batch().unwrap().unwrap();
        let blocker_file = state_dir.join("not-a-dir");
        std::fs::write(&blocker_file, b"x").unwrap();
        failing_batch.state_dir = blocker_file;
        assert!(write_batch(&failing_batch).is_err());

        // Dirty flags MUST still be set so retry persists the revocation.
        let retry_batch = store.take_dirty_write_batch().unwrap().unwrap();
        assert!(retry_batch.writers_bytes.is_some());
        write_batch(&retry_batch).unwrap();
        store.mark_batch_flushed(&retry_batch);
        assert!(store.take_dirty_write_batch().unwrap().is_none());

        let reloaded = HostBookStore::try_load(&state_dir).unwrap();
        assert!(reloaded.writers().is_empty());

        // Concurrent mutation while an earlier snapshot is in flight must NOT be cleared by mark_batch_flushed.
        store
            .trust_writer(TrustedWriter {
                label: "iPad".into(),
                pubkey: phone_pub.clone(),
                added_at_ms: 200,
            })
            .unwrap();
        let inflight = store.take_dirty_write_batch().unwrap().unwrap();
        assert_eq!(store.revoke_writers_named("iPad"), 1);
        write_batch(&inflight).unwrap();
        store.mark_batch_flushed(&inflight);
        let remaining = store.take_dirty_write_batch().unwrap().unwrap();
        write_batch(&remaining).unwrap();
        store.mark_batch_flushed(&remaining);
        assert!(HostBookStore::try_load(&state_dir).unwrap().writers().is_empty());

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn try_load_rejects_tampered_and_foreign_signed_host_book() {
        let state_dir = temp_state_dir("bad-sig");
        let mut store = HostBookStore::try_load(&state_dir).unwrap();
        let rec = SyncedHostRecord {
            id: "id-good".into(),
            name: "goodbox".into(),
            ssh_host: Some("goodbox.ts.net".into()),
            ssh_port: Some(22),
            ssh_user: Some("alice".into()),
            ssh_target: None,
            ssh_socket: None,
            ssh_host_keys: Vec::new(),
            tailnet_url: Some("wss://goodbox.ts.net/v1/connect".into()),
            plain_urls: Vec::new(),
            daemon_id: None,
            icon: None,
            forward_links: false,
            enabled: true,
            rev: 1,
            updated_at_ms: 100,
            writer_id: "local".into(),
            deleted: false,
        };
        let mut local_seed = [0u8; 32];
        local_seed[31] = 33;
        let local_patch_sk = SigningKey::from_slice(&local_seed).unwrap();
        let patch = sign_patch_with(&local_patch_sk, store.book_id(), 0, vec![rec.clone()]);
        let mut foreign_book = store.apply_patch(patch, true).unwrap().0;
        let batch = store.take_dirty_write_batch().unwrap().unwrap();
        write_batch(&batch).unwrap();
        store.mark_batch_flushed(&batch);

        // 1. Tamper a record field without re-signing -> must NOT be trusted or re-signed!
        let mut tampered = foreign_book.clone();
        tampered.records[0].name = "evil-tampered".into();
        std::fs::write(
            state_dir.join(BOOK_FILE),
            serde_json::to_vec(&tampered).unwrap(),
        )
        .unwrap();
        let reloaded = HostBookStore::try_load(&state_dir).unwrap();
        assert!(
            reloaded.signed_book().unwrap().records.is_empty(),
            "tampered host_book.json must be rejected rather than re-signed"
        );

        // 2. Sign with a different (foreign) P-256 key -> must NOT be trusted or re-signed!
        let mut seed = [0u8; 32];
        seed[31] = 77;
        let foreign_sk = SigningKey::from_slice(&seed).unwrap();
        foreign_book.signing_pubkey = signing_key_to_sec1_b64(&foreign_sk);
        let canonical = canonical_host_book_bytes(&foreign_book).unwrap();
        let sig: Signature = foreign_sk.sign(&canonical);
        foreign_book.signature = STANDARD.encode(sig.to_bytes());
        std::fs::write(
            state_dir.join(BOOK_FILE),
            serde_json::to_vec(&foreign_book).unwrap(),
        )
        .unwrap();
        let reloaded2 = HostBookStore::try_load(&state_dir).unwrap();
        assert!(
            reloaded2.signed_book().unwrap().records.is_empty(),
            "foreign-signed host_book.json must be rejected rather than re-signed"
        );

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn resolve_mac_remotes_excludes_iroh_only_remotes_from_legacy_host_book() {
        let endpoint_id =
            "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6".to_owned();
        let remotes = vec![
            RemoteConfig {
                name: "iroh-only".into(),
                iroh: Some(thurm_config::IrohRemoteTarget {
                    endpoint_id: endpoint_id.clone(),
                    relay_url: Some("https://relay.example.com".into()),
                }),
                ..Default::default()
            },
            RemoteConfig {
                name: "dual-route".into(),
                tailnet: Some("wss://dual.tail1234.ts.net/v1/connect".into()),
                iroh: Some(thurm_config::IrohRemoteTarget {
                    endpoint_id,
                    relay_url: None,
                }),
                ..Default::default()
            },
        ];

        let resolved = resolve_mac_remotes(&remotes, "local-book-id");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "dual-route");
        assert_eq!(
            resolved[0].tailnet_url.as_deref(),
            Some("wss://dual.tail1234.ts.net/v1/connect")
        );
    }
}
