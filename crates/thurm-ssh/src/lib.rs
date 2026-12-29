//! An ssh client inside the app, for the iOS app, which cannot run the system `ssh`.
//!
//! One [`Session`] per host. Remote scripts run on exec channels ([`RemoteExec`], the same
//! probe and daemon start as the desktop's tunnels), and the daemon's socket is reached
//! through a `direct-streamlocal@openssh.com` channel relayed to one end of a
//! [`UnixStream::pair`], whose other end goes to [`thurm_client::Client::from_stream`].
//!
//! The only key is the device's ([`DeviceKey`], a P-256 key in the Secure Enclave): signing is
//! done by the app, never here. Host keys are pinned (SHA-256 fingerprints from pairing, or
//! trusted by the user on first sight for a host added by hand: [`SessionError`]).
//!
//! A host without Thurm gets interactive shells on session channels ([`Session::open_shell`]).

use std::borrow::Cow;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::compression;
use russh::keys::ssh_key::Algorithm;
use russh::keys::ssh_key::public::{EcdsaPublicKey, KeyData};
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{ChannelMsg, Disconnect, MethodKind, MethodSet, Preferred};
use thurm_client::{Client, ClientError};
use thurm_proto::Event;
use thurm_remote::{HostInfo, RemoteExec, SshError};
use tokio::sync::mpsc;

/// The device's ssh key. The private half never leaves the app's keystore.
pub trait DeviceKey: Send + Sync + 'static {
    /// The public key as an uncompressed SEC1 point (65 bytes, CryptoKit's
    /// `x963Representation`).
    fn public_sec1(&self) -> Vec<u8>;
    /// ECDSA P-256 / SHA-256 signature of `data` as `r || s` (64 bytes, CryptoKit's
    /// `rawRepresentation`). May ask the user (Face ID).
    fn sign(&self, data: &[u8]) -> Result<Vec<u8>, String>;
}

/// A paired host.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// The host keys from pairing, as `SHA256:<base64>` fingerprints (`ssh-keygen -lf`).
    pub host_keys: Vec<String>,
    /// The daemon's socket there; the host's default when unset.
    #[serde(default)]
    pub socket: Option<String>,
    /// Allow Tailscale SSH keyless (`none`) and interactive `https://` check-URL approval.
    /// Defaults to `false` so managed hosts keep the device key mandatory unless opted in.
    #[serde(default)]
    pub allow_tailscale_ssh: bool,
    /// Optional SSH transport compression override (`Some(true)` enables delayed zlib and omits
    /// `CAP_DEFLATE`/`CAP_DEFLATE_V2`; `None`/`Some(false)` keeps SSH transport uncompressed).
    #[serde(default)]
    pub ssh_compression: Option<bool>,
    /// Optional WireGuard tunnel config (`conf` or structured fields) for dialing over `thurm-wg`.
    #[serde(default)]
    pub wireguard: Option<thurm_remote::wireguard::WireGuardSpec>,
}

/// The device's public key in `authorized_keys` form, for pairing.
pub fn authorized_key(key: &dyn DeviceKey, comment: &str) -> Result<String, SshError> {
    let mut public = public_key(key)?;
    public.set_comment(comment);
    public
        .to_openssh()
        .map_err(|e| SshError::Attention(format!("device key: {e}")))
}

fn public_key(key: &dyn DeviceKey) -> Result<PublicKey, SshError> {
    let point = EcdsaPublicKey::from_sec1_bytes(&key.public_sec1())
        .map_err(|e| SshError::Attention(format!("device key: {e}")))?;
    Ok(PublicKey::new(KeyData::Ecdsa(point), ""))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostKeyRejection {
    Mismatch(String),
    UnsupportedCertificate,
}

struct Handler {
    pinned: Vec<String>,
    /// Why the host key was rejected when `check_server_key` returned `Ok(false)`.
    rejection: Arc<std::sync::Mutex<Option<HostKeyRejection>>>,
    /// Authentication banners received from the server before/during userauth.
    auth_banners: Arc<std::sync::Mutex<Vec<String>>>,
}

impl client::Handler for Handler {
    type Error = russh::Error;

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        self.auth_banners.lock().unwrap().push(banner.to_owned());
        Ok(())
    }

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            *self.rejection.lock().unwrap() = Some(HostKeyRejection::UnsupportedCertificate);
            return Ok(false);
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let known = self.pinned.contains(&fingerprint);
        if !known {
            *self.rejection.lock().unwrap() = Some(HostKeyRejection::Mismatch(fingerprint));
        }
        Ok(known)
    }
}

/// Signs with the [`DeviceKey`] the way an ssh agent would: the request data followed by the
/// signature blob.
struct Signer(Arc<dyn DeviceKey>);

#[derive(Debug)]
struct SignError(String);

impl From<russh::SendError> for SignError {
    fn from(e: russh::SendError) -> Self {
        SignError(e.to_string())
    }
}

impl russh::Signer for Signer {
    type Error = SignError;

    fn auth_sign(
        &mut self,
        _key: &russh::keys::agent::AgentIdentity,
        _hash_alg: Option<HashAlg>,
        to_sign: Vec<u8>,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send {
        let key = self.0.clone();
        async move {
            let raw = tokio::task::spawn_blocking(move || key.sign(&to_sign).map(|s| (to_sign, s)))
                .await
                .map_err(|e| SignError(e.to_string()))?;
            let (mut data, sig) = raw.map_err(SignError)?;
            append_signature(&mut data, &sig).map_err(SignError)?;
            Ok(data)
        }
    }
}

/// `string(signature)` where the signature is `string("ecdsa-sha2-nistp256")` followed by
/// `string(mpint r || mpint s)` (RFC 5656 §3.1.2).
fn append_signature(data: &mut Vec<u8>, raw: &[u8]) -> Result<(), String> {
    if raw.len() != 64 {
        return Err(format!(
            "the device key returned a {}-byte signature",
            raw.len()
        ));
    }
    let mut rs = Vec::with_capacity(74);
    put_mpint(&mut rs, &raw[..32]);
    put_mpint(&mut rs, &raw[32..]);
    let mut blob = Vec::with_capacity(rs.len() + 31);
    put_string(&mut blob, b"ecdsa-sha2-nistp256");
    put_string(&mut blob, &rs);
    put_string(data, &blob);
    Ok(())
}

fn put_string(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(&(s.len() as u32).to_be_bytes());
    out.extend_from_slice(s);
}

/// A non-negative SSH mpint: no leading zero bytes, but one when the top bit is set.
fn put_mpint(out: &mut Vec<u8>, n: &[u8]) {
    let n = &n[n.iter().position(|&b| b != 0).unwrap_or(n.len())..];
    let pad = n.first().is_some_and(|&b| b & 0x80 != 0);
    out.extend_from_slice(&((n.len() + usize::from(pad)) as u32).to_be_bytes());
    if pad {
        out.push(0);
    }
    out.extend_from_slice(n);
}

fn client_preferred_for(ssh_compression: bool) -> Preferred {
    Preferred {
        // Post-auth delayed compression only (`zlib@openssh.com`); omit pre-auth `ZLIB_LEGACY`.
        // When `CAP_DEFLATE` is active on the inner protocol stream, disable SSH transport
        // compression to avoid double-compressing frames.
        compression: if ssh_compression {
            Cow::Borrowed(&[compression::ZLIB, compression::NONE])
        } else {
            Cow::Borrowed(&[compression::NONE])
        },
        ..Preferred::DEFAULT
    }
}

#[cfg(test)]
fn client_preferred() -> Preferred {
    client_preferred_for(true)
}

fn client_config(ssh_compression: bool) -> client::Config {
    let mut config = client::Config::default();
    config.keepalive_interval = Some(Duration::from_secs(15));
    config.keepalive_max = 3;
    config.nodelay = true;
    // Our order wins negotiation: delayed zlib where the server has it, else none.
    config.preferred = client_preferred_for(ssh_compression);
    config
}

/// Hard cap on buffered remote command output in [`Session::exec`] and [`Session::run`].
const MAX_EXEC_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum rounds for `keyboard-interactive` authentication.
const MAX_KBI_ROUNDS: usize = 8;
/// Maximum SSH agent identities attempted per connection.
#[cfg(all(unix, not(target_os = "ios")))]
const MAX_AGENT_IDENTITIES: usize = 32;
/// Timeout for connecting to and listing identities from a local SSH agent Unix socket.
#[cfg(all(unix, not(target_os = "ios")))]
const AGENT_IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Default timeout while waiting for an interactive Tailscale SSH check-URL browser approval.
const CHECK_APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Default)]
struct CancelState {
    cancelled: AtomicBool,
    notify: tokio::sync::Notify,
}

/// Thread-safe, non-blocking cancellation signal for SSH connection and authentication.
#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<CancelState>,
}

impl CancelToken {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        loop {
            let notified = self.inner.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

fn zeroize_slice(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `bytes` is exclusively borrowed; volatile zeroing prevents dead-store removal.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// UTF-8 secret string zeroized on drop and redacted in [`Debug`].
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(s: String) -> Self {
        Self(s)
    }

    pub fn from_utf8(bytes: &[u8]) -> Result<Self, std::str::Utf8Error> {
        let s = std::str::from_utf8(bytes)?;
        Ok(Self(s.to_owned()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        // SAFETY: `self.0` is exclusively owned in `drop`; overwriting its buffer before freeing
        // preserves UTF-8 validity (all zeroes are valid ASCII).
        let bytes = unsafe { self.0.as_bytes_mut() };
        zeroize_slice(bytes);
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Secret byte buffer zeroized on drop and redacted in [`Debug`].
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize_slice(&mut self.0);
    }
}

impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Interactive prompt category passed to [`AuthCallback::on_prompt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Password,
    KeyboardInteractive,
    Passphrase,
}

impl PromptKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PromptKind::Password => "password",
            PromptKind::KeyboardInteractive => "keyboard_interactive",
            PromptKind::Passphrase => "passphrase",
        }
    }
}

/// Single prompt line inside [`PromptRequest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptItem {
    pub prompt: String,
    pub echo: bool,
}

/// Interactive authentication request passed to [`AuthCallback::on_prompt`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptRequest {
    pub kind: PromptKind,
    pub name: String,
    pub instructions: String,
    pub prompts: Vec<PromptItem>,
}

/// Result of [`AuthCallback::on_prompt`].
#[derive(Debug)]
pub enum PromptOutcome {
    /// The callback does not support interactive prompting (for example, an
    /// `on_check_url`-only handler); proceed as if no prompt callback were present.
    Unsupported,
    /// Interactive prompting was presented to the user and cancelled.
    Cancelled,
    /// Interactive prompting succeeded with answers matching `request.prompts.len()`.
    Answered(Vec<SecretString>),
}

/// Interactive authentication callbacks for [`AuthOptions`] and [`DirectAuth`].
pub trait AuthCallback: Send + Sync + 'static {
    /// Whether this callback handles Tailscale SSH `https://` check-URL notifications.
    fn supports_check_url(&self) -> bool {
        true
    }

    /// Non-blocking notification invoked when Tailscale SSH supplies a validated `https://`
    /// check/approval URL while the SSH session stays open awaiting approval.
    fn on_check_url(&self, _url: &str) {}

    /// Whether this callback handles synchronous interactive prompts via [`Self::on_prompt`].
    fn supports_prompt(&self) -> bool {
        false
    }

    /// Synchronous interactive prompt called on a background connect thread for password,
    /// `keyboard-interactive`, or encrypted-key passphrase prompts.
    fn on_prompt(&self, _request: PromptRequest) -> PromptOutcome {
        PromptOutcome::Unsupported
    }
}

/// Authentication configuration for [`Session::connect_checked_with_auth`] and
/// [`connect_with_auth`]. Managed `.ssh` hosts do not accept passwords or imported PEM keys.
#[derive(Clone, Default)]
pub struct AuthOptions {
    pub device_key: Option<Arc<dyn DeviceKey>>,
    pub allow_tailscale_ssh: bool,
    pub skip_device_key: bool,
    pub callback: Option<Arc<dyn AuthCallback>>,
    pub cancel: Option<Arc<CancelToken>>,
    pub check_timeout: Option<Duration>,
}

impl std::fmt::Debug for AuthOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthOptions")
            .field("has_device_key", &self.device_key.is_some())
            .field("allow_tailscale_ssh", &self.allow_tailscale_ssh)
            .field("skip_device_key", &self.skip_device_key)
            .field("has_callback", &self.callback.is_some())
            .field("has_cancel", &self.cancel.is_some())
            .field("check_timeout", &self.check_timeout)
            .finish()
    }
}

/// Direct-host authentication credentials (never accepted on managed `.ssh` hosts).
#[derive(Clone, Default)]
pub struct DirectAuth {
    pub base: AuthOptions,
    pub password: Option<SecretString>,
    pub private_key: Option<Arc<PrivateKey>>,
    pub private_key_pem: Option<SecretBytes>,
    pub key_passphrase: Option<SecretString>,
    pub agent_socket: Option<std::path::PathBuf>,
}

impl From<AuthOptions> for DirectAuth {
    fn from(base: AuthOptions) -> Self {
        Self {
            base,
            ..Default::default()
        }
    }
}

impl std::fmt::Debug for DirectAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectAuth")
            .field("base", &self.base)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field(
                "private_key",
                &self
                    .private_key
                    .as_ref()
                    .map(|k| k.public_key().fingerprint(HashAlg::Sha256).to_string()),
            )
            .field(
                "private_key_pem",
                &self.private_key_pem.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "key_passphrase",
                &self.key_passphrase.as_ref().map(|_| "[REDACTED]"),
            )
            .field("agent_socket", &self.agent_socket)
            .finish()
    }
}

/// Host key summary returned by [`Session::probe_host_key`] during KEX without userauth.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HostKeyProbe {
    pub algorithm: String,
    pub fingerprint: String,
}

#[cfg(all(unix, not(target_os = "ios")))]
enum AgentOutcome {
    Authenticated,
    NotAccepted,
    Unavailable(String),
}

#[cfg(all(unix, not(target_os = "ios")))]
fn verify_local_agent_socket(path: &std::path::Path) -> Result<std::path::PathBuf, SessionError> {
    use thurm_config::{SshAgentError, verify_ssh_agent_socket};

    verify_ssh_agent_socket(path).map_err(|e| match e {
        SshAgentError::Unsafe { .. } | SshAgentError::InvalidPath(_) => {
            SessionError::UnsafeAgentSocket(e.to_string())
        }
        SshAgentError::NotFound { message, .. } | SshAgentError::NotConfigured(message) => {
            SessionError::AgentUnavailable(message)
        }
    })
}

/// Public metadata extracted from a validated Ed25519 or ECDSA private key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivateKeyInfo {
    pub algorithm: String,
    pub fingerprint: String,
    pub public_key: String,
}

/// Why parsing or validating a user-supplied private key failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrivateKeyError {
    PassphraseRequired,
    BadPassphrase,
    UnsupportedKey(String),
    InvalidKey(String),
}

impl PrivateKeyError {
    pub fn kind(&self) -> &'static str {
        match self {
            PrivateKeyError::PassphraseRequired => "passphrase_required",
            PrivateKeyError::BadPassphrase => "bad_passphrase",
            PrivateKeyError::UnsupportedKey(_) => "unsupported_key",
            PrivateKeyError::InvalidKey(_) => "invalid_key",
        }
    }
}

impl std::fmt::Display for PrivateKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrivateKeyError::PassphraseRequired => {
                f.write_str("private key is encrypted and requires a passphrase")
            }
            PrivateKeyError::BadPassphrase => f.write_str("incorrect private key passphrase"),
            PrivateKeyError::UnsupportedKey(m) | PrivateKeyError::InvalidKey(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for PrivateKeyError {}

impl From<PrivateKeyError> for SessionError {
    fn from(e: PrivateKeyError) -> Self {
        match e {
            PrivateKeyError::PassphraseRequired => SessionError::PassphraseRequired,
            PrivateKeyError::BadPassphrase => SessionError::BadPassphrase,
            PrivateKeyError::UnsupportedKey(m) => SessionError::UnsupportedKey(m),
            PrivateKeyError::InvalidKey(m) => SessionError::InvalidKey(m),
        }
    }
}

fn pem_looks_encrypted(pem: &str) -> bool {
    if pem.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----") || pem.contains("Proc-Type: 4,ENCRYPTED")
    {
        return true;
    }
    if pem.trim_start().starts_with("PuTTY-User-Key-File-") {
        return pem
            .lines()
            .find_map(|l| l.strip_prefix("Encryption:"))
            .is_some_and(|enc| enc.trim() != "none");
    }
    if let Ok(pk) = PrivateKey::from_openssh(pem.as_bytes()) {
        return pk.is_encrypted();
    }
    false
}

fn decode_supported_private_key(
    pem: &[u8],
    passphrase: Option<&[u8]>,
) -> Result<PrivateKey, PrivateKeyError> {
    let pem_str = std::str::from_utf8(pem)
        .map_err(|_| PrivateKeyError::InvalidKey("private key must be UTF-8 PEM".into()))?;
    if pem_str.trim().is_empty() {
        return Err(PrivateKeyError::InvalidKey("empty private key".into()));
    }
    let pass_secret = match passphrase {
        Some(p) => Some(
            SecretString::from_utf8(p)
                .map_err(|_| PrivateKeyError::BadPassphrase)?,
        ),
        None => None,
    };
    let pass_opt = pass_secret.as_ref().map(SecretString::expose);
    let encrypted = pem_looks_encrypted(pem_str);

    let decoded = match russh::keys::decode_secret_key(pem_str, pass_opt) {
        Ok(pk) => Ok(pk),
        Err(first_err) => {
            if pass_opt.is_some() && !encrypted {
                // Unencrypted PKCS#8 keys reject `Some(passphrase)` in russh::keys; retry with `None`.
                russh::keys::decode_secret_key(pem_str, None).map_err(|_| first_err)
            } else {
                Err(first_err)
            }
        }
    };

    let pk = match decoded {
        Ok(pk) => pk,
        Err(russh::keys::Error::UnsupportedKeyType {
            key_type_string, ..
        }) => {
            return Err(PrivateKeyError::UnsupportedKey(format!(
                "unsupported SSH key type: {key_type_string}"
            )));
        }
        Err(russh::keys::Error::UnknownAlgorithm(oid)) => {
            return Err(PrivateKeyError::UnsupportedKey(format!(
                "unsupported SSH key algorithm: {oid}"
            )));
        }
        Err(russh::keys::Error::KeyIsEncrypted) => {
            return Err(if pass_opt.is_none() {
                PrivateKeyError::PassphraseRequired
            } else {
                PrivateKeyError::BadPassphrase
            });
        }
        Err(e) => {
            if encrypted {
                return Err(if pass_opt.is_none() {
                    PrivateKeyError::PassphraseRequired
                } else {
                    PrivateKeyError::BadPassphrase
                });
            }
            return Err(PrivateKeyError::InvalidKey(format!(
                "invalid private key: {e}"
            )));
        }
    };

    match pk.algorithm() {
        Algorithm::Ed25519 | Algorithm::Ecdsa { .. } => Ok(pk),
        other => Err(PrivateKeyError::UnsupportedKey(format!(
            "unsupported SSH key algorithm: {other} (Ed25519 and ECDSA are supported)"
        ))),
    }
}

/// Validates and inspects a user-supplied Ed25519 or ECDSA private key (OpenSSH / PEM / PKCS#8).
pub fn inspect_private_key(
    pem: &[u8],
    passphrase: Option<&[u8]>,
) -> Result<PrivateKeyInfo, PrivateKeyError> {
    let pk = decode_supported_private_key(pem, passphrase)?;
    let pub_key = pk.public_key();
    let public_key = pub_key
        .to_openssh()
        .map_err(|e| PrivateKeyError::InvalidKey(format!("public key encoding failed: {e}")))?;
    Ok(PrivateKeyInfo {
        algorithm: pk.algorithm().as_str().to_owned(),
        fingerprint: pub_key.fingerprint(HashAlg::Sha256).to_string(),
        public_key,
    })
}

/// Parses and optionally prompts for a passphrase to unlock an imported Direct private key.
pub fn resolve_direct_private_key(
    pem: &[u8],
    passphrase: Option<&[u8]>,
    callback: Option<&dyn AuthCallback>,
) -> Result<Arc<PrivateKey>, SessionError> {
    match decode_supported_private_key(pem, passphrase) {
        Ok(pk) => Ok(Arc::new(pk)),
        Err(PrivateKeyError::PassphraseRequired) => {
            let Some(cb) = callback.filter(|cb| cb.supports_prompt()) else {
                return Err(SessionError::PassphraseRequired);
            };
            match cb.on_prompt(PromptRequest {
                kind: PromptKind::Passphrase,
                name: "SSH Private Key".into(),
                instructions: "Enter the passphrase for your private key.".into(),
                prompts: vec![PromptItem {
                    prompt: "Passphrase".into(),
                    echo: false,
                }],
            }) {
                PromptOutcome::Unsupported => Err(SessionError::PassphraseRequired),
                PromptOutcome::Cancelled => Err(SessionError::AuthCancelled),
                PromptOutcome::Answered(mut answers) => {
                    let Some(answer) = answers.pop() else {
                        return Err(SessionError::AuthCancelled);
                    };
                    let pk = decode_supported_private_key(pem, Some(answer.expose().as_bytes()))?;
                    Ok(Arc::new(pk))
                }
            }
        }
        Err(e) => Err(e.into()),
    }
}

/// Like [`resolve_direct_private_key`], honoring `cancel` and `timeout` while prompting.
pub fn resolve_direct_private_key_with_cancel(
    pem: &[u8],
    passphrase: Option<&[u8]>,
    callback: Option<Arc<dyn AuthCallback>>,
    cancel: Option<&CancelToken>,
    timeout: Duration,
) -> Result<Arc<PrivateKey>, SessionError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(SessionError::AuthCancelled);
    }
    match decode_supported_private_key(pem, passphrase) {
        Ok(pk) => Ok(Arc::new(pk)),
        Err(PrivateKeyError::PassphraseRequired) => {
            if callback.as_ref().is_none_or(|cb| !cb.supports_prompt()) {
                return Err(SessionError::PassphraseRequired);
            }
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("thurm-ssh-key")
                .enable_all()
                .build()
                .map_err(|e| SshError::Attention(format!("ssh runtime: {e}")))?;
            let res = rt.block_on(resolve_direct_private_key_async(
                pem, passphrase, callback, cancel, timeout,
            ));
            if res.is_err() {
                rt.shutdown_background();
            }
            res
        }
        Err(e) => Err(e.into()),
    }
}

async fn resolve_direct_private_key_async(
    pem: &[u8],
    passphrase: Option<&[u8]>,
    callback: Option<Arc<dyn AuthCallback>>,
    cancel: Option<&CancelToken>,
    timeout: Duration,
) -> Result<Arc<PrivateKey>, SessionError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(SessionError::AuthCancelled);
    }
    match decode_supported_private_key(pem, passphrase) {
        Ok(pk) => Ok(Arc::new(pk)),
        Err(PrivateKeyError::PassphraseRequired) => {
            let Some(cb) = callback.filter(|cb| cb.supports_prompt()) else {
                return Err(SessionError::PassphraseRequired);
            };
            let prompt_res = await_cancellable(
                tokio::time::timeout(
                    timeout,
                    tokio::task::spawn_blocking(move || {
                        cb.on_prompt(PromptRequest {
                            kind: PromptKind::Passphrase,
                            name: "SSH Private Key".into(),
                            instructions: "Enter the passphrase for your private key.".into(),
                            prompts: vec![PromptItem {
                                prompt: "Passphrase".into(),
                                echo: false,
                            }],
                        })
                    }),
                ),
                cancel,
            )
            .await?
            .map_err(|_| {
                SshError::Transient("ssh: private key passphrase prompt timed out".into())
            })?
            .map_err(|e| SshError::Attention(format!("ssh: prompt: {e}")))?;
            match prompt_res {
                PromptOutcome::Unsupported => Err(SessionError::PassphraseRequired),
                PromptOutcome::Cancelled => Err(SessionError::AuthCancelled),
                PromptOutcome::Answered(mut answers) => {
                    let Some(answer) = answers.pop() else {
                        return Err(SessionError::AuthCancelled);
                    };
                    let pk = decode_supported_private_key(pem, Some(answer.expose().as_bytes()))?;
                    Ok(Arc::new(pk))
                }
            }
        }
        Err(e) => Err(e.into()),
    }
}

fn trim_trailing_url_wrappers(mut s: &str) -> &str {
    loop {
        let before = s;
        s = s.trim_end_matches(['.', ',', ';', '!', '>', '"', '\'', ')']);
        while s.ends_with(']')
            && s.bytes().filter(|&b| b == b']').count()
                > s.bytes().filter(|&b| b == b'[').count()
        {
            s = &s[..s.len() - 1];
        }
        if s.len() == before.len() {
            return s;
        }
    }
}

/// Extracts and validates the first `https://` URL in `text`.
///
/// Strictly requires `https://`, a non-empty host without userinfo, and no whitespace or
/// ASCII control characters (rejecting `http://`, `javascript:`, `file://`, `thurm://`, etc.).
pub fn extract_https_check_url(text: &str) -> Option<String> {
    for raw in text.split_whitespace() {
        let trimmed_start = raw.trim_start_matches(['(', '[', '<', '"', '\'']);
        if !trimmed_start.starts_with("https://") {
            continue;
        }
        let candidate = trim_trailing_url_wrappers(trimmed_start);
        if let Some(valid) = validate_https_url(candidate) {
            return Some(valid);
        }
    }
    None
}

fn validate_https_url(candidate: &str) -> Option<String> {
    if candidate.is_empty() || candidate.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let rest = candidate.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if let Some(after_open) = authority.strip_prefix('[') {
        let (inside, tail) = after_open.split_once(']')?;
        if inside.is_empty() {
            return None;
        }
        if let Some(port) = tail.strip_prefix(':') {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        } else if !tail.is_empty() {
            return None;
        }
        inside
    } else if let Some((h, port)) = authority.split_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        h
    } else {
        authority
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
    {
        return None;
    }
    Some(candidate.to_owned())
}

async fn await_cancellable<T>(
    fut: impl Future<Output = T>,
    cancel: Option<&CancelToken>,
) -> Result<T, SessionError> {
    if let Some(token) = cancel {
        if token.is_cancelled() {
            return Err(SessionError::AuthCancelled);
        }
        tokio::select! {
            biased;
            _ = token.cancelled() => Err(SessionError::AuthCancelled),
            res = fut => Ok(res),
        }
    } else {
        Ok(fut.await)
    }
}

enum ConnectTransport {
    Tcp((String, u16)),
    Fd(OwnedFd),
    Stream(thurm_remote::wireguard::BoxedAsyncStream),
    Wg {
        tunnel: Arc<thurm_wg::WgTunnel>,
        host: String,
        port: u16,
    },
    WgSpec {
        spec: thurm_remote::wireguard::WireGuardSpec,
        host: String,
        port: u16,
    },
}

struct HandshakeContext<'a> {
    timeout: Duration,
    cancel: Option<&'a CancelToken>,
    rejection: &'a std::sync::Mutex<Option<HostKeyRejection>>,
    pinned_any: bool,
    evict_wg_pool_on_handshake_failure: bool,
}

/// A connected, authenticated ssh session. Blocking API; the session runs on its own runtime.
pub struct Session {
    rt: Option<tokio::runtime::Runtime>,
    handle: Handle<Handler>,
    _wg_tunnel: Option<Arc<thurm_wg::WgTunnel>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            // Never block teardown on stalled/half-open background tasks, and never panic if
            // dropped from a Tokio worker thread.
            rt.shutdown_background();
        }
    }
}

impl Session {
    fn runtime(&self) -> &tokio::runtime::Runtime {
        self.rt.as_ref().expect("session runtime active until drop")
    }

    /// The underlying userspace WireGuard tunnel backing this session, if connected over WireGuard.
    pub fn wg_tunnel(&self) -> Option<&Arc<thurm_wg::WgTunnel>> {
        self._wg_tunnel.as_ref()
    }
    /// Connecting and authenticating (a Face ID prompt included) each get `timeout`.
    pub fn connect(
        target: &Target,
        key: Arc<dyn DeviceKey>,
        timeout: Duration,
    ) -> Result<Session, SshError> {
        Session::connect_checked(target, key, timeout).map_err(SessionError::into_ssh)
    }

    /// [`Session::connect`], telling apart the failures a host added by hand needs the user for:
    /// a host key not yet trusted, one that changed, an unsupported host certificate, and the
    /// device key not authorized there.
    pub fn connect_checked(
        target: &Target,
        key: Arc<dyn DeviceKey>,
        timeout: Duration,
    ) -> Result<Session, SessionError> {
        Self::connect_checked_with(target, key, timeout, true)
    }

    /// Like [`Session::connect_checked`], with explicit control over SSH transport compression.
    pub fn connect_checked_with(
        target: &Target,
        key: Arc<dyn DeviceKey>,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError> {
        let auth = AuthOptions {
            device_key: Some(key),
            allow_tailscale_ssh: target.allow_tailscale_ssh,
            ..Default::default()
        };
        Self::connect_checked_with_auth(target, auth, timeout, ssh_compression)
    }

    fn transport_for(target: &Target) -> ConnectTransport {
        match &target.wireguard {
            Some(spec) => ConnectTransport::WgSpec {
                spec: spec.clone(),
                host: target.host.clone(),
                port: target.port,
            },
            None => ConnectTransport::Tcp((target.host.clone(), target.port)),
        }
    }

    /// Like [`Session::connect_checked_with`], with explicit authentication options (Tailscale SSH
    /// `none`/check-URL approval and cancellation).
    pub fn connect_checked_with_auth(
        target: &Target,
        auth: AuthOptions,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError> {
        Self::connect_transport(
            Self::transport_for(target),
            target,
            DirectAuth {
                base: auth,
                ..Default::default()
            },
            false,
            timeout,
            ssh_compression,
        )
    }

    /// Direct-host connect supporting password, `keyboard-interactive`, and imported keys.
    pub fn connect_direct_with(
        target: &Target,
        auth: DirectAuth,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError> {
        Self::connect_transport(
            Self::transport_for(target),
            target,
            auth,
            true,
            timeout,
            ssh_compression,
        )
    }

    /// Probes the server's SSH host key during KEX without running user authentication.
    pub fn probe_host_key(
        target: &Target,
        timeout: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<HostKeyProbe, SessionError> {
        Self::probe_transport(Self::transport_for(target), target, timeout, cancel)
    }

    /// Probes the server's SSH host key at an already-resolved socket address without running user
    /// authentication.
    pub fn probe_host_key_addr(
        addr: std::net::SocketAddr,
        target: &Target,
        timeout: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<HostKeyProbe, SessionError> {
        Self::probe_transport(
            ConnectTransport::Tcp((addr.ip().to_string(), addr.port())),
            target,
            timeout,
            cancel,
        )
    }

    /// Probes the server's SSH host key over an already-connected async stream without running
    /// user authentication.
    pub fn probe_host_key_stream<S>(
        stream: S,
        target: &Target,
        timeout: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<HostKeyProbe, SessionError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        Self::probe_transport(
            ConnectTransport::Stream(Box::new(stream)),
            target,
            timeout,
            cancel,
        )
    }

    /// Like [`Session::connect_checked_with_auth`], over an already-connected async stream.
    pub fn connect_stream_checked_with_auth<S>(
        stream: S,
        target: &Target,
        auth: AuthOptions,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_transport(
            ConnectTransport::Stream(Box::new(stream)),
            target,
            DirectAuth {
                base: auth,
                ..Default::default()
            },
            false,
            timeout,
            ssh_compression,
        )
    }

    /// Direct-host connect over an already-connected async stream.
    pub fn connect_direct_stream_with<S>(
        stream: S,
        target: &Target,
        auth: DirectAuth,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_transport(
            ConnectTransport::Stream(Box::new(stream)),
            target,
            auth,
            true,
            timeout,
            ssh_compression,
        )
    }

    /// Like [`Session::connect_checked_with_auth`], dialing `target.host:target.port` through an
    /// active [`thurm_wg::WgTunnel`].
    pub fn connect_wg_checked_with_auth(
        tunnel: Arc<thurm_wg::WgTunnel>,
        target: &Target,
        auth: AuthOptions,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError> {
        Self::connect_transport(
            ConnectTransport::Wg {
                tunnel,
                host: target.host.clone(),
                port: target.port,
            },
            target,
            DirectAuth {
                base: auth,
                ..Default::default()
            },
            false,
            timeout,
            ssh_compression,
        )
    }

    /// Direct-host connect dialing `target.host:target.port` through an active [`thurm_wg::WgTunnel`].
    pub fn connect_direct_wg_with(
        tunnel: Arc<thurm_wg::WgTunnel>,
        target: &Target,
        auth: DirectAuth,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError> {
        Self::connect_transport(
            ConnectTransport::Wg {
                tunnel,
                host: target.host.clone(),
                port: target.port,
            },
            target,
            auth,
            true,
            timeout,
            ssh_compression,
        )
    }

    /// Like [`Session::connect_checked`], over an already-connected stream socket `fd`.
    pub fn connect_fd_checked(
        fd: OwnedFd,
        target: &Target,
        key: Arc<dyn DeviceKey>,
        timeout: Duration,
    ) -> Result<Session, SessionError> {
        Self::connect_fd_checked_with(fd, target, key, timeout, true)
    }

    /// Like [`Session::connect_checked_with`], over an already-connected stream socket `fd`.
    pub fn connect_fd_checked_with(
        fd: OwnedFd,
        target: &Target,
        key: Arc<dyn DeviceKey>,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError> {
        let auth = AuthOptions {
            device_key: Some(key),
            allow_tailscale_ssh: target.allow_tailscale_ssh,
            ..Default::default()
        };
        Self::connect_fd_checked_with_auth(fd, target, auth, timeout, ssh_compression)
    }

    /// Like [`Session::connect_fd_checked_with`], with explicit authentication options.
    pub fn connect_fd_checked_with_auth(
        fd: OwnedFd,
        target: &Target,
        auth: AuthOptions,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError> {
        if target.wireguard.is_some() {
            return Err(SshError::Attention(
                "wireguard cannot be combined with an fd connection".into(),
            )
            .into());
        }
        Self::connect_transport(
            ConnectTransport::Fd(fd),
            target,
            DirectAuth {
                base: auth,
                ..Default::default()
            },
            false,
            timeout,
            ssh_compression,
        )
    }

    /// Direct-host connect over an already-connected stream socket `fd`.
    pub fn connect_direct_fd_with(
        fd: OwnedFd,
        target: &Target,
        auth: DirectAuth,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError> {
        if target.wireguard.is_some() {
            return Err(SshError::Attention(
                "wireguard cannot be combined with an fd connection".into(),
            )
            .into());
        }
        Self::connect_transport(
            ConnectTransport::Fd(fd),
            target,
            auth,
            true,
            timeout,
            ssh_compression,
        )
    }

    async fn await_handshake<H: client::Handler<Error = russh::Error>>(
        fut: impl Future<Output = Result<Handle<H>, russh::Error>>,
        timeout: Duration,
        cancel: Option<&CancelToken>,
        rejection: &std::sync::Mutex<Option<HostKeyRejection>>,
        pinned_any: bool,
    ) -> Result<Handle<H>, SessionError> {
        match await_cancellable(tokio::time::timeout(timeout, fut), cancel).await? {
            Err(_) => Err(SshError::Transient("ssh: connection timed out".into()).into()),
            Ok(Err(e)) => {
                if let Some(reason) = rejection.lock().unwrap().take() {
                    return Err(match reason {
                        HostKeyRejection::UnsupportedCertificate => {
                            SessionError::UnsupportedHostCertificate
                        }
                        HostKeyRejection::Mismatch(seen) if pinned_any => {
                            SessionError::HostKeyChanged(seen)
                        }
                        HostKeyRejection::Mismatch(seen) => SessionError::UnknownHostKey(seen),
                    });
                }
                if let russh::Error::NoCommonAlgo {
                    kind: russh::AlgorithmKind::Key,
                    theirs,
                    ..
                } = &e
                {
                    return Err(SessionError::UnsupportedHostKey(format!(
                        "host offered unsupported key algorithms ({}); Ed25519 or ECDSA is required",
                        theirs.join(", ")
                    )));
                }
                Err(SshError::Transient(format!("ssh: {e}")).into())
            }
            Ok(Ok(h)) => Ok(h),
        }
    }

    async fn connect_transport_handle<H: client::Handler<Error = russh::Error> + Send + 'static>(
        transport: ConnectTransport,
        config: Arc<client::Config>,
        handler: H,
        ctx: HandshakeContext<'_>,
    ) -> Result<
        (
            Handle<H>,
            Option<Arc<thurm_wg::WgTunnel>>,
            Option<String>,
        ),
        SessionError,
    > {
        let HandshakeContext {
            timeout,
            cancel: cancel_ref,
            rejection,
            pinned_any,
            evict_wg_pool_on_handshake_failure,
        } = ctx;
        match transport {
            ConnectTransport::Tcp(addr) => {
                let h = Self::await_handshake(
                    client::connect(config, addr, handler),
                    timeout,
                    cancel_ref,
                    rejection,
                    pinned_any,
                )
                .await?;
                Ok((h, None, None))
            }
            ConnectTransport::Fd(fd) => {
                let socket = UnixStream::from(fd);
                socket
                    .set_nonblocking(true)
                    .map_err(|e| SshError::Transient(format!("ssh: socket: {e}")))?;
                let stream = tokio::net::UnixStream::from_std(socket)
                    .map_err(|e| SshError::Transient(format!("ssh: socket: {e}")))?;
                let h = Self::await_handshake(
                    client::connect_stream(config, stream, handler),
                    timeout,
                    cancel_ref,
                    rejection,
                    pinned_any,
                )
                .await?;
                Ok((h, None, None))
            }
            ConnectTransport::Stream(stream) => {
                let h = Self::await_handshake(
                    client::connect_stream(config, stream, handler),
                    timeout,
                    cancel_ref,
                    rejection,
                    pinned_any,
                )
                .await?;
                Ok((h, None, None))
            }
            ConnectTransport::Wg { tunnel, host, port } => {
                let keepalive = Arc::clone(&tunnel);
                let dialer = thurm_remote::wireguard::TcpDialer::WireGuard(tunnel);
                let stream = await_cancellable(dialer.connect(&host, port, timeout), cancel_ref)
                    .await?
                    .map_err(|e| match e {
                        thurm_wg::WgError::Config(_) | thurm_wg::WgError::AddressNotAllowed(_) => {
                            SshError::Attention(e.to_string())
                        }
                        other => SshError::Transient(other.to_string()),
                    })?;
                let h = Self::await_handshake(
                    client::connect_stream(config, stream, handler),
                    timeout,
                    cancel_ref,
                    rejection,
                    pinned_any,
                )
                .await?;
                Ok((h, Some(keepalive), None))
            }
            ConnectTransport::WgSpec { spec, host, port } => {
                let now = tokio::time::Instant::now();
                let deadline = now
                    .checked_add(timeout)
                    .unwrap_or_else(|| now + Duration::from_secs(86_400));
                let joined = await_cancellable(
                    tokio::time::timeout_at(
                        deadline,
                        tokio::task::spawn_blocking(move || resolve_pooled_wg(&spec)),
                    ),
                    cancel_ref,
                )
                .await?;
                let (tunnel, pool_key) = match joined {
                    Err(_) => {
                        return Err(SshError::Transient(
                            "wireguard handshake timed out".into(),
                        )
                        .into());
                    }
                    Ok(Err(e)) => {
                        return Err(SshError::Transient(format!(
                            "wireguard worker failed: {e}"
                        ))
                        .into());
                    }
                    Ok(Ok(res)) => res?,
                };
                let keepalive = Arc::clone(&tunnel);
                let dialer = thurm_remote::wireguard::TcpDialer::WireGuard(tunnel);
                let Some(rem) = deadline
                    .checked_duration_since(tokio::time::Instant::now())
                    .filter(|d| !d.is_zero())
                else {
                    return Err(SshError::Transient("wireguard connect timed out".into()).into());
                };
                let dialed = await_cancellable(dialer.connect(&host, port, rem), cancel_ref).await;
                let stream = match dialed {
                    Err(e) => return Err(e),
                    Ok(Err(e)) => {
                        let mapped = match e {
                            thurm_wg::WgError::Config(_)
                            | thurm_wg::WgError::AddressNotAllowed(_) => {
                                SshError::Attention(e.to_string())
                            }
                            other => {
                                thurm_remote::wireguard::WgPool::shared()
                                    .invalidate_if_same(&pool_key, &keepalive);
                                SshError::Transient(other.to_string())
                            }
                        };
                        return Err(mapped.into());
                    }
                    Ok(Ok(s)) => s,
                };
                let hs_rem = deadline
                    .checked_duration_since(tokio::time::Instant::now())
                    .unwrap_or(Duration::from_millis(1));
                let h = match Self::await_handshake(
                    client::connect_stream(config, stream, handler),
                    hs_rem,
                    cancel_ref,
                    rejection,
                    pinned_any,
                )
                .await
                {
                    Ok(h) => h,
                    Err(e) => {
                        if evict_wg_pool_on_handshake_failure
                            && matches!(e, SessionError::Ssh(SshError::Transient(_)))
                        {
                            thurm_remote::wireguard::WgPool::shared()
                                .invalidate_if_same(&pool_key, &keepalive);
                        }
                        return Err(e);
                    }
                };
                Ok((h, Some(keepalive), Some(pool_key)))
            }
        }
    }

    fn probe_transport(
        transport: ConnectTransport,
        target: &Target,
        timeout: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<HostKeyProbe, SessionError> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(SessionError::AuthCancelled);
        }
        struct ProbeHandler {
            seen: Arc<std::sync::Mutex<Option<Result<HostKeyProbe, SessionError>>>>,
        }
        impl client::Handler for ProbeHandler {
            type Error = russh::Error;

            async fn check_server_key(
                &mut self,
                key: &PublicKeyOrCertificate,
            ) -> Result<bool, Self::Error> {
                let outcome = match key {
                    PublicKeyOrCertificate::Certificate(_) => {
                        Err(SessionError::UnsupportedHostCertificate)
                    }
                    PublicKeyOrCertificate::PublicKey { key, .. } => {
                        if !matches!(key.algorithm(), Algorithm::Ed25519 | Algorithm::Ecdsa { .. })
                        {
                            Err(SessionError::UnsupportedHostKey(format!(
                                "unsupported SSH host key algorithm '{}'",
                                key.algorithm()
                            )))
                        } else {
                            Ok(HostKeyProbe {
                                algorithm: key.algorithm().as_str().to_owned(),
                                fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
                            })
                        }
                    }
                };
                *self.seen.lock().unwrap() = Some(outcome);
                Ok(false)
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("thurm-ssh-probe")
            .enable_all()
            .build()
            .map_err(|e| SshError::Attention(format!("ssh runtime: {e}")))?;
        let seen = Arc::new(std::sync::Mutex::new(None));
        let rejection = Arc::new(std::sync::Mutex::new(None));
        let handler = ProbeHandler { seen: seen.clone() };
        let ssh_compression = target.ssh_compression.unwrap_or(false);
        let config = Arc::new(client_config(ssh_compression));
        let res = rt.block_on(async {
            match Self::connect_transport_handle(
                transport,
                config,
                handler,
                HandshakeContext {
                    timeout,
                    cancel,
                    rejection: &rejection,
                    pinned_any: false,
                    evict_wg_pool_on_handshake_failure: false,
                },
            )
            .await
            {
                Ok((handle, _, _)) => {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(100),
                        handle.disconnect(Disconnect::ByApplication, "", "en"),
                    )
                    .await;
                    if let Some(outcome) = seen.lock().unwrap().take() {
                        outcome
                    } else {
                        Err(SshError::Transient(
                            "ssh: server did not present a host key".into(),
                        )
                        .into())
                    }
                }
                Err(e) => {
                    if let Some(outcome) = seen.lock().unwrap().take() {
                        outcome
                    } else {
                        Err(e)
                    }
                }
            }
        });
        rt.shutdown_background();
        res
    }

    fn connect_transport(
        transport: ConnectTransport,
        target: &Target,
        auth: DirectAuth,
        direct_enabled: bool,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError> {
        let base = auth.base;
        let allow_tailscale_ssh = target.allow_tailscale_ssh || base.allow_tailscale_ssh;
        if base.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err(SessionError::AuthCancelled);
        }
        if !direct_enabled
            && (auth.password.is_some()
                || auth.private_key.is_some()
                || auth.private_key_pem.is_some()
                || auth.key_passphrase.is_some()
                || auth.agent_socket.is_some())
        {
            return Err(SessionError::AuthFailed(
                "password, agent, and imported key authentication are only supported for direct hosts"
                    .into(),
            ));
        }
        let device_key = if base.skip_device_key {
            None
        } else {
            base.device_key
        };
        let public = match &device_key {
            Some(k) => Some(public_key(k.as_ref())?),
            None => None,
        };
        let mut imported_key = if direct_enabled {
            auth.private_key
        } else {
            None
        };
        let private_key_pem = if direct_enabled && imported_key.is_none() {
            auth.private_key_pem
        } else {
            None
        };
        let key_passphrase = if private_key_pem.is_some() {
            auth.key_passphrase
        } else {
            None
        };
        let agent_socket = if direct_enabled {
            auth.agent_socket
        } else {
            None
        };
        #[cfg(all(unix, not(target_os = "ios")))]
        let has_agent_socket = agent_socket.is_some();
        #[cfg(not(all(unix, not(target_os = "ios"))))]
        let has_agent_socket = false;
        let password = auth.password;
        let callback = base.callback;
        let can_prompt =
            direct_enabled && callback.as_ref().is_some_and(|cb| cb.supports_prompt());
        if !allow_tailscale_ssh
            && device_key.is_none()
            && imported_key.is_none()
            && private_key_pem.is_none()
            && !has_agent_socket
            && password.is_none()
            && !can_prompt
        {
            return Err(SshError::Attention("no device key".into()).into());
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("thurm-ssh")
            .enable_all()
            .build()
            .map_err(|e| SshError::Attention(format!("ssh runtime: {e}")))?;
        let pinned_any = !target.host_keys.is_empty();
        let rejection = Arc::new(std::sync::Mutex::new(None));
        let auth_banners = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler = Handler {
            pinned: target.host_keys.clone(),
            rejection: rejection.clone(),
            auth_banners: auth_banners.clone(),
        };
        let config = Arc::new(client_config(ssh_compression));
        let user = target.user.clone();
        let cancel = base.cancel;
        let check_timeout = base.check_timeout.unwrap_or(CHECK_APPROVAL_TIMEOUT);
        let result = rt.block_on(async move {
            let cancel_ref = cancel.as_deref();
            if imported_key.is_none()
                && let Some(pem) = &private_key_pem
            {
                imported_key = Some(
                    resolve_direct_private_key_async(
                        pem.expose(),
                        key_passphrase.as_ref().map(|p| p.expose().as_bytes()),
                        callback.clone(),
                        cancel_ref,
                        timeout,
                    )
                    .await?,
                );
            }
            let (mut handle, wg_tunnel, pooled_wg_key) = Self::connect_transport_handle(
                transport,
                config,
                handler,
                HandshakeContext {
                    timeout,
                    cancel: cancel_ref,
                    rejection: &rejection,
                    pinned_any,
                    evict_wg_pool_on_handshake_failure: true,
                },
            )
            .await?;
            if let Err(e) = Self::authenticate_session(
                &mut handle,
                &user,
                device_key,
                public,
                imported_key,
                agent_socket,
                password,
                direct_enabled,
                allow_tailscale_ssh,
                callback,
                cancel_ref,
                &auth_banners,
                timeout,
                check_timeout,
            )
            .await
            {
                if matches!(e, SessionError::Ssh(SshError::Transient(_)))
                    && let (Some(key), Some(tunnel)) = (pooled_wg_key.as_deref(), wg_tunnel.as_ref())
                {
                    thurm_remote::wireguard::WgPool::shared().invalidate_if_same(key, tunnel);
                }
                return Err(e);
            }
            Ok((handle, wg_tunnel))
        });
        match result {
            Ok((handle, wg_tunnel)) => Ok(Session {
                rt: Some(rt),
                handle,
                _wg_tunnel: wg_tunnel,
            }),
            Err(e) => {
                // Dropping the runtime would wait for a signing call that never returns.
                rt.shutdown_background();
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn authenticate_session(
        handle: &mut Handle<Handler>,
        user: &str,
        device_key: Option<Arc<dyn DeviceKey>>,
        public: Option<PublicKey>,
        imported_key: Option<Arc<PrivateKey>>,
        agent_socket: Option<std::path::PathBuf>,
        password: Option<SecretString>,
        direct_enabled: bool,
        allow_tailscale_ssh: bool,
        callback: Option<Arc<dyn AuthCallback>>,
        cancel: Option<&CancelToken>,
        auth_banners: &std::sync::Mutex<Vec<String>>,
        timeout: Duration,
        check_timeout: Duration,
    ) -> Result<(), SessionError> {
        #[cfg(not(all(unix, not(target_os = "ios"))))]
        let _ = agent_socket;
        let handles_check_url = callback.as_ref().is_some_and(|cb| cb.supports_check_url());
        let mut seen_check_url: Option<String> = None;
        let scan_banners = |seen: &mut Option<String>| -> Result<(), SessionError> {
            let banners = std::mem::take(&mut *auth_banners.lock().unwrap());
            if !allow_tailscale_ssh {
                return Ok(());
            }
            for banner in banners {
                if let Some(url) = extract_https_check_url(&banner)
                    && seen.as_deref() != Some(url.as_str())
                {
                    *seen = Some(url.clone());
                    if let Some(cb) = &callback
                        && cb.supports_check_url()
                    {
                        cb.on_check_url(&url);
                    }
                }
            }
            Ok(())
        };

        let mut remaining_methods: Option<MethodSet> = None;
        let mut imported_key_rejected = false;
        #[cfg(all(unix, not(target_os = "ios")))]
        let (mut agent_key_rejected, mut agent_unavailable): (bool, Option<String>) =
            (false, None);
        #[cfg(not(all(unix, not(target_os = "ios"))))]
        let (agent_key_rejected, agent_unavailable): (bool, Option<String>) = (false, None);
        let mut device_key_rejected = false;
        let mut password_rejected = false;

        if allow_tailscale_ssh {
            let none_res = await_cancellable(
                tokio::time::timeout(timeout, handle.authenticate_none(user)),
                cancel,
            )
            .await?;
            scan_banners(&mut seen_check_url)?;
            match none_res {
                Err(_) => {
                    return Err(
                        SshError::Transient("ssh: authentication timed out".into()).into(),
                    );
                }
                Ok(Err(russh::Error::NoAuthMethod)) => {
                    if let Some(url) = seen_check_url {
                        return Err(SessionError::TailscaleCheckRequired(url));
                    }
                    return Err(if device_key.is_some() {
                        SessionError::KeyRejected
                    } else if imported_key.is_some() {
                        SessionError::ImportedKeyRejected
                    } else {
                        SessionError::AuthFailed("no supported authentication methods".into())
                    });
                }
                Ok(Err(e)) => {
                    if let Some(url) = seen_check_url {
                        return Err(SessionError::TailscaleCheckRequired(url));
                    }
                    return Err(SshError::Transient(format!("ssh: {e}")).into());
                }
                Ok(Ok(AuthResult::Success)) => return Ok(()),
                Ok(Ok(AuthResult::Failure {
                    remaining_methods: rem,
                    ..
                })) => {
                    if rem.is_empty() || handle.is_closed() {
                        if let Some(url) = seen_check_url {
                            return Err(SessionError::TailscaleCheckRequired(url));
                        }
                        return Err(if device_key.is_some() {
                            SessionError::KeyRejected
                        } else if imported_key.is_some() {
                            SessionError::ImportedKeyRejected
                        } else {
                            SessionError::AuthFailed("no supported authentication methods".into())
                        });
                    }
                    remaining_methods = Some(rem);
                }
            }
        }

        // Try imported public key (Direct hosts only) before DeviceKey when permitted.
        if direct_enabled
            && seen_check_url.is_none()
            && !handle.is_closed()
            && remaining_methods
                .as_ref()
                .is_none_or(|rem| rem.contains(&MethodKind::PublicKey))
            && let Some(pk) = imported_key
        {
            let auth = handle.authenticate_publickey(user, PrivateKeyWithHashAlg::new(pk, None));
            let auth =
                await_cancellable(tokio::time::timeout(timeout, auth), cancel).await?;
            scan_banners(&mut seen_check_url)?;
            match auth {
                Err(_) => {
                    return Err(SshError::Transient(
                        "ssh: imported key authentication timed out".into(),
                    )
                    .into());
                }
                Ok(Err(russh::Error::NoAuthMethod | russh::Error::RecvError)) => {
                    imported_key_rejected = true;
                }
                Ok(Err(e)) => return Err(SshError::Transient(format!("ssh: {e}")).into()),
                Ok(Ok(AuthResult::Success)) => return Ok(()),
                Ok(Ok(AuthResult::Failure {
                    remaining_methods: rem,
                    ..
                })) => {
                    imported_key_rejected = true;
                    if !rem.is_empty() && !handle.is_closed() {
                        remaining_methods = Some(rem);
                    }
                }
            }
        }

        // Try local SSH agent (Direct hosts on desktop Unix) after imported_key and before DeviceKey.
        #[cfg(all(unix, not(target_os = "ios")))]
        if direct_enabled
            && seen_check_url.is_none()
            && !handle.is_closed()
            && remaining_methods
                .as_ref()
                .is_none_or(|rem| rem.contains(&MethodKind::PublicKey))
            && let Some(ref sock_path) = agent_socket
        {
            match Self::authenticate_with_agent(
                handle,
                user,
                sock_path,
                &mut remaining_methods,
                &mut agent_key_rejected,
                &mut seen_check_url,
                &scan_banners,
                cancel,
                timeout,
            )
            .await?
            {
                AgentOutcome::Authenticated => return Ok(()),
                AgentOutcome::Unavailable(msg) => agent_unavailable = Some(msg),
                AgentOutcome::NotAccepted => {}
            }
        }

        // Try DeviceKey unless a Tailscale check URL was already advertised or publickey excluded.
        let try_publickey = seen_check_url.is_none()
            && !handle.is_closed()
            && remaining_methods
                .as_ref()
                .is_none_or(|rem| rem.contains(&MethodKind::PublicKey));
        if try_publickey && let (Some(dk), Some(pub_key)) = (device_key.clone(), public) {
            let mut signer = Signer(dk);
            let auth = handle.authenticate_publickey_with(user, pub_key, None, &mut signer);
            let auth =
                await_cancellable(tokio::time::timeout(timeout, auth), cancel).await?;
            scan_banners(&mut seen_check_url)?;
            match auth {
                Err(_) => {
                    return Err(SshError::Transient(
                        "ssh: the host or this device's key did not finish signing in".into(),
                    )
                    .into());
                }
                Ok(Err(SignError(e))) => {
                    if let Some(url) = seen_check_url {
                        return Err(SessionError::TailscaleCheckRequired(url));
                    }
                    return Err(SshError::Attention(format!("ssh: signing: {e}")).into());
                }
                Ok(Ok(AuthResult::Success)) => return Ok(()),
                Ok(Ok(AuthResult::Failure {
                    remaining_methods: rem,
                    ..
                })) => {
                    device_key_rejected = true;
                    if !rem.is_empty() && !handle.is_closed() {
                        remaining_methods = Some(rem);
                    }
                }
            }
        }

        // Password authentication (Direct hosts only) when a static password was provided, or when
        // the server explicitly advertised `password` in `remaining_methods`.
        let can_static_password = direct_enabled
            && seen_check_url.is_none()
            && !handle.is_closed()
            && password.is_some()
            && remaining_methods
                .as_ref()
                .is_none_or(|rem| rem.contains(&MethodKind::Password));
        if can_static_password && let Some(pw) = &password {
            let auth = handle.authenticate_password(user, pw.expose());
            let auth =
                await_cancellable(tokio::time::timeout(timeout, auth), cancel).await?;
            scan_banners(&mut seen_check_url)?;
            match auth {
                Err(_) => {
                    return Err(SshError::Transient(
                        "ssh: password authentication timed out".into(),
                    )
                    .into());
                }
                Ok(Err(russh::Error::NoAuthMethod | russh::Error::RecvError)) => {
                    password_rejected = true;
                }
                Ok(Err(e)) => return Err(SshError::Transient(format!("ssh: {e}")).into()),
                Ok(Ok(AuthResult::Success)) => return Ok(()),
                Ok(Ok(AuthResult::Failure {
                    remaining_methods: rem,
                    ..
                })) => {
                    password_rejected = true;
                    if !rem.is_empty() && !handle.is_closed() {
                        remaining_methods = Some(rem);
                    }
                }
            }
        }

        let try_kbi = !handle.is_closed()
            && (seen_check_url.is_some()
                || ((allow_tailscale_ssh || direct_enabled)
                    && remaining_methods
                        .as_ref()
                        .is_none_or(|rem| rem.contains(&MethodKind::KeyboardInteractive))));
        if try_kbi {
            if let Some(url) = &seen_check_url
                && !handles_check_url
            {
                return Err(SessionError::TailscaleCheckRequired(url.clone()));
            }
            let kbi = await_cancellable(
                tokio::time::timeout(
                    timeout,
                    handle.authenticate_keyboard_interactive_start(user, None),
                ),
                cancel,
            )
            .await?;
            scan_banners(&mut seen_check_url)?;
            let mut resp = match kbi {
                Err(_) => {
                    if let Some(url) = seen_check_url {
                        return Err(SessionError::TailscaleCheckRequired(url));
                    }
                    return Err(
                        SshError::Transient("ssh: authentication timed out".into()).into(),
                    );
                }
                Ok(Err(russh::Error::NoAuthMethod | russh::Error::RecvError)) => {
                    if let Some(url) = seen_check_url {
                        return Err(SessionError::TailscaleCheckRequired(url));
                    }
                    return Err(final_auth_error(
                        password_rejected,
                        imported_key_rejected,
                        agent_key_rejected,
                        device_key_rejected,
                        agent_unavailable.as_deref(),
                    ));
                }
                Ok(Err(e)) => {
                    if let Some(url) = seen_check_url {
                        return Err(SessionError::TailscaleCheckRequired(url));
                    }
                    return Err(SshError::Transient(format!("ssh: {e}")).into());
                }
                Ok(Ok(r)) => r,
            };

            let mut used_password_in_kbi = false;
            for _ in 0..MAX_KBI_ROUNDS {
                match resp {
                    KeyboardInteractiveAuthResponse::Success => return Ok(()),
                    KeyboardInteractiveAuthResponse::Failure {
                        remaining_methods: rem,
                        ..
                    } => {
                        if let Some(url) = seen_check_url {
                            return Err(SessionError::TailscaleCheckRequired(url));
                        }
                        if used_password_in_kbi {
                            password_rejected = true;
                        }
                        if !rem.is_empty() && !handle.is_closed() {
                            remaining_methods = Some(rem);
                        }
                        break;
                    }
                    KeyboardInteractiveAuthResponse::InfoRequest {
                        name,
                        instructions,
                        prompts,
                    } => {
                        let answers: Vec<String> = if prompts.is_empty() {
                            if allow_tailscale_ssh {
                                let found_url = extract_https_check_url(&instructions)
                                    .or_else(|| extract_https_check_url(&name));
                                if let Some(url) = found_url
                                    && seen_check_url.as_deref() != Some(url.as_str())
                                {
                                    seen_check_url = Some(url.clone());
                                    if let Some(cb) = &callback
                                        && cb.supports_check_url()
                                    {
                                        cb.on_check_url(&url);
                                    }
                                }
                                if let Some(url) = &seen_check_url
                                    && !handles_check_url
                                {
                                    return Err(SessionError::TailscaleCheckRequired(url.clone()));
                                }
                            }
                            Vec::new()
                        } else if !direct_enabled {
                            // Never prompt for passwords or arbitrary secrets on managed `.ssh` hosts,
                            // and never auto-answer non-empty prompts with empty strings.
                            return Err(if device_key.is_some() {
                                SessionError::KeyRejected
                            } else {
                                final_auth_error(
                                    password_rejected,
                                    imported_key_rejected,
                                    agent_key_rejected,
                                    device_key_rejected,
                                    agent_unavailable.as_deref(),
                                )
                            });
                        } else if let Some(cb) =
                            callback.as_ref().filter(|cb| cb.supports_prompt())
                        {
                            let cb_clone = cb.clone();
                            let req = PromptRequest {
                                kind: PromptKind::KeyboardInteractive,
                                name,
                                instructions,
                                prompts: prompts
                                    .iter()
                                    .map(|p| PromptItem {
                                        prompt: p.prompt.clone(),
                                        echo: p.echo,
                                    })
                                    .collect(),
                            };
                            let prompt_res = await_cancellable(
                                tokio::task::spawn_blocking(move || cb_clone.on_prompt(req)),
                                cancel,
                            )
                            .await?
                            .map_err(|e| SshError::Attention(format!("ssh: prompt: {e}")))?;
                            match prompt_res {
                                PromptOutcome::Answered(secrets) => {
                                    if secrets.len() != prompts.len() {
                                        return Err(SessionError::AuthFailed(
                                            "interactive prompt response count mismatch".into(),
                                        ));
                                    }
                                    secrets.iter().map(|s| s.expose().to_owned()).collect()
                                }
                                PromptOutcome::Cancelled => return Err(SessionError::AuthCancelled),
                                PromptOutcome::Unsupported => {
                                    if let Some(pw) = &password
                                        && !used_password_in_kbi
                                        && prompts.len() == 1
                                        && !prompts[0].echo
                                    {
                                        used_password_in_kbi = true;
                                        vec![pw.expose().to_owned()]
                                    } else {
                                        return Err(final_auth_error(
                                            password_rejected,
                                            imported_key_rejected,
                                            agent_key_rejected,
                                            device_key_rejected,
                                            agent_unavailable.as_deref(),
                                        ));
                                    }
                                }
                            }
                        } else if let Some(pw) = &password
                            && !used_password_in_kbi
                            && prompts.len() == 1
                            && !prompts[0].echo
                        {
                            used_password_in_kbi = true;
                            vec![pw.expose().to_owned()]
                        } else {
                            return Err(final_auth_error(
                                password_rejected,
                                imported_key_rejected,
                                agent_key_rejected,
                                device_key_rejected,
                                agent_unavailable.as_deref(),
                            ));
                        };

                        let wait_timeout = if seen_check_url.is_some() {
                            check_timeout
                        } else {
                            timeout
                        };
                        let next = await_cancellable(
                            tokio::time::timeout(
                                wait_timeout,
                                handle.authenticate_keyboard_interactive_respond(answers),
                            ),
                            cancel,
                        )
                        .await?;
                        scan_banners(&mut seen_check_url)?;
                        resp = match next {
                            Err(_) => {
                                if let Some(url) = seen_check_url {
                                    return Err(SessionError::TailscaleCheckRequired(url));
                                }
                                return Err(SshError::Transient(
                                    "ssh: authentication timed out".into(),
                                )
                                .into());
                            }
                            Ok(Err(russh::Error::NoAuthMethod | russh::Error::RecvError)) => {
                                if let Some(url) = seen_check_url {
                                    return Err(SessionError::TailscaleCheckRequired(url));
                                }
                                if used_password_in_kbi {
                                    password_rejected = true;
                                }
                                return Err(final_auth_error(
                                    password_rejected,
                                    imported_key_rejected,
                                    agent_key_rejected,
                                    device_key_rejected,
                                    agent_unavailable.as_deref(),
                                ));
                            }
                            Ok(Err(e)) => {
                                if let Some(url) = seen_check_url {
                                    return Err(SessionError::TailscaleCheckRequired(url));
                                }
                                return Err(SshError::Transient(format!("ssh: {e}")).into());
                            }
                            Ok(Ok(r)) => r,
                        };
                    }
                }
            }
            if let Some(url) = seen_check_url {
                return Err(SessionError::TailscaleCheckRequired(url));
            }
        }

        // Interactive password prompt if the server explicitly advertises `password`, no static
        // password was supplied, and earlier methods did not succeed.
        if direct_enabled
            && seen_check_url.is_none()
            && !handle.is_closed()
            && password.is_none()
            && remaining_methods
                .as_ref()
                .is_some_and(|rem| rem.contains(&MethodKind::Password))
            && let Some(cb) = callback.as_ref().filter(|cb| cb.supports_prompt())
        {
            let cb_clone = cb.clone();
            let req = PromptRequest {
                kind: PromptKind::Password,
                name: "SSH Authentication".into(),
                instructions: String::new(),
                prompts: vec![PromptItem {
                    prompt: "Password".into(),
                    echo: false,
                }],
            };
            let prompt_res = await_cancellable(
                tokio::task::spawn_blocking(move || cb_clone.on_prompt(req)),
                cancel,
            )
            .await?
            .map_err(|e| SshError::Attention(format!("ssh: prompt: {e}")))?;
            let mut answers = match prompt_res {
                PromptOutcome::Answered(a) => a,
                PromptOutcome::Cancelled => return Err(SessionError::AuthCancelled),
                PromptOutcome::Unsupported => Vec::new(),
            };
            if let Some(pw) = answers.pop() {
                let auth = handle.authenticate_password(user, pw.expose());
                let auth =
                    await_cancellable(tokio::time::timeout(timeout, auth), cancel).await?;
                drop(pw);
                scan_banners(&mut seen_check_url)?;
                match auth {
                    Err(_) => {
                        return Err(SshError::Transient(
                            "ssh: password authentication timed out".into(),
                        )
                        .into());
                    }
                    Ok(Err(russh::Error::NoAuthMethod | russh::Error::RecvError)) => {
                        password_rejected = true;
                    }
                    Ok(Err(e)) => return Err(SshError::Transient(format!("ssh: {e}")).into()),
                    Ok(Ok(AuthResult::Success)) => return Ok(()),
                    Ok(Ok(AuthResult::Failure { .. })) => {
                        password_rejected = true;
                    }
                }
            }
        }

        if let Some(url) = seen_check_url {
            return Err(SessionError::TailscaleCheckRequired(url));
        }
        Err(final_auth_error(
            password_rejected,
            imported_key_rejected,
            agent_key_rejected,
            device_key_rejected,
            agent_unavailable.as_deref(),
        ))
    }

    #[cfg(all(unix, not(target_os = "ios")))]
    #[allow(clippy::too_many_arguments)]
    async fn authenticate_with_agent(
        handle: &mut Handle<Handler>,
        user: &str,
        sock_path: &std::path::Path,
        remaining_methods: &mut Option<MethodSet>,
        agent_key_rejected: &mut bool,
        seen_check_url: &mut Option<String>,
        scan_banners: &impl Fn(&mut Option<String>) -> Result<(), SessionError>,
        cancel: Option<&CancelToken>,
        timeout: Duration,
    ) -> Result<AgentOutcome, SessionError> {
        let verified_path = match verify_local_agent_socket(sock_path) {
            Ok(p) => p,
            Err(SessionError::AgentUnavailable(msg)) => return Ok(AgentOutcome::Unavailable(msg)),
            Err(e) => return Err(e),
        };
        let agent_timeout = timeout.min(AGENT_IO_TIMEOUT);
        let connected = await_cancellable(
            tokio::time::timeout(
                agent_timeout,
                russh::keys::agent::client::AgentClient::connect_uds(&verified_path),
            ),
            cancel,
        )
        .await?;
        let mut client = match connected {
            Err(_) => {
                return Ok(AgentOutcome::Unavailable(format!(
                    "SSH agent at {} timed out",
                    verified_path.display()
                )));
            }
            Ok(Err(e)) => {
                return Ok(AgentOutcome::Unavailable(format!(
                    "SSH agent connect failed at {}: {e}",
                    verified_path.display()
                )));
            }
            Ok(Ok(c)) => c,
        };
        let ids_res = await_cancellable(
            tokio::time::timeout(agent_timeout, client.request_identities()),
            cancel,
        )
        .await?;
        let identities = match ids_res {
            Err(_) => {
                return Ok(AgentOutcome::Unavailable(
                    "SSH agent request_identities timed out".into(),
                ));
            }
            Ok(Err(e)) => {
                return Ok(AgentOutcome::Unavailable(format!(
                    "SSH agent request_identities failed: {e}"
                )));
            }
            Ok(Ok(ids)) => ids,
        };
        let mut tried = 0usize;
        for identity in identities {
            if tried >= MAX_AGENT_IDENTITIES || handle.is_closed() {
                break;
            }
            if !matches!(
                identity.public_key().algorithm(),
                Algorithm::Ed25519 | Algorithm::Ecdsa { .. }
            ) {
                continue;
            }
            tried += 1;
            let auth = match identity {
                russh::keys::agent::AgentIdentity::PublicKey { key, .. } => {
                    await_cancellable(
                        tokio::time::timeout(
                            timeout,
                            handle.authenticate_publickey_with(user, key, None, &mut client),
                        ),
                        cancel,
                    )
                    .await?
                }
                russh::keys::agent::AgentIdentity::Certificate { certificate, .. } => {
                    await_cancellable(
                        tokio::time::timeout(
                            timeout,
                            handle.authenticate_certificate_with(
                                user,
                                certificate,
                                None,
                                &mut client,
                            ),
                        ),
                        cancel,
                    )
                    .await?
                }
            };
            scan_banners(seen_check_url)?;
            if seen_check_url.is_some() {
                return Ok(AgentOutcome::NotAccepted);
            }
            match auth {
                Err(_) => {
                    return Err(SshError::Transient(
                        "ssh: agent key authentication timed out".into(),
                    )
                    .into());
                }
                Ok(Err(russh::AgentAuthError::Send(_))) => {
                    *agent_key_rejected = true;
                    break;
                }
                Ok(Err(russh::AgentAuthError::Key(_))) => {
                    *agent_key_rejected = true;
                    continue;
                }
                Ok(Ok(AuthResult::Success)) => return Ok(AgentOutcome::Authenticated),
                Ok(Ok(AuthResult::Failure {
                    remaining_methods: rem,
                    ..
                })) => {
                    *agent_key_rejected = true;
                    if !rem.is_empty() && !handle.is_closed() {
                        let keep_trying = rem.contains(&MethodKind::PublicKey);
                        *remaining_methods = Some(rem);
                        if !keep_trying {
                            break;
                        }
                    } else if handle.is_closed() {
                        break;
                    }
                }
            }
        }
        Ok(AgentOutcome::NotAccepted)
    }

    pub fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    /// Opens a channel to the Unix socket `path` on the host and relays it to one end of a
    /// socket pair, returned. The relay ends when either side closes.
    pub fn open_socket(&self, path: &str) -> Result<UnixStream, SshError> {
        self.open_socket_timeout(path, CONNECT_TIMEOUT)
    }

    /// Like [`Session::open_socket`], bounding opening the channel by `timeout`.
    pub fn open_socket_timeout(&self, path: &str, timeout: Duration) -> Result<UnixStream, SshError> {
        let rt = self.runtime();
        let channel = rt
            .block_on(async {
                tokio::time::timeout(timeout, self.handle.channel_open_direct_streamlocal(path))
                    .await
            })
            .map_err(|_| {
                SshError::Transient(format!("ssh: timed out opening daemon socket {path}"))
            })?
            .map_err(|e| {
                SshError::Attention(format!(
                    "the host refused to forward {path}: {e} (sshd needs \
                     AllowStreamLocalForwarding; Tailscale SSH needs 1.98 or later)"
                ))
            })?;
        let (ours, theirs) = thurm_config::unix_socket_pair()
            .map_err(|e| SshError::Attention(format!("socket pair: {e}")))?;
        theirs
            .set_nonblocking(true)
            .map_err(|e| SshError::Attention(format!("socket pair: {e}")))?;
        let _guard = rt.enter();
        let mut theirs = tokio::net::UnixStream::from_std(theirs)
            .map_err(|e| SshError::Attention(format!("socket pair: {e}")))?;
        rt.spawn(async move {
            let mut channel = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut theirs, &mut channel).await;
        });
        Ok(ours)
    }

    /// Runs `line` as given (no wrapping) on an exec channel and returns its exit code and
    /// output, stdout and stderr together. For commands that must see the user's login shell,
    /// such as starting `mosh-server`.
    pub fn exec(&self, line: &str, timeout: Duration) -> Result<(Option<u32>, String), SshError> {
        self.exec_with_limit(line, timeout, MAX_EXEC_OUTPUT_BYTES)
    }

    fn exec_with_limit(
        &self,
        line: &str,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<(Option<u32>, String), SshError> {
        let run = async {
            let mut ch = self.handle.channel_open_session().await?;
            ch.exec(true, line).await?;
            ch.eof().await?;
            let (mut out, mut code) = (Vec::new(), None);
            while let Some(msg) = ch.wait().await {
                match msg {
                    ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                        if out.len().saturating_add(data.len()) > max_bytes {
                            let _ = ch.close().await;
                            return Ok(Err(SshError::Attention(format!(
                                "ssh: remote command output exceeded {max_bytes} bytes"
                            ))));
                        }
                        out.extend_from_slice(&data);
                    }
                    ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
                    _ => {}
                }
            }
            Ok::<_, russh::Error>(Ok((code, out)))
        };
        let (code, out) = self
            .runtime()
            .block_on(async { tokio::time::timeout(timeout, run).await })
            .map_err(|_| SshError::Transient("ssh: the remote command timed out".into()))?
            .map_err(|e| SshError::Transient(format!("ssh: {e}")))??;
        Ok((code, String::from_utf8_lossy(&out).into_owned()))
    }

    /// Starts the user's login shell on a pseudo-terminal of `size` (columns, rows), with
    /// `env` set when the host allows it (sshd's `AcceptEnv`). `on_event` gets its output, then
    /// one [`ShellEvent::Exit`], on the session's runtime.
    pub fn open_shell(
        &self,
        size: (u16, u16),
        term: &str,
        env: &[(String, String)],
        mut on_event: impl FnMut(ShellEvent) + Send + 'static,
    ) -> Result<Shell, SshError> {
        let open = async {
            let mut ch = self.handle.channel_open_session().await?;
            // Without a terminal, the shell would run but nothing full-screen would.
            ch.request_pty(true, term, size.0.into(), size.1.into(), 0, 0, &[])
                .await?;
            if !replied(&mut ch).await? {
                return Ok(Err(
                    "the host refused a terminal: a key line from Thurm's pairing (thurm-ios:…) \
                     has restrict, which blocks terminals; otherwise PermitTTY no or no-pty",
                ));
            }
            for (k, v) in env {
                ch.set_env(false, k.as_str(), v.as_str()).await?;
            }
            ch.request_shell(true).await?;
            if !replied(&mut ch).await? {
                return Ok(Err("the host refused to start a shell"));
            }
            Ok::<_, russh::Error>(Ok(ch))
        };
        let rt = self.runtime();
        let ch = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(20), open).await })
            .map_err(|_| SshError::Transient("ssh: the shell did not start".into()))?
            .map_err(|e| SshError::Transient(format!("ssh: shell: {e}")))?
            .map_err(|refused| SshError::Attention(format!("ssh: {refused}")))?;
        let (mut read, write) = ch.split();
        let (tx, mut rx) = mpsc::unbounded_channel();
        rt.spawn(async move {
            while let Some(cmd) = rx.recv().await {
                let sent = match cmd {
                    ShellCmd::Data(d) => write.data_bytes(d).await,
                    ShellCmd::Resize(c, r) => write.window_change(c.into(), r.into(), 0, 0).await,
                    ShellCmd::Close => {
                        let _ = write.eof().await;
                        write.close().await
                    }
                };
                if sent.is_err() {
                    return;
                }
            }
        });
        rt.spawn(async move {
            let mut code = None;
            while let Some(msg) = read.wait().await {
                match msg {
                    ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                        on_event(ShellEvent::Data(data.to_vec()))
                    }
                    ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
                    ChannelMsg::Close => break,
                    _ => {}
                }
            }
            on_event(ShellEvent::Exit(code));
        });
        Ok(Shell { tx })
    }

    pub fn disconnect(&self) {
        self.disconnect_timeout(Duration::from_millis(250));
    }

    pub fn disconnect_timeout(&self, timeout: Duration) {
        if timeout.is_zero() {
            return;
        }
        let _ = self.runtime().block_on(async {
            tokio::time::timeout(
                timeout,
                self.handle.disconnect(Disconnect::ByApplication, "", "en"),
            )
            .await
        });
    }
}

impl Session {
    fn run_with_limit(
        &self,
        script: &str,
        args: &[&str],
        input: Option<&[u8]>,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<String, SshError> {
        let line = thurm_remote::ssh::remote_command(script, args).map_err(SshError::Attention)?;
        let run = async {
            let mut ch = self.handle.channel_open_session().await?;
            ch.exec(true, line).await?;
            if let Some(input) = input {
                ch.data(input).await?;
            }
            ch.eof().await?;
            let (mut out, mut err, mut code) = (Vec::new(), Vec::new(), None);
            while let Some(msg) = ch.wait().await {
                let is_stdout = matches!(msg, ChannelMsg::Data { .. });
                match msg {
                    ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, ext: 1 } => {
                        if out
                            .len()
                            .saturating_add(err.len())
                            .saturating_add(data.len())
                            > max_bytes
                        {
                            let _ = ch.close().await;
                            return Ok(Err(SshError::Attention(format!(
                                "ssh: remote command output exceeded {max_bytes} bytes"
                            ))));
                        }
                        if is_stdout {
                            out.extend_from_slice(&data);
                        } else {
                            err.extend_from_slice(&data);
                        }
                    }
                    ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
                    _ => {}
                }
            }
            Ok::<_, russh::Error>(Ok((out, err, code)))
        };
        let (out, err, code) = self
            .runtime()
            .block_on(async { tokio::time::timeout(timeout, run).await })
            .map_err(|_| SshError::Transient("ssh: the remote command timed out".into()))?
            .map_err(|e| SshError::Transient(format!("ssh: {e}")))??;
        match code {
            Some(0) => Ok(String::from_utf8_lossy(&out).into_owned()),
            Some(code) => Err(SshError::Remote {
                code: code as i32,
                stderr: String::from_utf8_lossy(&err).into_owned(),
            }),
            None => Err(SshError::Transient(
                "ssh: the remote command ended without an exit status".into(),
            )),
        }
    }
}

impl RemoteExec for Session {
    fn run(
        &self,
        script: &str,
        args: &[&str],
        input: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<String, SshError> {
        self.run_with_limit(script, args, input, timeout, MAX_EXEC_OUTPUT_BYTES)
    }
}

/// The host's answer to the last request sent on `ch` with `want_reply`.
async fn replied(ch: &mut russh::Channel<client::Msg>) -> Result<bool, russh::Error> {
    while let Some(msg) = ch.wait().await {
        match msg {
            ChannelMsg::Success => return Ok(true),
            ChannelMsg::Failure => return Ok(false),
            _ => {}
        }
    }
    Err(russh::Error::Disconnect)
}

/// Default timeout for SSH connect, authentication, and forwarding channel open.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum time to wait for the daemon's Hello response once the socket channel is open.
const HELLO_TIMEOUT: Duration = Duration::from_secs(15);

/// The host did not accept the device's key, in the words the app shows.
const KEY_REJECTED: &str = "the host did not accept this device's key; add it from the Mac \
     (Settings › Remotes › Pair iPhone)";

fn final_auth_error(
    password_rejected: bool,
    imported_key_rejected: bool,
    agent_key_rejected: bool,
    device_key_rejected: bool,
    agent_unavailable: Option<&str>,
) -> SessionError {
    if password_rejected {
        SessionError::PasswordRejected
    } else if imported_key_rejected && !device_key_rejected && !agent_key_rejected {
        SessionError::ImportedKeyRejected
    } else if device_key_rejected {
        SessionError::KeyRejected
    } else if agent_key_rejected {
        SessionError::AuthFailed("the host rejected the SSH agent's public key(s)".into())
    } else if let Some(msg) = agent_unavailable {
        SessionError::AgentUnavailable(msg.to_owned())
    } else {
        SessionError::AuthFailed("authentication failed".into())
    }
}

/// Why [`Session::connect_checked`] failed.
#[derive(Debug)]
pub enum SessionError {
    Ssh(SshError),
    /// The host showed this key (`SHA256:` fingerprint) and none is trusted for it yet.
    UnknownHostKey(String),
    /// The host showed this key, not one of those trusted for it.
    HostKeyChanged(String),
    /// The host only presented unsupported host key algorithms (e.g. RSA).
    UnsupportedHostKey(String),
    /// The host presented an OpenSSH host certificate, which is not supported.
    UnsupportedHostCertificate,
    /// The host did not accept the device's key.
    KeyRejected,
    /// The host rejected the supplied password.
    PasswordRejected,
    /// The host rejected the imported private key.
    ImportedKeyRejected,
    /// An encrypted imported private key requires a passphrase.
    PassphraseRequired,
    /// The supplied passphrase failed to decrypt the imported private key.
    BadPassphrase,
    /// The imported private key uses an unsupported algorithm (e.g. RSA).
    UnsupportedKey(String),
    /// The imported private key is malformed.
    InvalidKey(String),
    /// The configured/discovered local SSH agent socket failed safety checks.
    UnsafeAgentSocket(String),
    /// The local SSH agent socket could not be reached or read.
    AgentUnavailable(String),
    /// Tailscale SSH check mode requires interactive browser approval at this `https://` URL.
    TailscaleCheckRequired(String),
    /// Authentication was cancelled via [`CancelToken`].
    AuthCancelled,
    /// Authentication failed without a more specific device-key rejection.
    AuthFailed(String),
}

impl SessionError {
    fn into_ssh(self) -> SshError {
        match self {
            SessionError::Ssh(e) => e,
            SessionError::UnknownHostKey(seen) | SessionError::HostKeyChanged(seen) => {
                SshError::Attention(format!(
                    "the host's key ({seen}) is not the one paired with this device; \
                     pair the host again if it was reinstalled"
                ))
            }
            SessionError::UnsupportedHostKey(msg) => SshError::Attention(msg),
            SessionError::UnsupportedHostCertificate => SshError::Attention(
                "the host presented an OpenSSH host certificate, which is not supported".into(),
            ),
            SessionError::KeyRejected => SshError::Attention(KEY_REJECTED.into()),
            SessionError::PasswordRejected => {
                SshError::Attention("the host rejected the password".into())
            }
            SessionError::ImportedKeyRejected => {
                SshError::Attention("the host rejected the imported private key".into())
            }
            SessionError::PassphraseRequired => {
                SshError::Attention("private key is encrypted and requires a passphrase".into())
            }
            SessionError::BadPassphrase => {
                SshError::Attention("incorrect private key passphrase".into())
            }
            SessionError::UnsupportedKey(m)
            | SessionError::InvalidKey(m)
            | SessionError::UnsafeAgentSocket(m)
            | SessionError::AgentUnavailable(m) => SshError::Attention(m),
            SessionError::TailscaleCheckRequired(url) => {
                SshError::Attention(format!("tailscale ssh approval required at {url}"))
            }
            SessionError::AuthCancelled => SshError::Transient("ssh: authentication cancelled".into()),
            SessionError::AuthFailed(msg) => SshError::Attention(msg),
        }
    }
}

impl From<SshError> for SessionError {
    fn from(e: SshError) -> Self {
        SessionError::Ssh(e)
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Ssh(e) => write!(f, "{e}"),
            SessionError::UnknownHostKey(k) => write!(f, "the host's key {k} is not trusted yet"),
            SessionError::HostKeyChanged(k) => {
                write!(
                    f,
                    "the host's key changed to {k}; it may have been reinstalled"
                )
            }
            SessionError::UnsupportedHostKey(m) => f.write_str(m),
            SessionError::UnsupportedHostCertificate => f.write_str(
                "the host presented an OpenSSH host certificate, which is not supported",
            ),
            SessionError::KeyRejected => f.write_str(
                "the host did not accept this device's key; add it to ~/.ssh/authorized_keys there",
            ),
            SessionError::PasswordRejected => f.write_str("the host rejected the password"),
            SessionError::ImportedKeyRejected => {
                f.write_str("the host rejected the imported private key")
            }
            SessionError::PassphraseRequired => {
                f.write_str("private key is encrypted and requires a passphrase")
            }
            SessionError::BadPassphrase => f.write_str("incorrect private key passphrase"),
            SessionError::UnsupportedKey(m)
            | SessionError::InvalidKey(m)
            | SessionError::UnsafeAgentSocket(m)
            | SessionError::AgentUnavailable(m) => f.write_str(m),
            SessionError::TailscaleCheckRequired(url) => {
                write!(f, "tailscale ssh approval required: {url}")
            }
            SessionError::AuthCancelled => f.write_str("authentication cancelled"),
            SessionError::AuthFailed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SessionError {}

/// What an interactive shell ([`Session::open_shell`]) does.
#[derive(Debug, PartialEq, Eq)]
pub enum ShellEvent {
    Data(Vec<u8>),
    /// The shell ended (with its exit status, when the host sent one), or its channel did.
    Exit(Option<u32>),
}

enum ShellCmd {
    Data(Vec<u8>),
    Resize(u16, u16),
    Close,
}

/// An interactive shell on its own channel. Dropping it leaves the shell running until the
/// session ends; [`Shell::close`] ends it.
pub struct Shell {
    tx: mpsc::UnboundedSender<ShellCmd>,
}

impl Shell {
    pub fn write(&self, data: &[u8]) {
        let _ = self.tx.send(ShellCmd::Data(data.to_vec()));
    }

    /// The terminal is now `cols` x `rows`.
    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.tx.send(ShellCmd::Resize(cols, rows));
    }

    pub fn close(&self) {
        let _ = self.tx.send(ShellCmd::Close);
    }
}

/// Why connecting to a host's daemon failed.
#[derive(Debug)]
pub enum ConnectError {
    Ssh(SshError),
    /// The target has no pinned host keys yet; ask the user to trust the fingerprint shown.
    UnknownHostKey(String),
    /// The host showed a key that does not match the pinned fingerprints from pairing.
    HostKeyChanged(String),
    /// The host presented an OpenSSH host certificate, which is not supported.
    UnsupportedHostCertificate,
    /// The host does not accept the device's key yet: add it on the Mac, then try again.
    KeyRejected,
    /// Tailscale SSH check mode requires interactive browser approval at this `https://` URL.
    TailscaleCheckRequired(String),
    /// Authentication was cancelled before completing.
    AuthCancelled,
    /// Authentication failed.
    AuthFailed(String),
    /// No `thurm` on the host: install it from the Mac.
    NotInstalled,
    Daemon(ClientError),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::Ssh(e) => write!(f, "{e}"),
            ConnectError::UnknownHostKey(seen) => {
                write!(f, "the host's key {seen} is not trusted yet")
            }
            ConnectError::HostKeyChanged(seen) => write!(
                f,
                "the host's key ({seen}) is not the one paired with this device; \
                 pair the host again if it was reinstalled"
            ),
            ConnectError::UnsupportedHostCertificate => f.write_str(
                "the host presented an OpenSSH host certificate, which is not supported",
            ),
            ConnectError::KeyRejected => f.write_str(KEY_REJECTED),
            ConnectError::TailscaleCheckRequired(url) => {
                write!(f, "tailscale ssh approval required: {url}")
            }
            ConnectError::AuthCancelled => f.write_str("authentication cancelled"),
            ConnectError::AuthFailed(msg) => f.write_str(msg),
            ConnectError::NotInstalled => f.write_str(
                "Thurm's command-line tool is not installed on this host; on a Mac, use Thurm › \
                 Install Command-Line Tool, elsewhere `thurm remote add`",
            ),
            ConnectError::Daemon(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ConnectError {}

/// A host's daemon, connected as a mobile client. Dropping it closes the connection.
pub struct Remote {
    pub client: Arc<Client>,
    pub host: HostInfo,
    pub session: Arc<Session>,
    pub socket: String,
}

/// [`thurm_client::stream::StreamOpener`] backed by an authenticated SSH [`Session`].
#[derive(Clone)]
pub struct SshStreamOpener {
    pub session: Arc<Session>,
    pub socket: String,
}

impl thurm_client::stream::StreamOpener for SshStreamOpener {
    fn open_raw(&self, timeout: Duration) -> Result<UnixStream, ClientError> {
        let stream = self
            .session
            .open_socket_timeout(&self.socket, timeout)
            .map_err(|e| ClientError::Connect(e.to_string()))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        Ok(stream)
    }
}

/// What the app says in `Hello` over ssh besides the build's capabilities: a phone that pages
/// between panes, takes the time of each agent's last report (`PaneActivity`) and status
/// transition (`PanesWithStatus` / `PaneStatus` with `status_since_ms`) like its tailnet
/// connection, opts into `plugin_block` layout nodes (`CAP_PLUGIN_BLOCK_LAYOUT`), and takes
/// deflated events.
pub const MOBILE_CAPABILITIES: &[&str] = &[
    thurm_proto::CAP_MOBILE,
    thurm_proto::CAP_PANE_PAGER,
    thurm_proto::CAP_AGENT_ACTIVITY,
    thurm_proto::CAP_AGENT_STATUS_SINCE,
    thurm_proto::CAP_PANE_TITLES,
    thurm_proto::CAP_PANE_UID,
    thurm_proto::CAP_PENDING_PROMPT,
    thurm_proto::CAP_MOBILE_CLIPBOARD,
    thurm_proto::CAP_MOBILE_EXT_UI,
    thurm_proto::CAP_MOBILE_EXT_FORWARDS,
    thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT,
    thurm_proto::CAP_PORT_EVENTS,
    thurm_proto::CAP_PORT_EVENTS_V2,
    thurm_proto::CAP_DEFLATE,
    thurm_proto::CAP_DEFLATE_V2,
];

/// [`MOBILE_CAPABILITIES`] with `CAP_DEFLATE` and `CAP_DEFLATE_V2` omitted for connections that
/// enable SSH transport compression (`ssh_compression = Some(true)`), avoiding double compression.
pub const MOBILE_CAPABILITIES_NO_DEFLATE: &[&str] = &[
    thurm_proto::CAP_MOBILE,
    thurm_proto::CAP_PANE_PAGER,
    thurm_proto::CAP_AGENT_ACTIVITY,
    thurm_proto::CAP_AGENT_STATUS_SINCE,
    thurm_proto::CAP_PANE_TITLES,
    thurm_proto::CAP_PANE_UID,
    thurm_proto::CAP_PENDING_PROMPT,
    thurm_proto::CAP_MOBILE_CLIPBOARD,
    thurm_proto::CAP_MOBILE_EXT_UI,
    thurm_proto::CAP_MOBILE_EXT_FORWARDS,
    thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT,
    thurm_proto::CAP_PORT_EVENTS,
    thurm_proto::CAP_PORT_EVENTS_V2,
];

/// Connects to `target`, starts its daemon when none runs, and says Hello as a mobile client.
/// Mirrors the desktop tunnel (`thurm_remote::tunnel`): probe, socket, start, forward.
pub fn connect(
    target: &Target,
    key: Arc<dyn DeviceKey>,
    client_name: &str,
    on_event: impl Fn(Event) + Send + 'static,
    on_disconnect: impl FnOnce() + Send + 'static,
) -> Result<Remote, ConnectError> {
    let auth = AuthOptions {
        device_key: Some(key),
        allow_tailscale_ssh: target.allow_tailscale_ssh,
        ..Default::default()
    };
    connect_with_auth(target, auth, client_name, on_event, on_disconnect)
}

/// Like [`connect`], with explicit [`AuthOptions`].
pub fn connect_with_auth(
    target: &Target,
    auth: AuthOptions,
    client_name: &str,
    on_event: impl Fn(Event) + Send + 'static,
    on_disconnect: impl FnOnce() + Send + 'static,
) -> Result<Remote, ConnectError> {
    let ssh_compression = target.ssh_compression.unwrap_or(false);
    let session = Session::connect_checked_with_auth(target, auth, CONNECT_TIMEOUT, ssh_compression)
        .map_err(map_session_error)?;
    connect_remote(session, target, client_name, on_event, on_disconnect)
}

/// Like [`connect`], over an already-connected stream socket `fd`.
pub fn connect_fd(
    fd: OwnedFd,
    target: &Target,
    key: Arc<dyn DeviceKey>,
    client_name: &str,
    on_event: impl Fn(Event) + Send + 'static,
    on_disconnect: impl FnOnce() + Send + 'static,
) -> Result<Remote, ConnectError> {
    let auth = AuthOptions {
        device_key: Some(key),
        allow_tailscale_ssh: target.allow_tailscale_ssh,
        ..Default::default()
    };
    connect_fd_with_auth(fd, target, auth, client_name, on_event, on_disconnect)
}

/// Like [`connect_fd`], with explicit [`AuthOptions`].
pub fn connect_fd_with_auth(
    fd: OwnedFd,
    target: &Target,
    auth: AuthOptions,
    client_name: &str,
    on_event: impl Fn(Event) + Send + 'static,
    on_disconnect: impl FnOnce() + Send + 'static,
) -> Result<Remote, ConnectError> {
    let ssh_compression = target.ssh_compression.unwrap_or(false);
    let session =
        Session::connect_fd_checked_with_auth(fd, target, auth, CONNECT_TIMEOUT, ssh_compression)
            .map_err(map_session_error)?;
    connect_remote(session, target, client_name, on_event, on_disconnect)
}

/// Like [`connect`], dialing through an active [`thurm_wg::WgTunnel`].
pub fn connect_wg(
    tunnel: Arc<thurm_wg::WgTunnel>,
    target: &Target,
    key: Arc<dyn DeviceKey>,
    client_name: &str,
    on_event: impl Fn(Event) + Send + 'static,
    on_disconnect: impl FnOnce() + Send + 'static,
) -> Result<Remote, ConnectError> {
    let auth = AuthOptions {
        device_key: Some(key),
        allow_tailscale_ssh: target.allow_tailscale_ssh,
        ..Default::default()
    };
    connect_wg_with_auth(tunnel, target, auth, client_name, on_event, on_disconnect)
}

/// Like [`connect_wg`], with explicit [`AuthOptions`].
pub fn connect_wg_with_auth(
    tunnel: Arc<thurm_wg::WgTunnel>,
    target: &Target,
    auth: AuthOptions,
    client_name: &str,
    on_event: impl Fn(Event) + Send + 'static,
    on_disconnect: impl FnOnce() + Send + 'static,
) -> Result<Remote, ConnectError> {
    let ssh_compression = target.ssh_compression.unwrap_or(false);
    let session = Session::connect_wg_checked_with_auth(
        tunnel,
        target,
        auth,
        CONNECT_TIMEOUT,
        ssh_compression,
    )
    .map_err(map_session_error)?;
    connect_remote(session, target, client_name, on_event, on_disconnect)
}

fn resolve_pooled_wg(
    spec: &thurm_remote::wireguard::WireGuardSpec,
) -> Result<(Arc<thurm_wg::WgTunnel>, String), SessionError> {
    let cfg = spec.resolve().map_err(SshError::Attention)?;
    let key = spec.pool_key(&cfg);
    let tunnel = thurm_remote::wireguard::WgPool::shared()
        .get_or_connect(&key, cfg)
        .map_err(|e| match e {
            thurm_wg::WgError::Config(_) | thurm_wg::WgError::AddressNotAllowed(_) => {
                SshError::Attention(e.to_string())
            }
            other => SshError::Transient(other.to_string()),
        })?;
    Ok((tunnel, key))
}

fn map_session_error(e: SessionError) -> ConnectError {
    match e {
        SessionError::KeyRejected => ConnectError::KeyRejected,
        SessionError::UnknownHostKey(seen) => ConnectError::UnknownHostKey(seen),
        SessionError::HostKeyChanged(seen) => ConnectError::HostKeyChanged(seen),
        SessionError::UnsupportedHostCertificate => ConnectError::UnsupportedHostCertificate,
        SessionError::TailscaleCheckRequired(url) => ConnectError::TailscaleCheckRequired(url),
        SessionError::AuthCancelled => ConnectError::AuthCancelled,
        SessionError::AuthFailed(msg) => ConnectError::AuthFailed(msg),
        e => ConnectError::Ssh(e.into_ssh()),
    }
}

fn connect_remote(
    session: Session,
    target: &Target,
    client_name: &str,
    on_event: impl Fn(Event) + Send + 'static,
    on_disconnect: impl FnOnce() + Send + 'static,
) -> Result<Remote, ConnectError> {
    let session = Arc::new(session);
    let host = thurm_remote::probe(session.as_ref()).map_err(ConnectError::Ssh)?;
    let socket = resolve_socket(target.socket.as_deref(), &host)?;
    thurm_remote::start_daemon(session.as_ref(), &socket).map_err(ConnectError::Ssh)?;
    let stream = session.open_socket(&socket).map_err(ConnectError::Ssh)?;
    let capabilities = if target.ssh_compression.unwrap_or(false) {
        MOBILE_CAPABILITIES_NO_DEFLATE
    } else {
        MOBILE_CAPABILITIES
    };
    let client = Client::from_stream_timeout(
        stream,
        client_name,
        false,
        capabilities,
        Some(HELLO_TIMEOUT),
        on_event,
        on_disconnect,
    )
    .map_err(ConnectError::Daemon)?;
    Ok(Remote {
        client,
        host,
        session,
        socket,
    })
}

fn resolve_socket(target_socket: Option<&str>, host: &HostInfo) -> Result<String, ConnectError> {
    match (target_socket, &host.info) {
        (Some(s), _) => Ok(s.to_owned()),
        (None, Some(info)) => Ok(info.socket.clone()),
        (None, None) => Err(ConnectError::NotInstalled),
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod unit_tests {
    use super::*;
    use russh::client::Handler as _;
    use russh::keys::PrivateKey;
    use russh::keys::ssh_key::certificate::{Builder as CertBuilder, CertType};
    use russh::keys::ssh_key::private::{Ed25519Keypair, KeypairData};

    #[test]
    fn host_certificate_records_unsupported_instead_of_prose_fingerprint() {
        let host = PrivateKey::new(
            KeypairData::Ed25519(Ed25519Keypair::from_seed(&[11; 32])),
            "host",
        )
        .unwrap();
        let ca = PrivateKey::new(
            KeypairData::Ed25519(Ed25519Keypair::from_seed(&[12; 32])),
            "ca",
        )
        .unwrap();
        let mut builder = CertBuilder::new(
            vec![1u8; 32],
            host.public_key().key_data().clone(),
            0,
            u64::MAX,
        )
        .unwrap();
        builder.cert_type(CertType::Host).unwrap();
        builder.valid_principal("127.0.0.1").unwrap();
        let cert = builder.sign(&ca).unwrap();

        let rejection = Arc::new(std::sync::Mutex::new(None));
        let mut handler = Handler {
            pinned: vec![],
            rejection: rejection.clone(),
            auth_banners: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let accepted = rt
            .block_on(handler.check_server_key(&PublicKeyOrCertificate::Certificate(cert)))
            .unwrap();
        assert!(!accepted);
        assert_eq!(
            *rejection.lock().unwrap(),
            Some(HostKeyRejection::UnsupportedCertificate)
        );
        // Must not expose a prose string as a fingerprint in SessionError or ConnectError.
        let s_err = SessionError::UnsupportedHostCertificate;
        assert!(s_err.to_string().contains("host certificate"));
        let c_err = ConnectError::UnsupportedHostCertificate;
        assert!(c_err.to_string().contains("host certificate"));
    }

    #[test]
    fn mobile_capabilities_no_deflate_matches_mobile_without_deflate() {
        let expected: Vec<&str> = MOBILE_CAPABILITIES
            .iter()
            .copied()
            .filter(|c| *c != thurm_proto::CAP_DEFLATE && *c != thurm_proto::CAP_DEFLATE_V2)
            .collect();
        assert_eq!(MOBILE_CAPABILITIES_NO_DEFLATE, expected.as_slice());
    }

    #[test]
    fn mobile_ssh_hello_advertises_agent_policy_and_pending_prompt_exactly_once() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, Response, ServerMessage, codec};

        assert!(thurm_proto::CAPABILITIES.contains(&thurm_proto::CAP_AGENT_POLICY));
        for extra in [MOBILE_CAPABILITIES, MOBILE_CAPABILITIES_NO_DEFLATE] {
            assert!(!extra.contains(&thurm_proto::CAP_AGENT_POLICY));
            assert!(extra.contains(&thurm_proto::CAP_PENDING_PROMPT));

            let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
            let (caps_tx, caps_rx) = std::sync::mpsc::channel();
            let server = std::thread::spawn(move || {
                let hello: Envelope = codec::read_message(&mut s_stream).unwrap().unwrap();
                if let thurm_proto::Request::Hello { capabilities, .. } = hello.request {
                    let _ = caps_tx.send(capabilities);
                }
                codec::write_message(
                    &mut s_stream,
                    &ServerMessage::Response {
                        id: hello.id,
                        result: Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: String::new(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .copied()
                                .map(str::to_owned)
                                .collect(),
                        }),
                    },
                )
                .unwrap();
                let _ = codec::read_message::<_, Envelope>(&mut s_stream);
            });

            let client = ::thurm_client::Client::from_stream(
                c_stream,
                "ssh-cap-test",
                false,
                extra,
                |_| {},
                || {},
            )
            .unwrap();
            let sent = caps_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(
                sent.iter()
                    .filter(|c| c.as_str() == thurm_proto::CAP_AGENT_POLICY)
                    .count(),
                1
            );
            assert_eq!(
                sent.iter()
                    .filter(|c| c.as_str() == thurm_proto::CAP_PENDING_PROMPT)
                    .count(),
                1
            );
            assert_eq!(
                sent.iter()
                    .filter(|c| c.as_str() == thurm_proto::CAP_PANE_UID)
                    .count(),
                1
            );
            assert_eq!(
                sent.iter()
                    .filter(|c| c.as_str() == thurm_proto::CAP_AGENT_STATUS_SINCE)
                    .count(),
                1
            );
            assert_eq!(
                sent.iter()
                    .filter(|c| c.as_str() == thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT)
                    .count(),
                1
            );
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn preferred_compression_excludes_pre_auth_zlib_legacy() {
        let pref = client_preferred();
        assert!(!pref.compression.contains(&compression::ZLIB_LEGACY));
        assert_eq!(
            pref.compression.as_ref(),
            &[compression::ZLIB, compression::NONE]
        );
    }

    #[test]
    fn preferred_compression_none_when_app_deflate_active() {
        let no_ssh_comp = client_preferred_for(false);
        assert!(!no_ssh_comp.compression.contains(&compression::ZLIB_LEGACY));
        assert!(!no_ssh_comp.compression.contains(&compression::ZLIB));
        assert_eq!(no_ssh_comp.compression.as_ref(), &[compression::NONE]);

        let with_ssh_comp = client_preferred_for(true);
        assert!(
            !with_ssh_comp
                .compression
                .contains(&compression::ZLIB_LEGACY)
        );
        assert_eq!(
            with_ssh_comp.compression.as_ref(),
            &[compression::ZLIB, compression::NONE]
        );

        assert!(client_config(false).nodelay);
        assert!(client_config(true).nodelay);
    }

    #[test]
    fn exec_and_run_cap_buffered_output() {
        let key = testing::TestKey::new(42);
        let server = testing::serve(&key);
        let target = testing::target(&server);
        let session = Session::connect(&target, key, Duration::from_secs(5)).unwrap();

        // Within cap succeeds.
        let (code, out) = session
            .exec_with_limit("printf hello", Duration::from_secs(5), 64)
            .unwrap();
        assert_eq!(code, Some(0));
        assert_eq!(out, "hello");

        let ran = session
            .run_with_limit("printf world", &[], None, Duration::from_secs(5), 64)
            .unwrap();
        assert_eq!(ran, "world");

        // Exceeding cap on stdout or stderr fails cleanly without OOM.
        let err = session
            .exec_with_limit("printf \"%0128d\" 0", Duration::from_secs(5), 64)
            .unwrap_err();
        assert!(
            matches!(err, SshError::Attention(ref m) if m.contains("exceeded")),
            "{err:?}"
        );

        let err = session
            .run_with_limit("printf \"%0128d\" 0", &[], None, Duration::from_secs(5), 64)
            .unwrap_err();
        assert!(
            matches!(err, SshError::Attention(ref m) if m.contains("exceeded")),
            "{err:?}"
        );

        let err = session
            .run_with_limit(
                "printf \"%0128d\" 0 >&2",
                &[],
                None,
                Duration::from_secs(5),
                64,
            )
            .unwrap_err();
        assert!(
            matches!(err, SshError::Attention(ref m) if m.contains("exceeded")),
            "{err:?}"
        );
    }
}
