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
use russh::keys::ssh_key::public::{EcdsaPublicKey, KeyData};
use russh::keys::{HashAlg, PublicKey, PublicKeyOrCertificate};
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
    client::Config {
        keepalive_interval: Some(Duration::from_secs(15)),
        keepalive_max: 3,
        nodelay: true,
        // Our order wins negotiation: delayed zlib where the server has it, else none.
        preferred: client_preferred_for(ssh_compression),
        ..Default::default()
    }
}

/// Hard cap on buffered remote command output in [`Session::exec`] and [`Session::run`].
const MAX_EXEC_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum rounds for `keyboard-interactive` authentication.
const MAX_KBI_ROUNDS: usize = 8;
/// Default timeout while waiting for an interactive Tailscale SSH check-URL browser approval.
const CHECK_APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

/// Thread-safe, non-blocking cancellation signal for SSH connection and authentication.
#[derive(Default)]
pub struct CancelToken {
    cancelled: AtomicBool,
    notify: tokio::sync::Notify,
}

impl CancelToken {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// Interactive authentication callbacks for [`AuthOptions`].
pub trait AuthCallback: Send + Sync + 'static {
    /// Non-blocking notification invoked when Tailscale SSH supplies a validated `https://`
    /// check/approval URL while the SSH session stays open awaiting approval.
    fn on_check_url(&self, _url: &str) {}
}

/// Authentication configuration for [`Session::connect_checked_with_auth`] and
/// [`connect_with_auth`].
#[derive(Clone, Default)]
pub struct AuthOptions {
    pub device_key: Option<Arc<dyn DeviceKey>>,
    pub allow_tailscale_ssh: bool,
    pub skip_device_key: bool,
    pub callback: Option<Arc<dyn AuthCallback>>,
    pub cancel: Option<Arc<CancelToken>>,
    pub check_timeout: Option<Duration>,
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
}

/// A connected, authenticated ssh session. Blocking API; the session runs on its own runtime.
pub struct Session {
    rt: tokio::runtime::Runtime,
    handle: Handle<Handler>,
}

impl Session {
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

    /// Like [`Session::connect_checked_with`], with explicit authentication options (Tailscale SSH
    /// `none`/check-URL approval and cancellation).
    pub fn connect_checked_with_auth(
        target: &Target,
        auth: AuthOptions,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError> {
        Self::connect_transport(
            ConnectTransport::Tcp((target.host.clone(), target.port)),
            target,
            auth,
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
        Self::connect_transport(
            ConnectTransport::Fd(fd),
            target,
            auth,
            timeout,
            ssh_compression,
        )
    }

    async fn await_handshake(
        fut: impl Future<Output = Result<Handle<Handler>, russh::Error>>,
        timeout: Duration,
        cancel: Option<&CancelToken>,
        rejection: &std::sync::Mutex<Option<HostKeyRejection>>,
        pinned_any: bool,
    ) -> Result<Handle<Handler>, SessionError> {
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
                Err(SshError::Transient(format!("ssh: {e}")).into())
            }
            Ok(Ok(h)) => Ok(h),
        }
    }

    fn connect_transport(
        transport: ConnectTransport,
        target: &Target,
        auth: AuthOptions,
        timeout: Duration,
        ssh_compression: bool,
    ) -> Result<Session, SessionError> {
        let allow_tailscale_ssh = target.allow_tailscale_ssh || auth.allow_tailscale_ssh;
        if auth.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err(SessionError::AuthCancelled);
        }
        let device_key = if auth.skip_device_key {
            None
        } else {
            auth.device_key
        };
        let public = match &device_key {
            Some(k) => Some(public_key(k.as_ref())?),
            None => None,
        };
        if !allow_tailscale_ssh && device_key.is_none() {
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
        let callback = auth.callback;
        let cancel = auth.cancel;
        let check_timeout = auth.check_timeout.unwrap_or(CHECK_APPROVAL_TIMEOUT);
        let result = rt.block_on(async move {
            let cancel_ref = cancel.as_deref();
            let mut handle = match transport {
                ConnectTransport::Tcp(addr) => {
                    Self::await_handshake(
                        client::connect(config, addr, handler),
                        timeout,
                        cancel_ref,
                        &rejection,
                        pinned_any,
                    )
                    .await?
                }
                ConnectTransport::Fd(fd) => {
                    let socket = UnixStream::from(fd);
                    socket
                        .set_nonblocking(true)
                        .map_err(|e| SshError::Transient(format!("ssh: socket: {e}")))?;
                    let stream = tokio::net::UnixStream::from_std(socket)
                        .map_err(|e| SshError::Transient(format!("ssh: socket: {e}")))?;
                    Self::await_handshake(
                        client::connect_stream(config, stream, handler),
                        timeout,
                        cancel_ref,
                        &rejection,
                        pinned_any,
                    )
                    .await?
                }
            };
            Self::authenticate_session(
                &mut handle,
                &user,
                device_key,
                public,
                allow_tailscale_ssh,
                callback,
                cancel_ref,
                &auth_banners,
                timeout,
                check_timeout,
            )
            .await?;
            Ok(handle)
        });
        match result {
            Ok(handle) => Ok(Session { rt, handle }),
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
        allow_tailscale_ssh: bool,
        callback: Option<Arc<dyn AuthCallback>>,
        cancel: Option<&CancelToken>,
        auth_banners: &std::sync::Mutex<Vec<String>>,
        timeout: Duration,
        check_timeout: Duration,
    ) -> Result<(), SessionError> {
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
                    if let Some(cb) = &callback {
                        cb.on_check_url(&url);
                    }
                }
            }
            Ok(())
        };

        let mut remaining_methods: Option<MethodSet> = None;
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
                        } else {
                            SessionError::AuthFailed("no supported authentication methods".into())
                        });
                    }
                    remaining_methods = Some(rem);
                }
            }
        }

        // Try DeviceKey before keyboard-interactive unless a Tailscale check URL was already
        // advertised in the banner or the server explicitly excluded publickey.
        let try_publickey = seen_check_url.is_none()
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
                    if !allow_tailscale_ssh || rem.is_empty() || handle.is_closed() {
                        if let Some(url) = seen_check_url {
                            return Err(SessionError::TailscaleCheckRequired(url));
                        }
                        return Err(SessionError::KeyRejected);
                    }
                    remaining_methods = Some(rem);
                }
            }
        }

        if allow_tailscale_ssh
            && (seen_check_url.is_some()
                || remaining_methods
                    .as_ref()
                    .is_some_and(|rem| rem.contains(&MethodKind::KeyboardInteractive)))
        {
            if let Some(url) = &seen_check_url
                && callback.is_none()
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
                    return Err(SessionError::KeyRejected);
                }
                Ok(Err(e)) => {
                    if let Some(url) = seen_check_url {
                        return Err(SessionError::TailscaleCheckRequired(url));
                    }
                    return Err(SshError::Transient(format!("ssh: {e}")).into());
                }
                Ok(Ok(r)) => r,
            };

            for _ in 0..MAX_KBI_ROUNDS {
                match resp {
                    KeyboardInteractiveAuthResponse::Success => return Ok(()),
                    KeyboardInteractiveAuthResponse::Failure { .. } => {
                        if let Some(url) = seen_check_url {
                            return Err(SessionError::TailscaleCheckRequired(url));
                        }
                        return Err(if device_key.is_some() {
                            SessionError::KeyRejected
                        } else {
                            SessionError::AuthFailed("authentication failed".into())
                        });
                    }
                    KeyboardInteractiveAuthResponse::InfoRequest {
                        name,
                        instructions,
                        prompts,
                    } => {
                        // Tailscale SSH check mode sends a promptless InfoRequest (`prompts: []`)
                        // carrying the approval URL in `instructions` / `name` (or an earlier
                        // auth banner). Never auto-answer non-empty prompts with empty strings,
                        // and never treat URLs inside interactive prompts as check URLs.
                        if !prompts.is_empty() {
                            // Never prompt for passwords or arbitrary secrets on managed `.ssh` hosts.
                            return Err(if device_key.is_some() {
                                SessionError::KeyRejected
                            } else {
                                SessionError::AuthFailed(
                                    "host requires interactive authentication without a check URL"
                                        .into(),
                                )
                            });
                        }
                        let found_url = extract_https_check_url(&instructions)
                            .or_else(|| extract_https_check_url(&name));
                        if let Some(url) = found_url
                            && seen_check_url.as_deref() != Some(url.as_str())
                        {
                            seen_check_url = Some(url.clone());
                            if let Some(cb) = &callback {
                                cb.on_check_url(&url);
                            }
                        }
                        if let Some(url) = &seen_check_url
                            && callback.is_none()
                        {
                            return Err(SessionError::TailscaleCheckRequired(url.clone()));
                        }
                        let wait_timeout = if seen_check_url.is_some() {
                            check_timeout
                        } else {
                            timeout
                        };
                        let next = await_cancellable(
                            tokio::time::timeout(
                                wait_timeout,
                                handle.authenticate_keyboard_interactive_respond(Vec::new()),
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
                                return Err(SessionError::KeyRejected);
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
            return Err(SessionError::AuthFailed(
                "keyboard-interactive authentication exceeded maximum rounds".into(),
            ));
        }

        if let Some(url) = seen_check_url {
            return Err(SessionError::TailscaleCheckRequired(url));
        }
        Err(if device_key.is_some() {
            SessionError::KeyRejected
        } else {
            SessionError::AuthFailed("authentication failed".into())
        })
    }

    pub fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    /// Opens a channel to the Unix socket `path` on the host and relays it to one end of a
    /// socket pair, returned. The relay ends when either side closes.
    pub fn open_socket(&self, path: &str) -> Result<UnixStream, SshError> {
        let channel = self
            .rt
            .block_on(async {
                tokio::time::timeout(
                    CONNECT_TIMEOUT,
                    self.handle.channel_open_direct_streamlocal(path),
                )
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
        let (ours, theirs) =
            UnixStream::pair().map_err(|e| SshError::Attention(format!("socket pair: {e}")))?;
        theirs
            .set_nonblocking(true)
            .map_err(|e| SshError::Attention(format!("socket pair: {e}")))?;
        let _guard = self.rt.enter();
        let mut theirs = tokio::net::UnixStream::from_std(theirs)
            .map_err(|e| SshError::Attention(format!("socket pair: {e}")))?;
        self.rt.spawn(async move {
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
            .rt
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
        let ch = self
            .rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(20), open).await })
            .map_err(|_| SshError::Transient("ssh: the shell did not start".into()))?
            .map_err(|e| SshError::Transient(format!("ssh: shell: {e}")))?
            .map_err(|refused| SshError::Attention(format!("ssh: {refused}")))?;
        let (mut read, write) = ch.split();
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.rt.spawn(async move {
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
        self.rt.spawn(async move {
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
        let _ = self
            .rt
            .block_on(self.handle.disconnect(Disconnect::ByApplication, "", "en"));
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
            .rt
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

/// Why [`Session::connect_checked`] failed.
#[derive(Debug)]
pub enum SessionError {
    Ssh(SshError),
    /// The host showed this key (`SHA256:` fingerprint) and none is trusted for it yet.
    UnknownHostKey(String),
    /// The host showed this key, not one of those trusted for it.
    HostKeyChanged(String),
    /// The host presented an OpenSSH host certificate, which is not supported.
    UnsupportedHostCertificate,
    /// The host did not accept the device's key.
    KeyRejected,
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
            SessionError::UnsupportedHostCertificate => SshError::Attention(
                "the host presented an OpenSSH host certificate, which is not supported".into(),
            ),
            SessionError::KeyRejected => SshError::Attention(KEY_REJECTED.into()),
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
            SessionError::UnsupportedHostCertificate => f.write_str(
                "the host presented an OpenSSH host certificate, which is not supported",
            ),
            SessionError::KeyRejected => f.write_str(
                "the host did not accept this device's key; add it to ~/.ssh/authorized_keys there",
            ),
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
    pub session: Session,
}

/// What the app says in `Hello` over ssh besides the build's capabilities: a phone that pages
/// between panes, takes the time of each agent's last report (`PaneActivity`) like its tailnet
/// connection, and takes deflated events.
pub const MOBILE_CAPABILITIES: &[&str] = &[
    thurm_proto::CAP_MOBILE,
    thurm_proto::CAP_PANE_PAGER,
    thurm_proto::CAP_AGENT_ACTIVITY,
    thurm_proto::CAP_PENDING_PROMPT,
    thurm_proto::CAP_MOBILE_CLIPBOARD,
    thurm_proto::CAP_DEFLATE,
    thurm_proto::CAP_DEFLATE_V2,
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
    // `MOBILE_CAPABILITIES` already includes `CAP_DEFLATE`; disable SSH transport compression
    // to avoid double-compressing daemon frames.
    let session = Session::connect_checked_with_auth(target, auth, CONNECT_TIMEOUT, false)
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
    // `MOBILE_CAPABILITIES` already includes `CAP_DEFLATE`; disable SSH transport compression
    // to avoid double-compressing daemon frames.
    let session = Session::connect_fd_checked_with_auth(fd, target, auth, CONNECT_TIMEOUT, false)
        .map_err(map_session_error)?;
    connect_remote(session, target, client_name, on_event, on_disconnect)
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
    let host = thurm_remote::probe(&session).map_err(ConnectError::Ssh)?;
    let socket = match (&target.socket, &host.info) {
        (Some(s), _) => s.clone(),
        (None, Some(info)) => info.socket.clone(),
        (None, None) => return Err(ConnectError::NotInstalled),
    };
    thurm_remote::start_daemon(&session, &socket).map_err(ConnectError::Ssh)?;
    let stream = session.open_socket(&socket).map_err(ConnectError::Ssh)?;
    let client = Client::from_stream_timeout(
        stream,
        client_name,
        false,
        MOBILE_CAPABILITIES,
        Some(HELLO_TIMEOUT),
        on_event,
        on_disconnect,
    )
    .map_err(ConnectError::Daemon)?;
    Ok(Remote {
        client,
        host,
        session,
    })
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
        assert!(!with_ssh_comp.compression.contains(&compression::ZLIB_LEGACY));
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
