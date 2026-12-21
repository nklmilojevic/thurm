//! The iOS app's connections: a paired host's daemon over an in-process ssh session
//! (`thurm-ssh`), with the device key held by the app (see `thurm_device_key`), or over
//! Tailscale where the daemon serves there (`thurm-tailnet-client`), and a host without Thurm,
//! served by a daemon in the app (`thurm-direct`).

use std::ffi::{c_char, c_int, c_void};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use crate::{
    Ctx, into_c, map_direct_connect_error, new_connection, opt_str, thurm_client, thurm_event_cb,
    thurm_frame_cb,
};

/// What the app says in `Hello` besides the build's capabilities: a phone that pages between
/// panes (the iPad too, holding the panes it shows), and takes the time of each agent's last
/// report (`PaneActivity`; a daemon without it sends `PaneInfo`). Direct mode (`thurm-direct`)
/// keeps `PaneIdentity` and does not run daemon agent tracking or daemon plugin blocks;
/// `REMOTE_CAPABILITIES`, `REMOTE_CAPABILITIES_NO_PORTS`, and `thurm-ssh`'s `MOBILE_CAPABILITIES`
/// / `MOBILE_CAPABILITIES_NO_DEFLATE` advertise `CAP_AGENT_STATUS_SINCE` and
/// `CAP_PLUGIN_BLOCK_LAYOUT` to `thurmd`.
const APP_CAPABILITIES: &[&str] = &[
    thurm_proto::CAP_MOBILE,
    thurm_proto::CAP_PANE_PAGER,
    thurm_proto::CAP_AGENT_ACTIVITY,
    thurm_proto::CAP_PANE_TITLES,
    thurm_proto::CAP_PANE_UID,
    thurm_proto::CAP_PENDING_PROMPT,
    thurm_proto::CAP_MOBILE_CLIPBOARD,
];

/// [`APP_CAPABILITIES`] for a daemon across the network (the tailnet), which deflates its events
/// for the app and carries port forwarding events when secondary streams are available. The
/// in-app daemon of `thurm_direct_connect` is no such connection.
const REMOTE_CAPABILITIES: &[&str] = &[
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

/// [`REMOTE_CAPABILITIES`] without [`thurm_proto::CAP_PORT_EVENTS`] or
/// [`thurm_proto::CAP_MOBILE_EXT_FORWARDS`], used for dialer-less FD connections that have no
/// secondary-stream opener.
const REMOTE_CAPABILITIES_NO_PORTS: &[&str] = &[
    thurm_proto::CAP_MOBILE,
    thurm_proto::CAP_PANE_PAGER,
    thurm_proto::CAP_AGENT_ACTIVITY,
    thurm_proto::CAP_AGENT_STATUS_SINCE,
    thurm_proto::CAP_PANE_UID,
    thurm_proto::CAP_PENDING_PROMPT,
    thurm_proto::CAP_MOBILE_CLIPBOARD,
    thurm_proto::CAP_MOBILE_EXT_UI,
    thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT,
    thurm_proto::CAP_DEFLATE,
    thurm_proto::CAP_DEFLATE_V2,
];

/// The device's ssh key, held by the app (a Secure Enclave P-256 key). `sign` writes the
/// 64-byte `r || s` ECDSA/SHA-256 signature of `data` to `sig` and returns true, or false when
/// the user declined; it is called on a background thread and may block (Face ID).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct thurm_device_key {
    pub ctx: *mut c_void,
    /// Uncompressed SEC1 point, 65 bytes.
    pub public_sec1: *const u8,
    pub public_len: usize,
    pub sign: Option<
        unsafe extern "C" fn(ctx: *mut c_void, data: *const u8, len: usize, sig: *mut u8) -> bool,
    >,
}

/// Teardown callback for [`thurm_device_key::ctx`], invoked once when Rust releases its last
/// reference to the key (including early errors, failed connects after any detached signing/dial
/// threads exit, and normal disconnects).
pub type thurm_key_drop_cb = Option<unsafe extern "C" fn(ctx: *mut c_void)>;

struct KeyCtxGuard {
    ctx: Ctx,
    on_drop: thurm_key_drop_cb,
}

impl KeyCtxGuard {
    fn new(ctx: *mut c_void, on_drop: thurm_key_drop_cb) -> Self {
        Self {
            ctx: Ctx(ctx),
            on_drop,
        }
    }
}

impl Drop for KeyCtxGuard {
    fn drop(&mut self) {
        if let Some(cb) = self.on_drop.take() {
            unsafe { cb(self.ctx.0) };
        }
    }
}

struct AppKey {
    key_guard: KeyCtxGuard,
    public: Vec<u8>,
    sign: unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut u8) -> bool,
}

impl thurm_ssh::DeviceKey for AppKey {
    fn public_sec1(&self) -> Vec<u8> {
        self.public.clone()
    }

    fn sign(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        let mut sig = vec![0u8; 64];
        if unsafe {
            (self.sign)(
                self.key_guard.ctx.0,
                data.as_ptr(),
                data.len(),
                sig.as_mut_ptr(),
            )
        } {
            Ok(sig)
        } else {
            Err("the device key did not sign (declined or unavailable)".into())
        }
    }
}

/// Cancellation handle for in-flight connects and interactive SSH authentication.
pub struct thurm_cancel_token(Arc<thurm_ssh::CancelToken>);

/// Allocates a new cancellation token. Free with [`thurm_cancel_token_free`].
#[unsafe(no_mangle)]
pub extern "C" fn thurm_cancel_token_new() -> *mut thurm_cancel_token {
    Box::into_raw(Box::new(thurm_cancel_token(thurm_ssh::CancelToken::new())))
}

/// Signals cancellation on `token`. Thread-safe and non-blocking.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_cancel_token_cancel(token: *mut thurm_cancel_token) {
    if !token.is_null() {
        unsafe { (*token).0.cancel() };
    }
}

/// Frees a cancellation token allocated by [`thurm_cancel_token_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_cancel_token_free(token: *mut thurm_cancel_token) {
    if !token.is_null() {
        drop(unsafe { Box::from_raw(token) });
    }
}

/// Opaque builder for responses inside [`thurm_auth_prompt_cb`].
pub struct thurm_prompt_reply {
    answers: Vec<thurm_ssh::SecretString>,
}

/// Appends one UTF-8 response (`len` bytes, non-NULL even when `len == 0` for an empty answer).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_prompt_reply_push(
    reply: *mut thurm_prompt_reply,
    utf8: *const u8,
    len: usize,
) -> bool {
    if reply.is_null() || utf8.is_null() {
        return false;
    }
    let bytes = unsafe { std::slice::from_raw_parts(utf8, len) };
    let Ok(secret) = thurm_ssh::SecretString::from_utf8(bytes) else {
        return false;
    };
    unsafe { (*reply).answers.push(secret) };
    true
}

/// Interactive auth callback invoked on a background connect thread for password,
/// `keyboard-interactive`, or encrypted-key passphrase prompts.
pub type thurm_auth_prompt_cb = Option<
    unsafe extern "C" fn(
        auth_ctx: *mut c_void,
        request_json: *const c_char,
        reply: *mut thurm_prompt_reply,
    ) -> bool,
>;

/// Non-blocking notification invoked on a background connect thread when Tailscale SSH supplies a
/// validated `https://` check/approval URL. Return promptly after dispatching UI presentation.
pub type thurm_auth_url_cb = Option<unsafe extern "C" fn(auth_ctx: *mut c_void, url: *const c_char)>;

/// Teardown callback for [`thurm_ssh_auth::auth_ctx`], invoked once when Rust releases its last
/// reference (including early validation errors and detached auth threads).
pub type thurm_auth_drop_cb = Option<unsafe extern "C" fn(auth_ctx: *mut c_void)>;

/// Authentication options for `thurm_ssh_connect_*_with_auth` and `thurm_direct_connect_*_with_auth`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct thurm_ssh_auth {
    pub auth_ctx: *mut c_void,
    pub auth_drop: thurm_auth_drop_cb,
    pub on_prompt: thurm_auth_prompt_cb,
    pub on_check_url: thurm_auth_url_cb,
    pub cancel: *const thurm_cancel_token,
    pub password: *const u8,
    pub password_len: usize,
    pub private_key_pem: *const u8,
    pub private_key_pem_len: usize,
    pub key_passphrase: *const u8,
    pub key_passphrase_len: usize,
    pub allow_tailscale_ssh: bool,
    pub skip_device_key: bool,
}

struct AuthCtxGuard {
    ctx: Ctx,
    on_drop: thurm_auth_drop_cb,
}

impl AuthCtxGuard {
    fn new(ctx: *mut c_void, on_drop: thurm_auth_drop_cb) -> Self {
        Self {
            ctx: Ctx(ctx),
            on_drop,
        }
    }
}

impl Drop for AuthCtxGuard {
    fn drop(&mut self) {
        if let Some(cb) = self.on_drop.take() {
            unsafe { cb(self.ctx.0) };
        }
    }
}

struct FfiAuthCallback {
    _guard: Arc<AuthCtxGuard>,
    on_prompt: thurm_auth_prompt_cb,
    on_check_url: thurm_auth_url_cb,
}

impl thurm_ssh::AuthCallback for FfiAuthCallback {
    fn supports_check_url(&self) -> bool {
        self.on_check_url.is_some()
    }

    fn on_check_url(&self, url: &str) {
        if let (Some(cb), Ok(c_url)) = (self.on_check_url, std::ffi::CString::new(url)) {
            unsafe { cb(self._guard.ctx.0, c_url.as_ptr()) };
        }
    }

    fn supports_prompt(&self) -> bool {
        self.on_prompt.is_some()
    }

    fn on_prompt(&self, request: thurm_ssh::PromptRequest) -> thurm_ssh::PromptOutcome {
        let Some(cb) = self.on_prompt else {
            return thurm_ssh::PromptOutcome::Unsupported;
        };
        let prompts: Vec<serde_json::Value> = request
            .prompts
            .iter()
            .map(|p| serde_json::json!({ "prompt": p.prompt, "echo": p.echo }))
            .collect();
        let json = serde_json::json!({
            "kind": request.kind.as_str(),
            "name": request.name,
            "instructions": request.instructions,
            "prompts": prompts,
        })
        .to_string();
        let Ok(c_req) = std::ffi::CString::new(json) else {
            return thurm_ssh::PromptOutcome::Cancelled;
        };
        let mut reply = thurm_prompt_reply {
            answers: Vec::with_capacity(request.prompts.len()),
        };
        let ok = unsafe { cb(self._guard.ctx.0, c_req.as_ptr(), &mut reply) };
        if ok {
            thurm_ssh::PromptOutcome::Answered(std::mem::take(&mut reply.answers))
        } else {
            thurm_ssh::PromptOutcome::Cancelled
        }
    }
}

fn auth_has_direct_only_fields(auth: *const thurm_ssh_auth) -> bool {
    if auth.is_null() {
        return false;
    }
    let a = unsafe { *auth };
    !a.password.is_null()
        || !a.private_key_pem.is_null()
        || !a.key_passphrase.is_null()
        || a.on_prompt.is_some()
}

fn build_auth_options(
    auth: *const thurm_ssh_auth,
    target_allow_tailscale: bool,
) -> (Option<Arc<AuthCtxGuard>>, thurm_ssh::AuthOptions) {
    if auth.is_null() {
        return (
            None,
            thurm_ssh::AuthOptions {
                allow_tailscale_ssh: target_allow_tailscale,
                ..Default::default()
            },
        );
    }
    let a = unsafe { *auth };
    let guard = Arc::new(AuthCtxGuard::new(a.auth_ctx, a.auth_drop));
    let cancel = (!a.cancel.is_null()).then(|| unsafe { (*a.cancel).0.clone() });
    let callback: Option<Arc<dyn thurm_ssh::AuthCallback>> = a.on_check_url.map(|_| {
        Arc::new(FfiAuthCallback {
            _guard: guard.clone(),
            on_prompt: None,
            on_check_url: a.on_check_url,
        }) as Arc<dyn thurm_ssh::AuthCallback>
    });
    let opts = thurm_ssh::AuthOptions {
        device_key: None,
        allow_tailscale_ssh: target_allow_tailscale || a.allow_tailscale_ssh,
        skip_device_key: a.skip_device_key,
        callback,
        cancel,
        check_timeout: None,
    };
    (Some(guard), opts)
}

fn build_direct_auth(
    auth: *const thurm_ssh_auth,
    auth_guard: Option<&Arc<AuthCtxGuard>>,
    target_allow_tailscale: bool,
) -> Result<thurm_ssh::DirectAuth, (&'static str, String)> {
    if auth.is_null() {
        return Ok(thurm_ssh::DirectAuth {
            base: thurm_ssh::AuthOptions {
                allow_tailscale_ssh: target_allow_tailscale,
                ..Default::default()
            },
            ..Default::default()
        });
    }
    let a = unsafe { *auth };
    let cancel = (!a.cancel.is_null()).then(|| unsafe { (*a.cancel).0.clone() });
    let callback: Option<Arc<dyn thurm_ssh::AuthCallback>> =
        if a.on_check_url.is_some() || a.on_prompt.is_some() {
            let guard = auth_guard.expect("auth_guard present when auth is non-null");
            Some(Arc::new(FfiAuthCallback {
                _guard: guard.clone(),
                on_prompt: a.on_prompt,
                on_check_url: a.on_check_url,
            }) as Arc<dyn thurm_ssh::AuthCallback>)
        } else {
            None
        };
    let password = if !a.password.is_null() {
        let slice = unsafe { std::slice::from_raw_parts(a.password, a.password_len) };
        Some(
            thurm_ssh::SecretString::from_utf8(slice)
                .map_err(|_| ("auth_failed", "password must be valid UTF-8".to_owned()))?,
        )
    } else {
        None
    };
    let private_key_pem = if !a.private_key_pem.is_null() {
        let slice = unsafe { std::slice::from_raw_parts(a.private_key_pem, a.private_key_pem_len) };
        Some(thurm_ssh::SecretBytes::new(slice.to_vec()))
    } else {
        None
    };
    let key_passphrase = if !a.key_passphrase.is_null() {
        let slice = unsafe { std::slice::from_raw_parts(a.key_passphrase, a.key_passphrase_len) };
        Some(
            thurm_ssh::SecretString::from_utf8(slice)
                .map_err(|_| ("bad_passphrase", "passphrase must be valid UTF-8".to_owned()))?,
        )
    } else {
        None
    };
    Ok(thurm_ssh::DirectAuth {
        base: thurm_ssh::AuthOptions {
            device_key: None,
            allow_tailscale_ssh: target_allow_tailscale || a.allow_tailscale_ssh,
            skip_device_key: a.skip_device_key,
            callback,
            cancel,
            check_timeout: None,
        },
        password,
        private_key: None,
        private_key_pem,
        key_passphrase,
        agent_socket: None,
    })
}

unsafe fn app_key(key: &thurm_device_key, key_guard: KeyCtxGuard) -> Result<Arc<AppKey>, String> {
    let sign = key.sign.ok_or("no signing function")?;
    if key.public_sec1.is_null() || key.public_len == 0 {
        return Err("no public key".into());
    }
    let public = unsafe { std::slice::from_raw_parts(key.public_sec1, key.public_len) }.to_vec();
    Ok(Arc::new(AppKey {
        key_guard,
        public,
        sign,
    }))
}

fn set_err(err: *mut *mut c_char, e: String) {
    if !err.is_null() {
        unsafe { *err = into_c(e) };
    }
}

fn take_open_fd(fd: c_int) -> Option<OwnedFd> {
    if fd < 0 {
        return None;
    }
    // Verify `fd` is actually open before wrapping in `OwnedFd` so an invalid or already-closed
    // positive descriptor fails cleanly instead of aborting on `OwnedFd::drop`.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
        return None;
    }
    // SAFETY: `fd` is non-negative, verified open, and ownership is transferred by the caller.
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

const MOBILE_KEEPALIVE_EVERY: std::time::Duration = std::time::Duration::from_secs(15);
const MOBILE_KEEPALIVE_SILENT_LIMIT: std::time::Duration = std::time::Duration::from_secs(45);

fn enable_mobile_keepalive(client: &Arc<::thurm_client::Client>) {
    client.enable_keepalive(MOBILE_KEEPALIVE_EVERY, MOBILE_KEEPALIVE_SILENT_LIMIT);
}

/// `thurm_ssh_connect`'s failure, as the JSON `thurm_direct_connect` uses.
fn ssh_failure(kind: &str, message: impl std::fmt::Display, fingerprint: Option<&str>) -> String {
    match fingerprint {
        Some(fp) => serde_json::json!({
            "kind": kind,
            "message": message.to_string(),
            "fingerprint": fp,
        })
        .to_string(),
        None => serde_json::json!({
            "kind": kind,
            "message": message.to_string(),
        })
        .to_string(),
    }
}

fn map_ssh_connect_error(e: &thurm_ssh::ConnectError) -> String {
    match e {
        thurm_ssh::ConnectError::KeyRejected => ssh_failure("key_rejected", e, None),
        thurm_ssh::ConnectError::NotInstalled => ssh_failure("not_installed", e, None),
        thurm_ssh::ConnectError::UnknownHostKey(fp) => ssh_failure("unknown_host_key", e, Some(fp)),
        thurm_ssh::ConnectError::HostKeyChanged(fp) => ssh_failure("host_key_changed", e, Some(fp)),
        thurm_ssh::ConnectError::UnsupportedHostCertificate => {
            ssh_failure("unsupported_host_key", e, None)
        }
        thurm_ssh::ConnectError::TailscaleCheckRequired(url) => serde_json::json!({
            "kind": "tailscale_check_required",
            "message": e.to_string(),
            "url": url,
        })
        .to_string(),
        thurm_ssh::ConnectError::AuthCancelled => ssh_failure("auth_cancelled", e, None),
        thurm_ssh::ConnectError::AuthFailed(_) => ssh_failure("auth_failed", e, None),
        thurm_ssh::ConnectError::Daemon(::thurm_client::ClientError::Daemon(msg))
            if msg.contains("protocol mismatch:") =>
        {
            ssh_failure("protocol_mismatch", e, None)
        }
        _ => ssh_failure("failed", e, None),
    }
}

/// Connects to a paired host's daemon. `target_json`:
/// `{"host","port","user","host_keys":["SHA256:…"],"socket"?}`. Blocks while connecting (ssh,
/// probe, daemon start, Hello), so call it off the main thread. NULL with `err` set on failure
/// (free it): JSON `{"kind","message","fingerprint"?}`, `kind` being `"key_rejected"` (the host
/// does not have the device's key yet), `"not_installed"` (no `thurm` there),
/// `"unknown_host_key"` (unpinned target; with `"fingerprint"` set),
/// `"host_key_changed"` (with `"fingerprint"` set), `"unsupported_host_key"`,
/// `"protocol_mismatch"` or `"failed"`.
/// Otherwise a client like `thurm_connect`'s, freed with `thurm_disconnect`, which also closes the
/// ssh session.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_ssh_connect(
    target_json: *const c_char,
    key: thurm_device_key,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        thurm_ssh_connect_with_key_drop(
            target_json,
            key,
            None,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like [`thurm_ssh_connect`], invoking `key_drop(key.ctx)` once Rust releases its last
/// reference to `key`.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_ssh_connect_with_key_drop(
    target_json: *const c_char,
    key: thurm_device_key,
    key_drop: thurm_key_drop_cb,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        ssh_connect_inner(
            None,
            target_json,
            key,
            key_drop,
            std::ptr::null(),
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like [`thurm_ssh_connect_with_key_drop`], taking `auth` (for example `allow_tailscale_ssh`,
/// `on_check_url`, and `cancel`).
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_ssh_connect_with_auth(
    target_json: *const c_char,
    key: thurm_device_key,
    key_drop: thurm_key_drop_cb,
    auth: *const thurm_ssh_auth,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        ssh_connect_inner(
            None,
            target_json,
            key,
            key_drop,
            auth,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like [`thurm_ssh_connect`], over an already-connected stream socket `fd` (for example from an
/// embedded Tailscale dial). Takes ownership of `fd` unconditionally (`fd < 0` fails closed;
/// otherwise `fd` is closed when the connection ends or immediately on error).
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_ssh_connect_fd(
    fd: c_int,
    target_json: *const c_char,
    key: thurm_device_key,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        thurm_ssh_connect_fd_with_key_drop(
            fd,
            target_json,
            key,
            None,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like [`thurm_ssh_connect_fd`], invoking `key_drop(key.ctx)` once Rust releases its last
/// reference to `key`.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_ssh_connect_fd_with_key_drop(
    fd: c_int,
    target_json: *const c_char,
    key: thurm_device_key,
    key_drop: thurm_key_drop_cb,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        thurm_ssh_connect_fd_with_auth(
            fd,
            target_json,
            key,
            key_drop,
            std::ptr::null(),
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like [`thurm_ssh_connect_fd_with_key_drop`], taking `auth` (for example `allow_tailscale_ssh`,
/// `on_check_url`, and `cancel`).
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_ssh_connect_fd_with_auth(
    fd: c_int,
    target_json: *const c_char,
    key: thurm_device_key,
    key_drop: thurm_key_drop_cb,
    auth: *const thurm_ssh_auth,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    crate::ignore_sigpipe();
    let Some(fd) = take_open_fd(fd) else {
        let _key_guard = KeyCtxGuard::new(key.ctx, key_drop);
        let (_auth_guard, _) = build_auth_options(auth, false);
        set_err(err, ssh_failure("failed", "no socket", None));
        return std::ptr::null_mut();
    };
    unsafe {
        ssh_connect_inner(
            Some(fd),
            target_json,
            key,
            key_drop,
            auth,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn ssh_connect_inner(
    fd: Option<OwnedFd>,
    target_json: *const c_char,
    key: thurm_device_key,
    key_drop: thurm_key_drop_cb,
    auth: *const thurm_ssh_auth,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    crate::ignore_sigpipe();
    let key_guard = KeyCtxGuard::new(key.ctx, key_drop);
    let (_auth_guard, mut auth_opts) = build_auth_options(auth, false);
    if auth_has_direct_only_fields(auth) {
        set_err(
            err,
            ssh_failure(
                "auth_failed",
                "password and imported key authentication are only supported on direct hosts",
                None,
            ),
        );
        return std::ptr::null_mut();
    }
    let target = match unsafe { opt_str(target_json) }
        .ok_or_else(|| "no target".to_owned())
        .and_then(|j| serde_json::from_str::<thurm_ssh::Target>(j).map_err(|e| e.to_string()))
    {
        Ok(t) => t,
        Err(e) => {
            set_err(err, ssh_failure("failed", format!("bad target: {e}"), None));
            return std::ptr::null_mut();
        }
    };
    if fd.is_some() && target.wireguard.is_some() {
        set_err(
            err,
            ssh_failure(
                "failed",
                "wireguard cannot be combined with an fd connection",
                None,
            ),
        );
        return std::ptr::null_mut();
    }
    auth_opts.allow_tailscale_ssh |= target.allow_tailscale_ssh;
    if !auth_opts.skip_device_key {
        if key.sign.is_some() || !auth_opts.allow_tailscale_ssh {
            match unsafe { app_key(&key, key_guard) } {
                Ok(k) => auth_opts.device_key = Some(k),
                Err(e) => {
                    set_err(err, ssh_failure("failed", e, None));
                    return std::ptr::null_mut();
                }
            }
        } else {
            drop(key_guard);
        }
    } else {
        drop(key_guard);
    }
    let name = unsafe { opt_str(client_name) }
        .unwrap_or("Thurm iOS")
        .to_owned();
    let ssh_key_host = format!("ssh:{}:{}", target.host, target.port);
    let mut opener_slot: Option<Arc<dyn ::thurm_client::stream::StreamOpener>> = None;
    let connected = new_connection(on_event, on_frame, ctx, |on_ev, on_disc| {
        let remote = match fd {
            Some(fd) => thurm_ssh::connect_fd_with_auth(fd, &target, auth_opts, &name, on_ev, on_disc),
            None => thurm_ssh::connect_with_auth(&target, auth_opts, &name, on_ev, on_disc),
        }
        .map_err(|e| map_ssh_connect_error(&e))?;
        opener_slot = Some(Arc::new(thurm_ssh::SshStreamOpener {
            session: remote.session.clone(),
            socket: remote.socket,
        }));
        enable_mobile_keepalive(&remote.client);
        let transport: Box<dyn std::any::Any + Send> = Box::new(remote.session);
        Ok((remote.client, Some(transport)))
    });
    match connected {
        Ok(c) => {
            unsafe {
                (*c).opener = opener_slot;
                (*c).shared.set_retention_key(Some(ssh_key_host));
            }
            c
        }
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// Callback invoked off the client lock to dial a new TCP-like socket to the daemon's host for
/// secondary streams (`CAP_TRANSFER` / port forwarding). Returns a newly owned fd (`>= 0`) on
/// success, or `-1` on failure with an optional UTF-8 error message written to `err_buf`.
pub type thurm_tailnet_dial_fd_cb =
    Option<unsafe extern "C" fn(ctx: *mut c_void, err_buf: *mut c_char, err_cap: usize) -> c_int>;

/// Teardown callback for `dial_ctx` passed to `thurm_tailnet_connect*_fd_with_dialer`, invoked
/// once when Rust releases its last reference to the dialer.
pub type thurm_tailnet_dial_drop_cb = Option<unsafe extern "C" fn(ctx: *mut c_void)>;

struct DialCtxGuard {
    ctx: Ctx,
    on_drop: thurm_tailnet_dial_drop_cb,
}

impl DialCtxGuard {
    fn new(ctx: *mut c_void, on_drop: thurm_tailnet_dial_drop_cb) -> Self {
        Self {
            ctx: Ctx(ctx),
            on_drop,
        }
    }
}

impl Drop for DialCtxGuard {
    fn drop(&mut self) {
        if let Some(cb) = self.on_drop.take() {
            unsafe { cb(self.ctx.0) };
        }
    }
}

struct FdDialer {
    guard: DialCtxGuard,
    dial_fd: unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> c_int,
}

fn validate_open_fd(fd: c_int) -> Result<(), std::io::Error> {
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let mut sock_type: c_int = 0;
    let mut len = std::mem::size_of::<c_int>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut sock_type as *mut c_int).cast::<c_void>(),
            &mut len,
        )
    } == -1
    {
        return Err(std::io::Error::last_os_error());
    }
    if sock_type != libc::SOCK_STREAM {
        return Err(std::io::Error::from_raw_os_error(libc::EPROTOTYPE));
    }
    Ok(())
}

impl FdDialer {
    fn dial(&self) -> Result<OwnedFd, ::thurm_client::ClientError> {
        let mut err_buf = vec![0u8; 512];
        let fd = unsafe {
            (self.dial_fd)(
                self.guard.ctx.0,
                err_buf.as_mut_ptr().cast::<c_char>(),
                err_buf.len(),
            )
        };
        if fd >= 0 {
            if let Err(e) = validate_open_fd(fd) {
                if e.raw_os_error() != Some(libc::EBADF) {
                    // SAFETY: `dial_fd` handed over ownership of a newly opened fd and
                    // `validate_open_fd` confirmed it is still open in the fd table.
                    drop(unsafe { OwnedFd::from_raw_fd(fd) });
                }
                return Err(::thurm_client::ClientError::Connect(format!(
                    "tailnet dial returned invalid socket: {e}"
                )));
            }
            // SAFETY: `dial_fd` transfers ownership of a newly opened, open-validated fd.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        if let Some(last) = err_buf.last_mut() {
            *last = 0;
        }
        let msg = unsafe { std::ffi::CStr::from_ptr(err_buf.as_ptr().cast::<c_char>()) }
            .to_string_lossy()
            .trim()
            .to_owned();
        Err(::thurm_client::ClientError::Connect(if msg.is_empty() {
            "tailnet dial failed".into()
        } else {
            msg
        }))
    }
}

enum TailnetMode {
    Wss,
    Plain,
    Fd { plain: bool, dialer: Arc<FdDialer> },
}

struct TailnetStreamOpener {
    session: Arc<thurm_tailnet_client::Session>,
    url: String,
    mode: TailnetMode,
}

impl ::thurm_client::stream::StreamOpener for TailnetStreamOpener {
    fn open_raw(&self, timeout: Duration) -> Result<UnixStream, ::thurm_client::ClientError> {
        let stream = match &self.mode {
            TailnetMode::Wss => self.session.open_secondary(&self.url, timeout),
            TailnetMode::Plain => self.session.open_plain_secondary(&self.url, timeout),
            TailnetMode::Fd { plain, dialer } => {
                let fd = dialer.dial()?;
                if *plain {
                    self.session
                        .open_tailnet_fd_secondary(fd, &self.url, timeout)
                } else {
                    self.session.open_fd_secondary(fd, &self.url, timeout)
                }
            }
        }
        .map_err(|e| ::thurm_client::ClientError::Connect(e.to_string()))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        Ok(stream)
    }
}

fn tailnet_host_key(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("wss://")
        .or_else(|| url.strip_prefix("ws://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    (!host.is_empty()).then(|| format!("host:{host}"))
}

/// Connects to a daemon served over Tailscale: `url` is the pairing code's
/// `wss://<device>.<tailnet>.ts.net/v1/connect` (cleartext `ws://` is rejected; use
/// `thurm_tailnet_connect_plain` for Tailscale IP literals). The phone's own Tailscale carries it;
/// the daemon admits this device by its Tailscale account. Blocks while connecting (at most a few
/// seconds: a device whose Tailscale is off fails fast, to fall back to ssh), so call it off the
/// main thread. NULL with `err` set on failure (free it); otherwise a client like `thurm_connect`'s,
/// freed with `thurm_disconnect`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_tailnet_connect(
    url: *const c_char,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    crate::ignore_sigpipe();
    let Some(url) = (unsafe { opt_str(url) }).map(str::to_owned) else {
        set_err(err, "no address".into());
        return std::ptr::null_mut();
    };
    let name = unsafe { opt_str(client_name) }
        .unwrap_or("Thurm iOS")
        .to_owned();
    let host_key = tailnet_host_key(&url);
    let mode = if url.starts_with("ws://") {
        TailnetMode::Plain
    } else {
        TailnetMode::Wss
    };
    let mut opener_slot: Option<Arc<dyn ::thurm_client::stream::StreamOpener>> = None;
    let connected = new_connection(on_event, on_frame, ctx, |on_ev, on_disc| {
        let remote =
            thurm_tailnet_client::connect(&url, &name, REMOTE_CAPABILITIES, on_ev, on_disc)
                .map_err(|e| e.to_string())?;
        enable_mobile_keepalive(&remote.client);
        let session = Arc::new(remote.session);
        opener_slot = Some(Arc::new(TailnetStreamOpener {
            session: session.clone(),
            url: url.clone(),
            mode,
        }));
        let transport: Box<dyn std::any::Any + Send> = Box::new(session);
        Ok((remote.client, Some(transport)))
    });
    match connected {
        Ok(c) => {
            unsafe {
                (*c).opener = opener_slot;
                (*c).shared.set_retention_key(host_key);
            }
            c
        }
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// Like `thurm_tailnet_connect`, for a daemon's plain listener over the system Tailscale VPN.
/// Strictly requires a `ws://` URL whose host is a Tailscale IP literal (`100.64.0.0/10` or
/// `fd7a:115c:a1e0::/48`) AND an active system Tailscale tunnel interface (`utun*` on Apple /
/// `tailscale*` on Linux), binding the socket directly to that tunnel interface (`IP_BOUND_IF` /
/// `IPV6_BOUND_IF` / `SO_BINDTODEVICE`) and failing closed when the VPN is down or ambiguous.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_tailnet_connect_plain(
    url: *const c_char,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    crate::ignore_sigpipe();
    let Some(url) = (unsafe { opt_str(url) }).map(str::to_owned) else {
        set_err(err, "no address".into());
        return std::ptr::null_mut();
    };
    let name = unsafe { opt_str(client_name) }
        .unwrap_or("Thurm iOS")
        .to_owned();
    let host_key = tailnet_host_key(&url);
    let mut opener_slot: Option<Arc<dyn ::thurm_client::stream::StreamOpener>> = None;
    let connected = new_connection(on_event, on_frame, ctx, |on_ev, on_disc| {
        let remote =
            thurm_tailnet_client::connect_plain(&url, &name, REMOTE_CAPABILITIES, on_ev, on_disc)
                .map_err(|e| e.to_string())?;
        enable_mobile_keepalive(&remote.client);
        let session = Arc::new(remote.session);
        opener_slot = Some(Arc::new(TailnetStreamOpener {
            session: session.clone(),
            url: url.clone(),
            mode: TailnetMode::Plain,
        }));
        let transport: Box<dyn std::any::Any + Send> = Box::new(session);
        Ok((remote.client, Some(transport)))
    });
    match connected {
        Ok(c) => {
            unsafe {
                (*c).opener = opener_slot;
                (*c).shared.set_retention_key(host_key);
            }
            c
        }
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// Like `thurm_tailnet_connect`, over `fd`: a stream socket the app already connected to the
/// daemon's device on port 443, with Tailscale embedded in the app (TailscaleKit's
/// `tailscale_dial`). `url` names the daemon (its host is checked against the certificate).
/// Takes `fd` over: it is closed when the connection ends, or now when connecting fails.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_tailnet_connect_fd(
    fd: c_int,
    url: *const c_char,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    // SAFETY: the caller's pointers and fd are as thurm_tailnet_connect_fd documents.
    unsafe {
        tailnet_connect_fd(
            false,
            fd,
            url,
            None,
            std::ptr::null_mut(),
            None,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like `thurm_tailnet_connect_fd`, but `url` may be `ws://`: for a daemon whose host the
/// tailnet's WireGuard reaches without TLS (a headscale's plain listener, or the host's own
/// `host_listen` address). The socket is dialed the same way, and the same ownership applies.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_tailnet_connect_plain_fd(
    fd: c_int,
    url: *const c_char,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    // SAFETY: the caller upholds thurm_tailnet_connect_plain_fd's contract, as documented.
    unsafe {
        tailnet_connect_fd(
            true,
            fd,
            url,
            None,
            std::ptr::null_mut(),
            None,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like `thurm_tailnet_connect_fd`, plus a dial callback `dial_fd` used to open secondary
/// streams for transfers and port forwarding. `dial_drop(dial_ctx)` runs once when Rust drops
/// its last reference to the dialer.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_tailnet_connect_fd_with_dialer(
    fd: c_int,
    url: *const c_char,
    dial_fd: thurm_tailnet_dial_fd_cb,
    dial_ctx: *mut c_void,
    dial_drop: thurm_tailnet_dial_drop_cb,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    // SAFETY: the caller upholds thurm_tailnet_connect_fd_with_dialer's contract.
    unsafe {
        tailnet_connect_fd(
            false,
            fd,
            url,
            dial_fd,
            dial_ctx,
            dial_drop,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like `thurm_tailnet_connect_plain_fd`, plus a dial callback `dial_fd` used to open secondary
/// streams for transfers and port forwarding. `dial_drop(dial_ctx)` runs once when Rust drops
/// its last reference to the dialer.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_tailnet_connect_plain_fd_with_dialer(
    fd: c_int,
    url: *const c_char,
    dial_fd: thurm_tailnet_dial_fd_cb,
    dial_ctx: *mut c_void,
    dial_drop: thurm_tailnet_dial_drop_cb,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    // SAFETY: the caller upholds thurm_tailnet_connect_plain_fd_with_dialer's contract.
    unsafe {
        tailnet_connect_fd(
            true,
            fd,
            url,
            dial_fd,
            dial_ctx,
            dial_drop,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// The body of both fd connects: `plain` admits `ws://` (see `connect_tailnet_fd`).
#[allow(clippy::too_many_arguments)]
unsafe fn tailnet_connect_fd(
    plain: bool,
    fd: c_int,
    url: *const c_char,
    dial_fd: thurm_tailnet_dial_fd_cb,
    dial_ctx: *mut c_void,
    dial_drop: thurm_tailnet_dial_drop_cb,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    crate::ignore_sigpipe();
    let dial_guard = DialCtxGuard::new(dial_ctx, dial_drop);
    let dialer = match dial_fd {
        Some(cb) => Some(Arc::new(FdDialer {
            guard: dial_guard,
            dial_fd: cb,
        })),
        None => {
            drop(dial_guard);
            None
        }
    };
    if fd < 0 {
        set_err(err, "no socket".into());
        return std::ptr::null_mut();
    }
    if let Err(e) = validate_open_fd(fd) {
        if e.raw_os_error() != Some(libc::EBADF) {
            // SAFETY: `tailnet_connect_fd` takes ownership of the caller's open `fd` and closes
            // it on failure per `thurm.h`, so non-stream fds do not leak.
            drop(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        set_err(err, format!("invalid socket: {e}"));
        return std::ptr::null_mut();
    }
    // SAFETY: the caller hands over an open fd it no longer uses, validated via `F_GETFD`.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let Some(url) = (unsafe { opt_str(url) }).map(str::to_owned) else {
        set_err(err, "no address".into());
        return std::ptr::null_mut();
    };
    let name = unsafe { opt_str(client_name) }
        .unwrap_or("Thurm iOS")
        .to_owned();
    let host_key = tailnet_host_key(&url);
    let mut opener_slot: Option<Arc<dyn ::thurm_client::stream::StreamOpener>> = None;
    let caps = if dialer.is_some() {
        REMOTE_CAPABILITIES
    } else {
        REMOTE_CAPABILITIES_NO_PORTS
    };
    let connected = new_connection(on_event, on_frame, ctx, |on_ev, on_disc| {
        let remote = if plain {
            thurm_tailnet_client::connect_tailnet_fd(fd, &url, &name, caps, on_ev, on_disc)
        } else {
            thurm_tailnet_client::connect_fd(fd, &url, &name, caps, on_ev, on_disc)
        }
        .map_err(|e| e.to_string())?;
        enable_mobile_keepalive(&remote.client);
        let session = Arc::new(remote.session);
        if let Some(dialer) = dialer {
            opener_slot = Some(Arc::new(TailnetStreamOpener {
                session: session.clone(),
                url: url.clone(),
                mode: TailnetMode::Fd { plain, dialer },
            }));
        }
        let transport: Box<dyn std::any::Any + Send> = Box::new(session);
        Ok((remote.client, Some(transport)))
    });
    match connected {
        Ok(c) => {
            unsafe {
                (*c).opener = opener_slot;
                (*c).shared.set_retention_key(host_key);
            }
            c
        }
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

fn has_unsafe_probe_scalar(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{0600}'..='\u{0605}'
                    | '\u{061C}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2060}'..='\u{206F}'
                    | '\u{FEFF}'
            )
    })
}

fn is_forbidden_probe_hostname(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.starts_with("localhost.")
        || lower == "local"
        || lower.ends_with(".local")
}

fn is_numeric_ipv4_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    if let Some(hex) = label.strip_prefix("0x").or_else(|| label.strip_prefix("0X")) {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    label.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_probe_dns_hostname(host: &str) -> bool {
    if host.is_empty()
        || host.len() > 253
        || !host.contains('.')
        || host.parse::<std::net::IpAddr>().is_ok()
        || is_forbidden_probe_hostname(host)
    {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || !labels.iter().all(|l| thurm_proto::tailnet::valid_hostname(l)) {
        return false;
    }
    let tld = labels[labels.len() - 1];
    if is_numeric_ipv4_label(tld) {
        return false;
    }
    if labels.iter().all(|l| is_numeric_ipv4_label(l)) {
        return false;
    }
    if labels.iter().any(|l| {
        l.starts_with("0x")
            || l.starts_with("0X")
            || (l.len() > 1 && l.starts_with('0') && l.bytes().all(|b| b.is_ascii_digit()))
    }) {
        // Reject octal/hex IPv4-like numeric labels alongside numeric siblings (e.g. 0177.0.0.1,
        // 0x7f.1, 0177.example.invalid when purely octal/hex); allow ordinary labels like node-01.
        if labels
            .iter()
            .filter(|l| is_numeric_ipv4_label(l))
            .count()
            >= 2
        {
            return false;
        }
    }
    true
}

fn is_tailnet_v4_probe(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

fn is_tailnet_v6_probe(ip: std::net::Ipv6Addr) -> bool {
    let s = ip.segments();
    s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
}

/// Validates a tailnet daemon probe URL before dialing or using a pre-dialed socket FD.
///
/// Enforces exact `/v1/connect` path, rejects userinfo (`@`), query (`?`), fragment (`#`),
/// backslashes, whitespace, and control/bidi scalars. When `allow_plain` is false
/// (`thurm_tailnet_probe`), strictly permits `wss://` on port 443 with a valid non-local DNS
/// hostname (never an IP literal). When `allow_plain` is true (`thurm_tailnet_probe_fd`),
/// permits `wss://` on port 443 or `ws://` on explicit port `7297` (Tailscale CGNAT/ULA IP or
/// non-local DNS hostname).
fn validate_tailnet_probe_url(raw: &str, allow_plain: bool) -> Result<String, String> {
    if raw.is_empty() || raw.len() > 512 {
        return Err("probe URL length out of range".into());
    }
    if raw.chars().any(char::is_whitespace) || has_unsafe_probe_scalar(raw) || raw.contains('\\') {
        return Err("probe URL contains unsafe or whitespace characters".into());
    }
    let (is_plain, rest) = if let Some(rest) = raw.strip_prefix("wss://") {
        (false, rest)
    } else if let Some(rest) = raw.strip_prefix("ws://") {
        if !allow_plain {
            return Err("only wss:// URLs are permitted for direct probe".into());
        }
        (true, rest)
    } else {
        return Err("probe URL must start with wss://".into());
    };
    if rest.contains(['@', '?', '#']) {
        return Err("probe URL must not contain userinfo, query, or fragment".into());
    }
    let (authority, path_rest) = rest
        .split_once('/')
        .ok_or_else(|| "probe URL must specify /v1/connect".to_owned())?;
    let expected_path = thurm_proto::tailnet::CONNECT_PATH
        .strip_prefix('/')
        .unwrap_or("v1/connect");
    if path_rest != expected_path {
        return Err(format!(
            "probe URL path must be exact {}",
            thurm_proto::tailnet::CONNECT_PATH
        ));
    }

    if is_plain {
        if let Some(after_open) = authority.strip_prefix('[') {
            let (ip_str, tail) = after_open
                .split_once(']')
                .ok_or_else(|| "malformed bracketed IPv6 host".to_owned())?;
            if tail != ":7297" {
                return Err("plain ws:// FD probe requires explicit port 7297".into());
            }
            let ip: std::net::Ipv6Addr = ip_str
                .parse()
                .map_err(|_| "invalid IPv6 address in probe URL".to_owned())?;
            if !is_tailnet_v6_probe(ip) {
                return Err("IPv6 address must be within tailnet ULA fd7a:115c:a1e0::/48".into());
            }
            return Ok(format!(
                "ws://[{ip}]:7297{}",
                thurm_proto::tailnet::CONNECT_PATH
            ));
        }
        let (host, port_str) = authority
            .rsplit_once(':')
            .ok_or_else(|| "plain ws:// FD probe requires explicit port 7297".to_owned())?;
        if port_str != "7297" {
            return Err("plain ws:// FD probe requires explicit port 7297".into());
        }
        if host.is_empty() || host.contains(':') {
            return Err("invalid host in plain ws:// probe URL".into());
        }
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            match ip {
                std::net::IpAddr::V4(v4) if is_tailnet_v4_probe(v4) => {
                    return Ok(format!(
                        "ws://{v4}:7297{}",
                        thurm_proto::tailnet::CONNECT_PATH
                    ));
                }
                _ => {
                    return Err("IP literal in ws:// probe URL must be a tailnet IP".into());
                }
            }
        }
        let host = host.trim_end_matches('.');
        if !is_valid_probe_dns_hostname(host) {
            return Err("invalid hostname in ws:// probe URL".into());
        }
        return Ok(format!(
            "ws://{host}:7297{}",
            thurm_proto::tailnet::CONNECT_PATH
        ));
    }

    if authority.starts_with('[') {
        return Err("wss:// probe requires a DNS hostname, not an IPv6 literal".into());
    }
    let host = match authority.rsplit_once(':') {
        Some((h, "443")) => h,
        Some(_) => return Err("wss:// probe only allows port 443".into()),
        None => authority,
    };
    if host.contains(':') {
        return Err("wss:// probe requires a DNS hostname, not an IP literal".into());
    }
    let host = host.trim_end_matches('.');
    if !is_valid_probe_dns_hostname(host) {
        return Err("wss:// probe requires a valid non-local DNS hostname".into());
    }
    Ok(format!("wss://{host}{}", thurm_proto::tailnet::CONNECT_PATH))
}

fn probe_status_json(status: &str, url: Option<&str>, detail: &str, error: bool) -> String {
    let mut obj = serde_json::json!({
        "status": status,
        "detail": detail,
    });
    if let Some(u) = url {
        obj["url"] = serde_json::json!(u);
    }
    if error {
        obj["error"] = serde_json::json!(detail);
    }
    obj.to_string()
}

fn probe_opened_tailnet(
    opened: Result<(UnixStream, thurm_tailnet_client::Session), thurm_tailnet_client::ConnectError>,
    url: &str,
    timeout: Duration,
) -> String {
    use thurm_remote::tunnel::{PingError, hello_stream};
    use thurm_tailnet_client::ConnectError;

    let (stream, session) = match opened {
        Ok(pair) => pair,
        Err(ConnectError::Unreachable(detail)) => {
            return probe_status_json("unreachable", Some(url), &detail, false);
        }
        Err(ConnectError::DaemonUnavailable) => {
            return probe_status_json("unreachable", Some(url), "daemon unavailable", false);
        }
        Err(ConnectError::Forbidden(detail))
        | Err(ConnectError::Protocol(detail))
        | Err(ConnectError::BadUrl(detail)) => {
            return probe_status_json("not_thurm", Some(url), &detail, false);
        }
        Err(ConnectError::Daemon(e)) => {
            return probe_status_json("not_thurm", Some(url), &e.to_string(), false);
        }
    };

    let pinged = hello_stream(stream, timeout, true);
    drop(session);
    match pinged {
        Ok(h) => {
            let mut obj = serde_json::json!({
                "status": "ready",
                "url": url,
                "protocol": h.version,
                "build": h.build,
                "capabilities": h.capabilities,
            });
            if let Some(id) = h.daemon_id {
                obj["daemon_id"] = serde_json::json!(id);
            }
            obj.to_string()
        }
        Err(PingError::Protocol(v)) => serde_json::json!({
            "status": "protocol_mismatch",
            "url": url,
            "protocol": v,
            "detail": format!("protocol v{v}, need v{}", thurm_proto::PROTOCOL_VERSION),
        })
        .to_string(),
        Err(PingError::Unreachable(detail)) => {
            let status = if detail.contains("timed out") || detail.contains("WouldBlock") {
                "unreachable"
            } else {
                "not_thurm"
            };
            probe_status_json(status, Some(url), &detail, false)
        }
    }
}

/// Probe a remote tailnet Thurm daemon over `wss://.../v1/connect` without retaining any
/// persistent client connection or background threads. Rejects non-`wss://`, non-443 ports, IP
/// literals, localhost/local hosts, userinfo/query/fragment, and non-`/v1/connect` paths.
/// `timeout_ms == 0` uses the default (3000 ms; clamped 500..=8000 ms). Blocks; call off the main
/// thread. Returns heap-allocated JSON freed with `thurm_string_free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_tailnet_probe(url: *const c_char, timeout_ms: u32) -> *mut c_char {
    crate::ignore_sigpipe();
    let Some(raw_url) = (unsafe { opt_str(url) }) else {
        return into_c(probe_status_json("not_thurm", None, "no address", true));
    };
    let validated = match validate_tailnet_probe_url(raw_url, false) {
        Ok(u) => u,
        Err(e) => return into_c(probe_status_json("not_thurm", None, &e, true)),
    };
    let effective_ms = thurm_proto::TailnetDiscoverOptions {
        timeout_ms: (timeout_ms > 0).then_some(timeout_ms),
        ..Default::default()
    }
    .effective_timeout_ms();
    let timeout = Duration::from_millis(effective_ms as u64);
    let opened = thurm_tailnet_client::open(&validated, timeout);
    into_c(probe_opened_tailnet(opened, &validated, timeout))
}

/// Like `thurm_tailnet_probe`, over an already-dialed embedded-tsnet stream `fd` (`wss://` on
/// port 443 or `ws://` on explicit port 7297, exact path `/v1/connect`). Takes ownership of `fd`
/// and always closes it before returning. Blocks; call off the main thread. Returns heap-allocated
/// JSON freed with `thurm_string_free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_tailnet_probe_fd(
    fd: c_int,
    url: *const c_char,
    timeout_ms: u32,
) -> *mut c_char {
    crate::ignore_sigpipe();
    if fd < 0 {
        return into_c(probe_status_json("not_thurm", None, "no socket", true));
    }
    if let Err(e) = validate_open_fd(fd) {
        if e.raw_os_error() != Some(libc::EBADF) {
            drop(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        return into_c(probe_status_json(
            "not_thurm",
            None,
            &format!("invalid socket: {e}"),
            true,
        ));
    }
    // SAFETY: caller hands over an open stream socket fd validated above via `F_GETFD`/`getsockopt`.
    let owned_fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let Some(raw_url) = (unsafe { opt_str(url) }) else {
        return into_c(probe_status_json("not_thurm", None, "no address", true));
    };
    let validated = match validate_tailnet_probe_url(raw_url, true) {
        Ok(u) => u,
        Err(e) => return into_c(probe_status_json("not_thurm", None, &e, true)),
    };
    let effective_ms = thurm_proto::TailnetDiscoverOptions {
        timeout_ms: (timeout_ms > 0).then_some(timeout_ms),
        ..Default::default()
    }
    .effective_timeout_ms();
    let timeout = Duration::from_millis(effective_ms as u64);
    let opened = thurm_tailnet_client::open_tailnet_fd(owned_fd, &validated, timeout);
    into_c(probe_opened_tailnet(opened, &validated, timeout))
}

/// Connects to a host without Thurm, whose shells become this client's panes (`CreatePane`
/// opens one). `target_json`: `{"host","port","user","host_keys":["SHA256:…"],"mode",
/// "mosh_server"?,"mosh_ports"?}`, `mode` being `"mosh"` (falls back to ssh), `"mosh_only"` or
/// `"ssh"`. Blocks while connecting (ssh), so call it off the main thread. NULL with `err` set
/// on failure (free it): JSON `{"kind","message","fingerprint"?}`, `kind` being
/// `"unknown_host_key"` (ask the user to trust `fingerprint`), `"host_key_changed"`,
/// `"unsupported_host_key"`, `"key_rejected"` or `"failed"`. Otherwise a client like
/// `thurm_connect`'s, freed with `thurm_disconnect`, which also ends the host's shells.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_direct_connect(
    target_json: *const c_char,
    key: thurm_device_key,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        thurm_direct_connect_with_key_drop(
            target_json,
            key,
            None,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like [`thurm_direct_connect`], invoking `key_drop(key.ctx)` once Rust releases its last
/// reference to `key`.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_direct_connect_with_key_drop(
    target_json: *const c_char,
    key: thurm_device_key,
    key_drop: thurm_key_drop_cb,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        direct_connect_inner(
            None,
            target_json,
            key,
            key_drop,
            std::ptr::null(),
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like [`thurm_direct_connect_with_key_drop`], taking `auth` (`allow_tailscale_ssh`,
/// `on_check_url`, `cancel`). `auth` may be NULL.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_direct_connect_with_auth(
    target_json: *const c_char,
    key: thurm_device_key,
    key_drop: thurm_key_drop_cb,
    auth: *const thurm_ssh_auth,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        direct_connect_inner(
            None,
            target_json,
            key,
            key_drop,
            auth,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like [`thurm_direct_connect`], over an already-connected stream socket `fd` (for example from
/// an embedded Tailscale dial). Takes ownership of `fd` unconditionally (`fd < 0` fails closed)
/// and never falls back to raw OS TCP/UDP outside `fd`.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_direct_connect_fd(
    fd: c_int,
    target_json: *const c_char,
    key: thurm_device_key,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        thurm_direct_connect_fd_with_key_drop(
            fd,
            target_json,
            key,
            None,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like [`thurm_direct_connect_fd`], invoking `key_drop(key.ctx)` once Rust releases its last
/// reference to `key`.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_direct_connect_fd_with_key_drop(
    fd: c_int,
    target_json: *const c_char,
    key: thurm_device_key,
    key_drop: thurm_key_drop_cb,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    unsafe {
        thurm_direct_connect_fd_with_auth(
            fd,
            target_json,
            key,
            key_drop,
            std::ptr::null(),
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

/// Like [`thurm_direct_connect_fd_with_key_drop`], taking `auth` (`allow_tailscale_ssh`,
/// `on_check_url`, `cancel`). `auth` may be NULL.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn thurm_direct_connect_fd_with_auth(
    fd: c_int,
    target_json: *const c_char,
    key: thurm_device_key,
    key_drop: thurm_key_drop_cb,
    auth: *const thurm_ssh_auth,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    crate::ignore_sigpipe();
    let Some(fd) = take_open_fd(fd) else {
        let _key_guard = KeyCtxGuard::new(key.ctx, key_drop);
        let (_auth_guard, _) = build_auth_options(auth, false);
        set_err(
            err,
            serde_json::json!({"kind": "failed", "message": "no socket"}).to_string(),
        );
        return std::ptr::null_mut();
    };
    unsafe {
        direct_connect_inner(
            Some(fd),
            target_json,
            key,
            key_drop,
            auth,
            client_name,
            on_event,
            on_frame,
            ctx,
            err,
        )
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn direct_connect_inner(
    fd: Option<OwnedFd>,
    target_json: *const c_char,
    key: thurm_device_key,
    key_drop: thurm_key_drop_cb,
    auth: *const thurm_ssh_auth,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    crate::ignore_sigpipe();
    let key_guard = KeyCtxGuard::new(key.ctx, key_drop);
    let _auth_guard = if auth.is_null() {
        None
    } else {
        let a = unsafe { *auth };
        Some(Arc::new(AuthCtxGuard::new(a.auth_ctx, a.auth_drop)))
    };
    let failed =
        |message: String| serde_json::json!({"kind": "failed", "message": message}).to_string();
    let mut direct_auth = match build_direct_auth(auth, _auth_guard.as_ref(), false) {
        Ok(da) => da,
        Err((kind, message)) => {
            set_err(
                err,
                serde_json::json!({"kind": kind, "message": message, "fingerprint": null})
                    .to_string(),
            );
            return std::ptr::null_mut();
        }
    };
    let target = match unsafe { opt_str(target_json) }
        .ok_or_else(|| "no target".to_owned())
        .and_then(|j| {
            serde_json::from_str::<thurm_direct::DirectTarget>(j).map_err(|e| e.to_string())
        }) {
        Ok(t) => t,
        Err(e) => {
            set_err(err, failed(format!("bad target: {e}")));
            return std::ptr::null_mut();
        }
    };
    if fd.is_some() && target.wireguard.is_some() {
        set_err(
            err,
            failed("wireguard cannot be combined with an fd connection".to_owned()),
        );
        return std::ptr::null_mut();
    }
    direct_auth.base.allow_tailscale_ssh |= target.allow_tailscale_ssh;
    let has_alt_auth = direct_auth.base.allow_tailscale_ssh
        || direct_auth.password.is_some()
        || direct_auth.private_key_pem.is_some()
        || direct_auth.base.callback.is_some();
    if !direct_auth.base.skip_device_key {
        if key.sign.is_some() || !has_alt_auth {
            match unsafe { app_key(&key, key_guard) } {
                Ok(k) => direct_auth.base.device_key = Some(k),
                Err(e) => {
                    set_err(err, failed(e));
                    return std::ptr::null_mut();
                }
            }
        } else {
            drop(key_guard);
        }
    } else {
        drop(key_guard);
    }
    let name = unsafe { opt_str(client_name) }
        .unwrap_or("Thurm iOS")
        .to_owned();
    let connected = new_connection(on_event, on_frame, ctx, |on_ev, on_disc| {
        let (stream, direct) = match fd {
            Some(fd) => thurm_direct::serve_fd_with_auth(fd, target, direct_auth),
            None => thurm_direct::serve_with_auth(target, direct_auth),
        }
        .map_err(|e| map_direct_connect_error(&e))?;
        let client = ::thurm_client::Client::from_stream(
            stream,
            &name,
            false,
            // Direct connections talk to the in-app `thurm-direct` daemon over a local socketpair,
            // so `APP_CAPABILITIES` omits `CAP_DEFLATE` / `CAP_DEFLATE_V2` and avoids double
            // compression when `DirectTarget.ssh_compression.unwrap_or(true)` enables SSH zlib.
            APP_CAPABILITIES,
            on_ev,
            on_disc,
        )
        .map_err(|e| failed(e.to_string()))?;
        enable_mobile_keepalive(&client);
        let transport: Box<dyn std::any::Any + Send> = Box::new(direct);
        Ok((client, Some(transport)))
    });
    match connected {
        Ok(c) => c,
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

/// The device's key as an `authorized_keys` line with `comment`, for pairing. Free the result.
/// NULL when the key is unusable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_ssh_authorized_key(
    key: thurm_device_key,
    comment: *const c_char,
) -> *mut c_char {
    let key_guard = KeyCtxGuard::new(key.ctx, None);
    let Ok(key) = (unsafe { app_key(&key, key_guard) }) else {
        return std::ptr::null_mut();
    };
    let comment = unsafe { opt_str(comment) }.unwrap_or("thurm-ios");
    match thurm_ssh::authorized_key(key.as_ref(), comment) {
        Ok(line) => into_c(line),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Validates an imported Ed25519 or ECDSA private key (OpenSSH / PEM / PKCS#8).
/// Returns heap-allocated JSON `{"algorithm","fingerprint","public_key"}` (free with
/// `thurm_string_free`), or NULL with `err` set to JSON
/// `{"kind":"passphrase_required"|"bad_passphrase"|"unsupported_key"|"invalid_key","message"}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_ssh_inspect_private_key(
    pem: *const u8,
    pem_len: usize,
    passphrase: *const u8,
    passphrase_len: usize,
    err: *mut *mut c_char,
) -> *mut c_char {
    if pem.is_null() {
        set_err(
            err,
            serde_json::json!({"kind": "invalid_key", "message": "no private key"}).to_string(),
        );
        return std::ptr::null_mut();
    }
    let pem_buf = thurm_ssh::SecretBytes::new(
        unsafe { std::slice::from_raw_parts(pem, pem_len) }.to_vec(),
    );
    let pass_buf = if !passphrase.is_null() {
        Some(thurm_ssh::SecretBytes::new(
            unsafe { std::slice::from_raw_parts(passphrase, passphrase_len) }.to_vec(),
        ))
    } else {
        None
    };
    match thurm_ssh::inspect_private_key(
        pem_buf.expose(),
        pass_buf.as_ref().map(thurm_ssh::SecretBytes::expose),
    ) {
        Ok(info) => into_c(
            serde_json::json!({
                "algorithm": info.algorithm,
                "fingerprint": info.fingerprint,
                "public_key": info.public_key,
            })
            .to_string(),
        ),
        Err(e) => {
            set_err(
                err,
                serde_json::json!({"kind": e.kind(), "message": e.to_string()}).to_string(),
            );
            std::ptr::null_mut()
        }
    }
}

/// Validates a WireGuard configuration (`wg-quick` `.conf` text or JSON `WireGuardSpec`).
/// Returns heap-allocated sanitized metadata JSON (free with [`crate::thurm_string_free`]),
/// never exposing `private_key` or `preshared_key`, or NULL with `err` set to JSON
/// `{"kind":"invalid_config","message":"..."}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_wg_inspect_config(
    config_or_json: *const c_char,
    err: *mut *mut c_char,
) -> *mut c_char {
    if !err.is_null() {
        unsafe { *err = std::ptr::null_mut() };
    }
    let Some(input) = (unsafe { opt_str(config_or_json) }) else {
        set_err(
            err,
            serde_json::json!({"kind": "invalid_config", "message": "no wireguard config"})
                .to_string(),
        );
        return std::ptr::null_mut();
    };
    match thurm_remote::wireguard::resolve_wg_input(input) {
        Ok(cfg) => {
            let addresses: Vec<String> = cfg.addresses.iter().map(ToString::to_string).collect();
            let allowed_ips: Vec<String> =
                cfg.peer.allowed_ips.iter().map(ToString::to_string).collect();
            into_c(
                serde_json::json!({
                    "endpoint": cfg.peer.endpoint.to_string(),
                    "server_public_key": cfg.peer.public_key.to_base64(),
                    "addresses": addresses,
                    "allowed_ips": allowed_ips,
                    "mtu": cfg.mtu,
                    "persistent_keepalive_secs": cfg.peer.persistent_keepalive,
                    "has_preshared_key": cfg.peer.preshared_key.is_some(),
                })
                .to_string(),
            )
        }
        Err(msg) => {
            set_err(
                err,
                serde_json::json!({"kind": "invalid_config", "message": msg}).to_string(),
            );
            std::ptr::null_mut()
        }
    }
}

/// Drops all pooled userspace WireGuard tunnels (e.g., on app background or profile removal).
#[unsafe(no_mangle)]
pub extern "C" fn thurm_wg_pool_clear() {
    thurm_remote::wireguard::WgPool::shared().clear();
}

const DEFAULT_IROH_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REUSED_IROH_HELLO_TIMEOUT: Duration = Duration::from_secs(4);
const MIN_IROH_CONNECT_TIMEOUT_MS: u64 = 500;
const MAX_IROH_CONNECT_TIMEOUT_MS: u64 = 60_000;

#[derive(serde::Deserialize)]
struct IrohConnectTarget {
    endpoint_id: String,
    #[serde(default)]
    relay_url: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[cfg(test)]
    #[serde(default)]
    direct_addrs: Vec<std::net::SocketAddr>,
}

fn remaining_hello_budget(
    deadline: std::time::Instant,
    now: std::time::Instant,
) -> Option<Duration> {
    deadline.checked_duration_since(now).filter(|d| !d.is_zero())
}

/// Scoped cancellation watcher that shuts down a cloned `UnixStream` if `token` fires while
/// `Client::from_stream_timeout` is waiting for `Hello`. Disarms and joins on drop so it never
/// affects a live client after `Hello` succeeds.
struct HelloCancelGuard {
    state: Arc<(parking_lot::Mutex<bool>, parking_lot::Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl HelloCancelGuard {
    fn arm(stream: &std::os::unix::net::UnixStream, token: Arc<thurm_ssh::CancelToken>) -> Self {
        let state = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
        let handle = stream.try_clone().ok().and_then(|cloned| {
            let watcher_state = Arc::clone(&state);
            std::thread::Builder::new()
                .name("thurm-iroh-hello-cancel".into())
                .spawn(move || {
                    let (lock, cvar) = &*watcher_state;
                    let mut done = lock.lock();
                    while !*done {
                        if token.is_cancelled() {
                            let _ = cloned.shutdown(std::net::Shutdown::Both);
                            return;
                        }
                        let _ = cvar.wait_for(&mut done, Duration::from_millis(10));
                    }
                })
                .ok()
        });
        Self { state, handle }
    }
}

impl Drop for HelloCancelGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        *lock.lock() = true;
        cvar.notify_one();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Connects to a paired daemon over Iroh peer-to-peer QUIC (`thurm_iroh_init` must have been
/// called first). `target_json`: `{"endpoint_id":"<64-hex>","relay_url"?: "https://...","timeout_ms"?: 15000}`.
/// Honors optional `cancel` (`thurm_cancel_token`). Attaches [`thurm_iroh::IrohStreamOpener`] so
/// port forwarding and file transfers open secondary QUIC streams automatically.
/// Blocks while connecting; call off the main thread. Returns NULL with `*err` set on failure
/// (free with [`crate::thurm_string_free`]).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_iroh_connect(
    target_json: *const c_char,
    client_name: *const c_char,
    cancel: *const thurm_cancel_token,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    use std::str::FromStr as _;

    crate::ignore_sigpipe();
    if !err.is_null() {
        unsafe { *err = std::ptr::null_mut() };
    }
    let parsed = match unsafe { opt_str(target_json) }
        .ok_or_else(|| "no iroh target".to_owned())
        .and_then(|j| serde_json::from_str::<IrohConnectTarget>(j).map_err(|e| e.to_string()))
    {
        Ok(t) => t,
        Err(e) => {
            set_err(err, format!("bad iroh target: {e}"));
            return std::ptr::null_mut();
        }
    };
    let remote_cfg = thurm_config::IrohRemoteTarget {
        endpoint_id: parsed.endpoint_id.clone(),
        relay_url: parsed.relay_url.clone(),
    };
    if let Err(e) = thurm_config::validate_iroh_remote(&remote_cfg) {
        set_err(err, e);
        return std::ptr::null_mut();
    }
    let peer_id = match thurm_iroh::PeerId::from_str(remote_cfg.endpoint_id.trim()) {
        Ok(id) => id,
        Err(e) => {
            set_err(err, e.to_string());
            return std::ptr::null_mut();
        }
    };
    let canonical_id = peer_id.to_string();
    let target = match thurm_iroh::IrohTarget::new(peer_id, remote_cfg.relay_url.as_deref()) {
        Ok(t) => {
            #[cfg(test)]
            let t = t.with_direct_addrs(parsed.direct_addrs);
            t
        }
        Err(e) => {
            set_err(err, e.to_string());
            return std::ptr::null_mut();
        }
    };
    let timeout = match parsed.timeout_ms {
        Some(ms) if ms > 0 => Duration::from_millis(
            ms.clamp(MIN_IROH_CONNECT_TIMEOUT_MS, MAX_IROH_CONNECT_TIMEOUT_MS),
        ),
        _ => DEFAULT_IROH_CONNECT_TIMEOUT,
    };
    let cancel_token = (!cancel.is_null()).then(|| unsafe { (*cancel).0.clone() });
    if cancel_token.as_ref().is_some_and(|c| c.is_cancelled()) {
        set_err(err, "cancelled".into());
        return std::ptr::null_mut();
    }
    let Some(iroh_client) = crate::iroh::current_client() else {
        set_err(err, "iroh client not initialized".into());
        return std::ptr::null_mut();
    };
    if iroh_client.is_closed() {
        set_err(err, "iroh endpoint closed".into());
        return std::ptr::null_mut();
    }
    let name = unsafe { opt_str(client_name) }
        .unwrap_or("Thurm iOS")
        .to_owned();
    let retention_key = format!("iroh:{canonical_id}");
    let mut opener_slot: Option<Arc<dyn ::thurm_client::stream::StreamOpener>> = None;
    let connected = new_connection(on_event, on_frame, ctx, |on_ev, on_disc| {
        const MAX_HELD_HELLO_EVENTS: usize = 256;
        const MAX_HELD_HELLO_BYTES: usize = 256 * 1024;

        struct CountingWriter(usize);
        impl std::io::Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.saturating_add(buf.len());
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        fn held_event_bytes(ev: &::thurm_proto::Event) -> usize {
            let mut w = CountingWriter(0);
            let payload = serde_json::to_writer(&mut w, ev)
                .map(|()| w.0)
                .unwrap_or(0);
            std::mem::size_of::<::thurm_proto::Event>().saturating_add(payload)
        }

        enum GatePhase {
            Handshaking {
                held_events: Vec<::thurm_proto::Event>,
                held_bytes: usize,
                pending_disconnect: bool,
            },
            Committed,
            Overflowed,
            Abandoned,
        }

        let shared_ev = Arc::new(parking_lot::Mutex::new(on_ev));
        let shared_disc = Arc::new(parking_lot::Mutex::new(Some(on_disc)));
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(|| std::time::Instant::now() + DEFAULT_IROH_CONNECT_TIMEOUT);
        let mut exclude_token: Option<thurm_iroh::PooledConnectionToken> = None;

        // If the first stream reuses a pooled QUIC connection whose `Hello` stalls or drops
        // (common after mobile suspend or NAT expiry), cap its `Hello` wait to
        // `REUSED_IROH_HELLO_TIMEOUT`, detach that specific QUIC connection from the pool without
        // disturbing healthy sibling streams, and immediately retry once on a fresh QUIC
        // connection using the remaining connect budget.
        for attempt in 0..2 {
            if cancel_token.as_ref().is_some_and(|c| c.is_cancelled()) {
                return Err("cancelled".to_owned());
            }
            let Some(open_budget) = remaining_hello_budget(deadline, std::time::Instant::now())
            else {
                return Err(thurm_iroh::IrohError::Timeout.to_string());
            };
            let open_started = std::time::Instant::now();
            let open_cancel = cancel_token.clone();
            let opened = iroh_client
                .open_stream_detailed_excluding_with_cancel(
                    &target,
                    open_budget,
                    exclude_token,
                    async move {
                        if let Some(token) = open_cancel {
                            token.cancelled().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    },
                )
                .map_err(|e| match e {
                    thurm_iroh::IrohError::Cancelled => "cancelled".to_owned(),
                    thurm_iroh::IrohError::Closed => "iroh endpoint closed".to_owned(),
                    other => other.to_string(),
                })?;
            let open_ms = open_started.elapsed().as_millis();
            let mut stream_abort = Some(opened.abort_handle);
            if cancel_token.as_ref().is_some_and(|c| c.is_cancelled()) {
                let _ = opened.stream.shutdown(std::net::Shutdown::Both);
                if let Some(abort) = stream_abort.take() {
                    abort.abort();
                }
                return Err("cancelled".to_owned());
            }
            let Some(remaining) = remaining_hello_budget(deadline, std::time::Instant::now())
            else {
                let _ = opened.stream.shutdown(std::net::Shutdown::Both);
                if let Some(abort) = stream_abort.take() {
                    abort.abort();
                }
                // No Hello was attempted, so leave the pooled connection intact.
                return Err(thurm_iroh::IrohError::Timeout.to_string());
            };
            let hello_timeout = if opened.reused_connection {
                remaining.min(REUSED_IROH_HELLO_TIMEOUT)
            } else {
                remaining
            };

            let phase = Arc::new(parking_lot::Mutex::new(GatePhase::Handshaking {
                held_events: Vec::new(),
                held_bytes: 0,
                pending_disconnect: false,
            }));
            let overflow_closer = opened.stream.try_clone().ok();
            let ev_phase = Arc::clone(&phase);
            let ev_cb = Arc::clone(&shared_ev);
            let gated_ev = move |ev: ::thurm_proto::Event| {
                let mut overflowed = false;
                {
                    let mut guard = ev_phase.lock();
                    match &mut *guard {
                        GatePhase::Handshaking {
                            held_events,
                            held_bytes,
                            ..
                        } => {
                            let ev_bytes = held_event_bytes(&ev);
                            let next_bytes = held_bytes.saturating_add(ev_bytes);
                            if held_events.len() >= MAX_HELD_HELLO_EVENTS
                                || next_bytes > MAX_HELD_HELLO_BYTES
                            {
                                *guard = GatePhase::Overflowed;
                                overflowed = true;
                            } else {
                                *held_bytes = next_bytes;
                                held_events.push(ev);
                            }
                        }
                        GatePhase::Committed => {
                            drop(guard);
                            (ev_cb.lock())(ev);
                            return;
                        }
                        GatePhase::Overflowed | GatePhase::Abandoned => return,
                    }
                }
                if overflowed && let Some(ref stream) = overflow_closer {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
            };
            let disc_phase = Arc::clone(&phase);
            let disc_cb = Arc::clone(&shared_disc);
            let gated_disc = move || {
                let fire_now = {
                    let mut guard = disc_phase.lock();
                    match &mut *guard {
                        GatePhase::Handshaking {
                            pending_disconnect, ..
                        } => {
                            *pending_disconnect = true;
                            false
                        }
                        GatePhase::Committed => true,
                        GatePhase::Overflowed | GatePhase::Abandoned => false,
                    }
                };
                if fire_now && let Some(f) = disc_cb.lock().take() {
                    f();
                }
            };

            let hello_started = std::time::Instant::now();
            let handoff_gate = ::thurm_client::HelloHandoffGate::new();
            let hello_cancel_guard = cancel_token
                .as_ref()
                .map(|token| HelloCancelGuard::arm(&opened.stream, Arc::clone(token)));
            let hello_res = ::thurm_client::Client::from_stream_timeout_with_handoff(
                opened.stream,
                &name,
                false,
                REMOTE_CAPABILITIES,
                Some(hello_timeout),
                Some(&handoff_gate),
                gated_ev,
                gated_disc,
            );
            // Stop and join the cancellation watcher before inspecting or returning the live client.
            drop(hello_cancel_guard);
            let hello_ms = hello_started.elapsed().as_millis();
            if cancel_token.as_ref().is_some_and(|c| c.is_cancelled()) {
                *phase.lock() = GatePhase::Abandoned;
                if let Ok(client) = hello_res {
                    client.force_close();
                }
                if let Some(abort) = stream_abort.take() {
                    abort.abort();
                }
                drop(handoff_gate);
                return Err("cancelled".to_owned());
            }
            if matches!(*phase.lock(), GatePhase::Overflowed) {
                if let Ok(client) = hello_res {
                    client.force_close();
                }
                if let Some(abort) = stream_abort.take() {
                    abort.abort();
                }
                drop(handoff_gate);
                return Err("hello event backlog exceeded".to_owned());
            }
            match hello_res {
                Ok(client) => {
                    // `thurm-client-reader` is paused at `handoff_gate` right after delivering the
                    // Hello reply and before reading any post-Hello frames. Transition
                    // `Handshaking -> Committed` and replay only pre-Hello held events first, then
                    // release the reader so post-Hello event bursts stream directly to `on_ev`
                    // without ever counting against the pre-Hello backlog budget.
                    let commit_result = {
                        let ev_guard = shared_ev.lock();
                        let mut disc_guard = shared_disc.lock();
                        let transition = {
                            let mut guard = phase.lock();
                            let prev = std::mem::replace(&mut *guard, GatePhase::Committed);
                            match prev {
                                GatePhase::Handshaking {
                                    held_events,
                                    pending_disconnect,
                                    ..
                                } => Ok((held_events, pending_disconnect)),
                                GatePhase::Overflowed => {
                                    *guard = GatePhase::Overflowed;
                                    Err(())
                                }
                                _ => Ok((Vec::new(), false)),
                            }
                        };
                        match transition {
                            Ok((held_events, pending_disconnect)) => {
                                for ev in held_events {
                                    (ev_guard)(ev);
                                }
                                drop(ev_guard);
                                Ok(if pending_disconnect {
                                    disc_guard.take()
                                } else {
                                    None
                                })
                            }
                            Err(()) => Err(()),
                        }
                    };
                    let pending_disc = match commit_result {
                        Ok(pending) => pending,
                        Err(()) => {
                            client.force_close();
                            if let Some(abort) = stream_abort.take() {
                                abort.abort();
                            }
                            drop(handoff_gate);
                            return Err("hello event backlog exceeded".to_owned());
                        }
                    };
                    // Release the paused reader now that `GatePhase::Committed` is active.
                    handoff_gate.release();
                    if let Some(f) = pending_disc {
                        f();
                    }
                    // Drop `stream_abort` without calling `abort()` so the committed QUIC bridge
                    // remains active for the lifetime of `client`.
                    drop(stream_abort);
                    log::debug!(
                        "thurm_iroh_connect: connected (reused={}, open_ms={open_ms}, hello_ms={hello_ms}, attempt={attempt})",
                        opened.reused_connection
                    );
                    enable_mobile_keepalive(&client);
                    opener_slot = Some(iroh_client.opener(target.clone()));
                    let transport: Box<dyn std::any::Any + Send> = Box::new(iroh_client.clone());
                    return Ok((client, Some(transport)));
                }
                Err(e) => {
                    let was_overflow = {
                        let mut guard = phase.lock();
                        if matches!(*guard, GatePhase::Overflowed) {
                            true
                        } else {
                            *guard = GatePhase::Abandoned;
                            false
                        }
                    };
                    // Abort the failed QUIC stream bridge (resets send and stops recv) before
                    // detaching so a peer keeping its send half open cannot pin the old bridge
                    // task or QUIC connection, while leaving sibling streams untouched.
                    if let Some(abort) = stream_abort.take() {
                        abort.abort();
                    }
                    drop(handoff_gate);
                    if was_overflow {
                        return Err("hello event backlog exceeded".to_owned());
                    }
                    let is_daemon_reply = matches!(e, ::thurm_client::ClientError::Daemon(_));
                    log::debug!(
                        "thurm_iroh_connect: hello failed (reused={}, open_ms={open_ms}, hello_ms={hello_ms}, attempt={attempt}): {e}",
                        opened.reused_connection
                    );
                    if !is_daemon_reply {
                        // Detach the pool slot without closing the underlying QUIC connection so
                        // any healthy sibling streams stay open (e.g. if the daemon rejected only
                        // this stream at MAX_ACTIVE_CLIENTS).
                        iroh_client.detach_connection(&peer_id, opened.connection_token);
                        if opened.reused_connection
                            && attempt == 0
                            && remaining_hello_budget(deadline, std::time::Instant::now()).is_some()
                        {
                            exclude_token = Some(opened.connection_token);
                            continue;
                        }
                    }
                    return Err(e.to_string());
                }
            }
        }
        Err(thurm_iroh::IrohError::Timeout.to_string())
    });
    match connected {
        Ok(c) => {
            unsafe {
                (*c).opener = opener_slot;
                (*c).shared.set_retention_key(Some(retention_key));
            }
            c
        }
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    unsafe extern "C" fn dummy_sign(
        _ctx: *mut c_void,
        _data: *const u8,
        _len: usize,
        _sig: *mut u8,
    ) -> bool {
        false
    }

    unsafe extern "C" fn count_drop(ctx: *mut c_void) {
        let counter = unsafe { &*(ctx as *const AtomicUsize) };
        counter.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn key_drop_runs_once_on_early_validation_errors() {
        let pub_bytes = [0x04u8; 65];
        let drops = Arc::new(AtomicUsize::new(0));
        let raw_ctx = Arc::as_ptr(&drops) as *mut c_void;

        // 1. Bad target_json on ssh_connect_with_key_drop.
        let key = thurm_device_key {
            ctx: raw_ctx,
            public_sec1: pub_bytes.as_ptr(),
            public_len: pub_bytes.len(),
            sign: Some(dummy_sign),
        };
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_ssh_connect_with_key_drop(
                c"not-json".as_ptr(),
                key,
                Some(count_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // 2. Bad target_json on direct_connect_with_key_drop.
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_direct_connect_with_key_drop(
                c"not-json".as_ptr(),
                key,
                Some(count_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 2);

        // 3. Missing sign function on valid target_json.
        let no_sign = thurm_device_key {
            ctx: raw_ctx,
            public_sec1: pub_bytes.as_ptr(),
            public_len: pub_bytes.len(),
            sign: None,
        };
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_ssh_connect_with_key_drop(
                c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}".as_ptr(),
                no_sign,
                Some(count_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 3);

        // 4. Missing public key bytes on direct_connect_with_key_drop.
        let no_pub = thurm_device_key {
            ctx: raw_ctx,
            public_sec1: std::ptr::null(),
            public_len: 0,
            sign: Some(dummy_sign),
        };
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_direct_connect_with_key_drop(
                c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}".as_ptr(),
                no_pub,
                Some(count_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn key_drop_runs_only_after_all_arc_clones_drop() {
        let pub_bytes = [0x04u8; 65];
        let drops = Arc::new(AtomicUsize::new(0));
        let raw_ctx = Arc::as_ptr(&drops) as *mut c_void;
        let key = thurm_device_key {
            ctx: raw_ctx,
            public_sec1: pub_bytes.as_ptr(),
            public_len: pub_bytes.len(),
            sign: Some(dummy_sign),
        };
        let guard = KeyCtxGuard::new(key.ctx, Some(count_drop));
        let app_key = unsafe { app_key(&key, guard) }.unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let detached = app_key.clone();
        let handle = std::thread::spawn(move || {
            let _held = detached;
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        entered_rx.recv().unwrap();

        drop(app_key);
        assert_eq!(
            drops.load(Ordering::SeqCst),
            0,
            "key_drop fired while a detached clone still held AppKey"
        );

        release_tx.send(()).unwrap();
        handle.join().unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn host_certificate_errors_map_to_unsupported_host_key_without_fingerprint() {
        let ssh_json = map_ssh_connect_error(&thurm_ssh::ConnectError::UnsupportedHostCertificate);
        let ssh_val: serde_json::Value = serde_json::from_str(&ssh_json).unwrap();
        assert_eq!(ssh_val["kind"], "unsupported_host_key");
        assert!(ssh_val.get("fingerprint").is_none());

        let direct_json =
            map_direct_connect_error(&thurm_direct::DirectError::UnsupportedHostCertificate);
        let direct_val: serde_json::Value = serde_json::from_str(&direct_json).unwrap();
        assert_eq!(direct_val["kind"], "unsupported_host_key");
        assert!(direct_val["fingerprint"].is_null());
    }

    #[test]
    fn mobile_capability_lists_opt_into_mobile_clipboard_and_port_events() {
        for caps in [
            APP_CAPABILITIES,
            REMOTE_CAPABILITIES,
            REMOTE_CAPABILITIES_NO_PORTS,
        ] {
            assert!(caps.contains(&thurm_proto::CAP_MOBILE));
            assert!(caps.contains(&thurm_proto::CAP_MOBILE_CLIPBOARD));
        }
        assert!(!APP_CAPABILITIES.contains(&thurm_proto::CAP_AGENT_STATUS_SINCE));
        assert!(REMOTE_CAPABILITIES.contains(&thurm_proto::CAP_AGENT_STATUS_SINCE));
        assert!(REMOTE_CAPABILITIES_NO_PORTS.contains(&thurm_proto::CAP_AGENT_STATUS_SINCE));
        assert!(!APP_CAPABILITIES.contains(&thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT));
        assert!(REMOTE_CAPABILITIES.contains(&thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT));
        assert!(REMOTE_CAPABILITIES_NO_PORTS.contains(&thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT));
        assert!(REMOTE_CAPABILITIES.contains(&thurm_proto::CAP_PORT_EVENTS));
        assert!(!REMOTE_CAPABILITIES_NO_PORTS.contains(&thurm_proto::CAP_PORT_EVENTS));
        assert!(!APP_CAPABILITIES.contains(&thurm_proto::CAP_PORT_EVENTS));

        assert!(REMOTE_CAPABILITIES.contains(&thurm_proto::CAP_MOBILE_EXT_UI));
        assert!(REMOTE_CAPABILITIES.contains(&thurm_proto::CAP_MOBILE_EXT_FORWARDS));
        assert!(REMOTE_CAPABILITIES_NO_PORTS.contains(&thurm_proto::CAP_MOBILE_EXT_UI));
        assert!(!REMOTE_CAPABILITIES_NO_PORTS.contains(&thurm_proto::CAP_MOBILE_EXT_FORWARDS));
        assert!(!APP_CAPABILITIES.contains(&thurm_proto::CAP_MOBILE_EXT_UI));
        assert!(!APP_CAPABILITIES.contains(&thurm_proto::CAP_MOBILE_EXT_FORWARDS));

        // CAP_AGENT_MEDIA, CAP_AGENT_STREAM, CAP_AGENT_POLICY, and CAP_AGENT_LAUNCHER come from
        // thurm_proto::CAPABILITIES and must NOT be duplicated in mobile extra-capability slices.
        assert!(thurm_proto::CAPABILITIES.contains(&thurm_proto::CAP_AGENT_STREAM));
        assert!(thurm_proto::CAPABILITIES.contains(&thurm_proto::CAP_AGENT_MEDIA));
        assert!(thurm_proto::CAPABILITIES.contains(&thurm_proto::CAP_AGENT_POLICY));
        assert!(thurm_proto::CAPABILITIES.contains(&thurm_proto::CAP_AGENT_LAUNCHER));
        for caps in [
            APP_CAPABILITIES,
            REMOTE_CAPABILITIES,
            REMOTE_CAPABILITIES_NO_PORTS,
        ] {
            assert!(!caps.contains(&thurm_proto::CAP_AGENT_STREAM));
            assert!(!caps.contains(&thurm_proto::CAP_AGENT_MEDIA));
            assert!(!caps.contains(&thurm_proto::CAP_AGENT_POLICY));
            assert!(!caps.contains(&thurm_proto::CAP_AGENT_LAUNCHER));
        }
    }

    #[test]
    fn mobile_hello_advertises_agent_media_and_agent_stream_exactly_once() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, Response, ServerMessage, codec};

        for extra in [
            APP_CAPABILITIES,
            REMOTE_CAPABILITIES,
            REMOTE_CAPABILITIES_NO_PORTS,
        ] {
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
                "mobile-cap-test",
                false,
                extra,
                |_| {},
                || {},
            )
            .unwrap();
            let sent = caps_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(
                sent.iter()
                    .filter(|c| c.as_str() == thurm_proto::CAP_AGENT_MEDIA)
                    .count(),
                1
            );
            assert_eq!(
                sent.iter()
                    .filter(|c| c.as_str() == thurm_proto::CAP_AGENT_STREAM)
                    .count(),
                1
            );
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
                    .filter(|c| c.as_str() == thurm_proto::CAP_AGENT_LAUNCHER)
                    .count(),
                1
            );
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn connect_fd_closes_owned_fd_once_and_runs_key_drop_on_early_errors() {
        use std::io::Read as _;
        use std::os::fd::IntoRawFd as _;
        use std::os::unix::net::UnixStream;

        let pub_bytes = [0x04u8; 65];
        let drops = Arc::new(AtomicUsize::new(0));
        let raw_ctx = Arc::as_ptr(&drops) as *mut c_void;
        let key = thurm_device_key {
            ctx: raw_ctx,
            public_sec1: pub_bytes.as_ptr(),
            public_len: pub_bytes.len(),
            sign: Some(dummy_sign),
        };

        // 1. fd < 0 still invokes key_drop once on both ssh and direct fd entry points.
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_ssh_connect_fd_with_key_drop(
                -1,
                c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}".as_ptr(),
                key,
                Some(count_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_direct_connect_fd_with_key_drop(
                -1,
                c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}".as_ptr(),
                key,
                Some(count_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 2);

        // 2. Bad target_json closes the passed fd immediately (peer reads EOF) and runs key_drop.
        let (ours, mut peer) = UnixStream::pair().unwrap();
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_ssh_connect_fd_with_key_drop(
                ours.into_raw_fd(),
                c"not-json".as_ptr(),
                key,
                Some(count_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 3);
        let mut buf = [0u8; 1];
        assert_eq!(peer.read(&mut buf).unwrap(), 0);

        let (ours, mut peer) = UnixStream::pair().unwrap();
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_direct_connect_fd_with_key_drop(
                ours.into_raw_fd(),
                c"not-json".as_ptr(),
                key,
                Some(count_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 4);
        assert_eq!(peer.read(&mut buf).unwrap(), 0);

        // 3. Invalid device key closes the passed fd immediately and runs key_drop.
        let no_sign = thurm_device_key {
            ctx: raw_ctx,
            public_sec1: pub_bytes.as_ptr(),
            public_len: pub_bytes.len(),
            sign: None,
        };
        let (ours, mut peer) = UnixStream::pair().unwrap();
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_ssh_connect_fd_with_key_drop(
                ours.into_raw_fd(),
                c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}".as_ptr(),
                no_sign,
                Some(count_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 5);
        assert_eq!(peer.read(&mut buf).unwrap(), 0);

        // 4. Valid key + target with closed peer fails SSH handshake cleanly, drops fd & key once.
        let (ours, peer) = UnixStream::pair().unwrap();
        drop(peer);
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_direct_connect_fd_with_key_drop(
                ours.into_raw_fd(),
                c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}".as_ptr(),
                key,
                Some(count_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 6);

        // 5. Invalid/closed positive fd fails cleanly without OwnedFd IO-safety abort and runs key_drop once.
        let closed_fd: c_int = 999_999;
        assert_eq!(unsafe { libc::fcntl(closed_fd, libc::F_GETFD) }, -1);
        for use_direct in [false, true] {
            let mut err = std::ptr::null_mut();
            let c = unsafe {
                if use_direct {
                    thurm_direct_connect_fd_with_key_drop(
                        closed_fd,
                        c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}"
                            .as_ptr(),
                        key,
                        Some(count_drop),
                        c"ios".as_ptr(),
                        None,
                        None,
                        std::ptr::null_mut(),
                        &mut err,
                    )
                } else {
                    thurm_ssh_connect_fd_with_key_drop(
                        closed_fd,
                        c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}"
                            .as_ptr(),
                        key,
                        Some(count_drop),
                        c"ios".as_ptr(),
                        None,
                        None,
                        std::ptr::null_mut(),
                        &mut err,
                    )
                }
            };
            assert!(c.is_null());
            assert!(!err.is_null());
            let err_str = unsafe { std::ffi::CStr::from_ptr(err) }
                .to_str()
                .unwrap()
                .to_owned();
            unsafe { crate::thurm_string_free(err) };
            let err_val: serde_json::Value = serde_json::from_str(&err_str).unwrap();
            assert_eq!(err_val["kind"], "failed");
        }
        assert_eq!(drops.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn auth_drop_cancel_token_and_tailscale_error_mapping() {
        let token = thurm_cancel_token_new();
        assert!(!token.is_null());
        assert!(!unsafe { &*token }.0.is_cancelled());
        unsafe { thurm_cancel_token_cancel(token) };
        assert!(unsafe { &*token }.0.is_cancelled());
        unsafe {
            thurm_cancel_token_cancel(std::ptr::null_mut());
            thurm_cancel_token_free(std::ptr::null_mut());
            thurm_cancel_token_free(token);
        }

        // AuthCtxGuard drops once on early error paths (`fd < 0` and bad `target_json`).
        let auth_drops = Arc::new(AtomicUsize::new(0));
        let auth = thurm_ssh_auth {
            auth_ctx: Arc::as_ptr(&auth_drops) as *mut c_void,
            auth_drop: Some(count_drop),
            on_prompt: None,
            on_check_url: None,
            cancel: std::ptr::null(),
            password: std::ptr::null(),
            password_len: 0,
            private_key_pem: std::ptr::null(),
            private_key_pem_len: 0,
            key_passphrase: std::ptr::null(),
            key_passphrase_len: 0,
            allow_tailscale_ssh: true,
            skip_device_key: true,
        };
        let no_key = thurm_device_key {
            ctx: std::ptr::null_mut(),
            public_sec1: std::ptr::null(),
            public_len: 0,
            sign: None,
        };
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_ssh_connect_fd_with_auth(
                -1,
                c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}".as_ptr(),
                no_key,
                None,
                &auth,
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(auth_drops.load(Ordering::SeqCst), 1);

        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_direct_connect_with_auth(
                c"not-json".as_ptr(),
                no_key,
                None,
                &auth,
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(auth_drops.load(Ordering::SeqCst), 2);

        // Invalid/closed positive fd fails cleanly and runs auth_drop once on both *_fd_with_auth.
        let closed_fd: c_int = 999_999;
        assert_eq!(unsafe { libc::fcntl(closed_fd, libc::F_GETFD) }, -1);
        for use_direct in [false, true] {
            let mut err = std::ptr::null_mut();
            let c = unsafe {
                if use_direct {
                    thurm_direct_connect_fd_with_auth(
                        closed_fd,
                        c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}"
                            .as_ptr(),
                        no_key,
                        None,
                        &auth,
                        c"ios".as_ptr(),
                        None,
                        None,
                        std::ptr::null_mut(),
                        &mut err,
                    )
                } else {
                    thurm_ssh_connect_fd_with_auth(
                        closed_fd,
                        c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}"
                            .as_ptr(),
                        no_key,
                        None,
                        &auth,
                        c"ios".as_ptr(),
                        None,
                        None,
                        std::ptr::null_mut(),
                        &mut err,
                    )
                }
            };
            assert!(c.is_null());
            assert!(!err.is_null());
            unsafe { crate::thurm_string_free(err) };
        }
        assert_eq!(auth_drops.load(Ordering::SeqCst), 4);

        // Structured JSON for tailscale_check_required and auth_cancelled.
        let ssh_json = map_ssh_connect_error(&thurm_ssh::ConnectError::TailscaleCheckRequired(
            "https://auth.example.com/check/42".into(),
        ));
        let ssh_val: serde_json::Value = serde_json::from_str(&ssh_json).unwrap();
        assert_eq!(ssh_val["kind"], "tailscale_check_required");
        assert_eq!(ssh_val["url"], "https://auth.example.com/check/42");

        let direct_json = map_direct_connect_error(
            &thurm_direct::DirectError::TailscaleCheckRequired(
                "https://auth.example.com/check/99".into(),
            ),
        );
        let direct_val: serde_json::Value = serde_json::from_str(&direct_json).unwrap();
        assert_eq!(direct_val["kind"], "tailscale_check_required");
        assert_eq!(direct_val["url"], "https://auth.example.com/check/99");

        let cancelled = map_ssh_connect_error(&thurm_ssh::ConnectError::AuthCancelled);
        let cancelled_val: serde_json::Value = serde_json::from_str(&cancelled).unwrap();
        assert_eq!(cancelled_val["kind"], "auth_cancelled");
    }

    #[test]
    fn managed_ssh_rejects_direct_only_credentials_and_inspect_validates_keys() {
        use std::io::Read as _;
        use std::os::fd::IntoRawFd as _;
        use std::os::unix::net::UnixStream;

        // 1. Managed `.ssh` targets MUST reject non-null password / private_key_pem / on_prompt,
        //    still running auth_drop, key_drop, and closing passed fd once.
        let auth_drops = Arc::new(AtomicUsize::new(0));
        let key_drops = Arc::new(AtomicUsize::new(0));
        let pub_bytes = [0x04u8; 65];
        let key = thurm_device_key {
            ctx: Arc::as_ptr(&key_drops) as *mut c_void,
            public_sec1: pub_bytes.as_ptr(),
            public_len: pub_bytes.len(),
            sign: Some(dummy_sign),
        };
        let pw = b"secret-pw";
        let auth_with_pw = thurm_ssh_auth {
            auth_ctx: Arc::as_ptr(&auth_drops) as *mut c_void,
            auth_drop: Some(count_drop),
            on_prompt: None,
            on_check_url: None,
            cancel: std::ptr::null(),
            password: pw.as_ptr(),
            password_len: pw.len(),
            private_key_pem: std::ptr::null(),
            private_key_pem_len: 0,
            key_passphrase: std::ptr::null(),
            key_passphrase_len: 0,
            allow_tailscale_ssh: false,
            skip_device_key: false,
        };
        let (ours, mut peer) = UnixStream::pair().unwrap();
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_ssh_connect_fd_with_auth(
                ours.into_raw_fd(),
                c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[]}".as_ptr(),
                key,
                Some(count_drop),
                &auth_with_pw,
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        let err_str = unsafe { std::ffi::CStr::from_ptr(err) }.to_str().unwrap().to_owned();
        unsafe { crate::thurm_string_free(err) };
        let err_val: serde_json::Value = serde_json::from_str(&err_str).unwrap();
        assert_eq!(err_val["kind"], "auth_failed");
        assert_eq!(auth_drops.load(Ordering::SeqCst), 1);
        assert_eq!(key_drops.load(Ordering::SeqCst), 1);
        let mut buf = [0u8; 1];
        assert_eq!(peer.read(&mut buf).unwrap(), 0);

        // 2. thurm_prompt_reply_push handles empty non-NULL, UTF-8, NULL, and invalid UTF-8.
        let mut reply = thurm_prompt_reply {
            answers: Vec::new(),
        };
        let dummy = [0u8; 1];
        assert!(unsafe { thurm_prompt_reply_push(&mut reply, dummy.as_ptr(), 0) });
        assert!(unsafe { thurm_prompt_reply_push(&mut reply, b"otp".as_ptr(), 3) });
        assert!(!unsafe { thurm_prompt_reply_push(&mut reply, std::ptr::null(), 0) });
        assert!(!unsafe { thurm_prompt_reply_push(&mut reply, [0xffu8].as_ptr(), 1) });
        assert_eq!(reply.answers.len(), 2);
        assert_eq!(reply.answers[0].expose(), "");
        assert_eq!(reply.answers[1].expose(), "otp");

        // 3. thurm_ssh_inspect_private_key handles valid, unsupported RSA, and invalid PEM.
        let mut err = std::ptr::null_mut();
        // Throwaway test-only Ed25519 key literal generated strictly for unit test coverage.
        let ed_pem = b"-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIH3vCZ6bi0LoqM4d4a4M4UHVKYXJ9PEJQBnGjIdTkZCg\n-----END PRIVATE KEY-----\n";
        let out = unsafe {
            thurm_ssh_inspect_private_key(
                ed_pem.as_ptr(),
                ed_pem.len(),
                std::ptr::null(),
                0,
                &mut err,
            )
        };
        assert!(err.is_null(), "unexpected error inspecting Ed25519 key");
        assert!(!out.is_null());
        let ok_str = unsafe { std::ffi::CStr::from_ptr(out) }.to_str().unwrap().to_owned();
        unsafe { crate::thurm_string_free(out) };
        let ok_val: serde_json::Value = serde_json::from_str(&ok_str).unwrap();
        assert_eq!(ok_val["algorithm"], "ssh-ed25519");
        assert!(ok_val["fingerprint"]
            .as_str()
            .unwrap()
            .starts_with("SHA256:"));
        assert!(ok_val["public_key"]
            .as_str()
            .unwrap()
            .starts_with("ssh-ed25519 "));

        let mut err = std::ptr::null_mut();
        let rsa_pem = b"-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----\n";
        let out = unsafe {
            thurm_ssh_inspect_private_key(
                rsa_pem.as_ptr(),
                rsa_pem.len(),
                std::ptr::null(),
                0,
                &mut err,
            )
        };
        assert!(out.is_null());
        let err_str = unsafe { std::ffi::CStr::from_ptr(err) }.to_str().unwrap().to_owned();
        unsafe { crate::thurm_string_free(err) };
        let err_val: serde_json::Value = serde_json::from_str(&err_str).unwrap();
        assert_eq!(err_val["kind"], "unsupported_key");

        let mut err = std::ptr::null_mut();
        let out = unsafe {
            thurm_ssh_inspect_private_key(std::ptr::null(), 0, std::ptr::null(), 0, &mut err)
        };
        assert!(out.is_null());
        let err_str = unsafe { std::ffi::CStr::from_ptr(err) }.to_str().unwrap().to_owned();
        unsafe { crate::thurm_string_free(err) };
        let err_val: serde_json::Value = serde_json::from_str(&err_str).unwrap();
        assert_eq!(err_val["kind"], "invalid_key");

        // 4. DirectError JSON mapping distinguishes every Layer 3 error kind from key_rejected.
        for (err_variant, expected_kind) in [
            (thurm_direct::DirectError::PasswordRejected, "password_rejected"),
            (thurm_direct::DirectError::ImportedKeyRejected, "imported_key_rejected"),
            (thurm_direct::DirectError::PassphraseRequired, "passphrase_required"),
            (thurm_direct::DirectError::BadPassphrase, "bad_passphrase"),
            (thurm_direct::DirectError::UnsupportedKey("rsa".into()), "unsupported_key"),
            (thurm_direct::DirectError::InvalidKey("bad".into()), "invalid_key"),
            (thurm_direct::DirectError::AuthCancelled, "auth_cancelled"),
            (thurm_direct::DirectError::AuthFailed("nope".into()), "auth_failed"),
        ] {
            let json = map_direct_connect_error(&err_variant);
            let val: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(val["kind"], expected_kind);
        }

        // 5. Target & DirectTarget JSON deserialization for allow_tailscale_ssh & ssh_compression.
        let ssh_default: thurm_ssh::Target = serde_json::from_str(
            r#"{"host":"127.0.0.1","port":22,"user":"me","host_keys":[]}"#,
        )
        .unwrap();
        assert!(!ssh_default.allow_tailscale_ssh);
        assert_eq!(ssh_default.ssh_compression, None);

        let ssh_custom: thurm_ssh::Target = serde_json::from_str(
            r#"{"host":"127.0.0.1","port":22,"user":"me","host_keys":[],"allow_tailscale_ssh":true,"ssh_compression":true}"#,
        )
        .unwrap();
        assert!(ssh_custom.allow_tailscale_ssh);
        assert_eq!(ssh_custom.ssh_compression, Some(true));

        let direct_default: thurm_direct::DirectTarget = serde_json::from_str(
            r#"{"host":"127.0.0.1","port":22,"user":"me","host_keys":[],"mode":"ssh"}"#,
        )
        .unwrap();
        assert!(!direct_default.allow_tailscale_ssh);
        assert_eq!(direct_default.ssh_compression, None);

        let direct_custom: thurm_direct::DirectTarget = serde_json::from_str(
            r#"{"host":"127.0.0.1","port":22,"user":"me","host_keys":[],"mode":"ssh","allow_tailscale_ssh":true,"ssh_compression":false}"#,
        )
        .unwrap();
        assert!(direct_custom.allow_tailscale_ssh);
        assert_eq!(direct_custom.ssh_compression, Some(false));

        // 6. Invalid UTF-8 password / key_passphrase invoke auth_drop & key_drop exactly once on
        //    both `thurm_direct_connect_with_auth` and `thurm_direct_connect_fd_with_auth`.
        let bad_utf8 = [0xffu8, 0xfe];
        for (use_passphrase, expected_kind) in [(false, "auth_failed"), (true, "bad_passphrase")] {
            for use_fd in [false, true] {
                let auth_drops = Arc::new(AtomicUsize::new(0));
                let key_drops = Arc::new(AtomicUsize::new(0));
                let key_with_drop = thurm_device_key {
                    ctx: Arc::as_ptr(&key_drops) as *mut c_void,
                    public_sec1: pub_bytes.as_ptr(),
                    public_len: pub_bytes.len(),
                    sign: Some(dummy_sign),
                };
                let auth_bad = thurm_ssh_auth {
                    auth_ctx: Arc::as_ptr(&auth_drops) as *mut c_void,
                    auth_drop: Some(count_drop),
                    on_prompt: None,
                    on_check_url: None,
                    cancel: std::ptr::null(),
                    password: if use_passphrase {
                        std::ptr::null()
                    } else {
                        bad_utf8.as_ptr()
                    },
                    password_len: if use_passphrase { 0 } else { bad_utf8.len() },
                    private_key_pem: std::ptr::null(),
                    private_key_pem_len: 0,
                    key_passphrase: if use_passphrase {
                        bad_utf8.as_ptr()
                    } else {
                        std::ptr::null()
                    },
                    key_passphrase_len: if use_passphrase { bad_utf8.len() } else { 0 },
                    allow_tailscale_ssh: false,
                    skip_device_key: false,
                };
                let target_json =
                    c"{\"host\":\"127.0.0.1\",\"port\":22,\"user\":\"me\",\"host_keys\":[],\"mode\":\"ssh\"}"
                        .as_ptr();
                let mut err = std::ptr::null_mut();
                let mut peer_opt = None;
                let c = unsafe {
                    if use_fd {
                        let (ours, peer) = UnixStream::pair().unwrap();
                        peer_opt = Some(peer);
                        thurm_direct_connect_fd_with_auth(
                            ours.into_raw_fd(),
                            target_json,
                            key_with_drop,
                            Some(count_drop),
                            &auth_bad,
                            c"ios".as_ptr(),
                            None,
                            None,
                            std::ptr::null_mut(),
                            &mut err,
                        )
                    } else {
                        thurm_direct_connect_with_auth(
                            target_json,
                            key_with_drop,
                            Some(count_drop),
                            &auth_bad,
                            c"ios".as_ptr(),
                            None,
                            None,
                            std::ptr::null_mut(),
                            &mut err,
                        )
                    }
                };
                assert!(c.is_null());
                assert!(!err.is_null());
                let err_str = unsafe { std::ffi::CStr::from_ptr(err) }
                    .to_str()
                    .unwrap()
                    .to_owned();
                unsafe { crate::thurm_string_free(err) };
                let err_val: serde_json::Value = serde_json::from_str(&err_str).unwrap();
                assert_eq!(err_val["kind"], expected_kind);
                assert_eq!(
                    auth_drops.load(Ordering::SeqCst),
                    1,
                    "auth_drop must run exactly once (use_passphrase={use_passphrase}, use_fd={use_fd})"
                );
                assert_eq!(
                    key_drops.load(Ordering::SeqCst),
                    1,
                    "key_drop must run exactly once"
                );
                if let Some(mut peer) = peer_opt {
                    let mut buf = [0u8; 1];
                    assert_eq!(peer.read(&mut buf).unwrap(), 0);
                }
            }
        }
    }

    #[test]
    fn ffi_direct_connect_fd_with_check_url_only_handles_kbi_passphrase_and_key_rejected() {
        use std::ffi::CString;
        use std::os::fd::IntoRawFd as _;
        use thurm_ssh::DeviceKey as _;
        use thurm_ssh::testing::{KbiChallenge, Options, TestKey, serve_with, target};

        struct UrlLog {
            urls: std::sync::Mutex<Vec<String>>,
            drops: Arc<AtomicUsize>,
        }
        unsafe extern "C" fn record_url(ctx: *mut c_void, url: *const c_char) {
            let log = unsafe { &*(ctx as *const UrlLog) };
            let url = unsafe { std::ffi::CStr::from_ptr(url) }
                .to_str()
                .unwrap()
                .to_owned();
            log.urls.lock().unwrap().push(url);
        }
        unsafe extern "C" fn drop_url_log(ctx: *mut c_void) {
            let log = unsafe { &*(ctx as *const UrlLog) };
            log.drops.fetch_add(1, Ordering::SeqCst);
        }

        struct RealKeyCtx {
            key: Arc<TestKey>,
            drops: Arc<AtomicUsize>,
        }
        unsafe extern "C" fn real_sign(
            ctx: *mut c_void,
            data: *const u8,
            len: usize,
            sig: *mut u8,
        ) -> bool {
            let kctx = unsafe { &*(ctx as *const RealKeyCtx) };
            let msg = unsafe { std::slice::from_raw_parts(data, len) };
            let Ok(raw_sig) = kctx.key.sign(msg) else {
                return false;
            };
            unsafe { std::ptr::copy_nonoverlapping(raw_sig.as_ptr(), sig, raw_sig.len()) };
            true
        }
        unsafe extern "C" fn drop_real_key(ctx: *mut c_void) {
            let kctx = unsafe { &*(ctx as *const RealKeyCtx) };
            kctx.drops.fetch_add(1, Ordering::SeqCst);
        }

        let test_key = TestKey::new(1);
        let pub_sec1 = test_key.public_sec1();

        let make_target_cstr = |server: &thurm_ssh::testing::TestServer| -> CString {
            let t = target(server);
            let json = serde_json::json!({
                "host": t.host,
                "port": t.port,
                "user": t.user,
                "host_keys": t.host_keys,
                "mode": "ssh",
            })
            .to_string();
            CString::new(json).unwrap()
        };

        // Scenario A: Static password succeeds against single-prompt hidden KBI server (PAM)
        // when `on_check_url != NULL` and `on_prompt == NULL`.
        let pam_server = serve_with(
            &test_key,
            Options {
                reject_publickey: true,
                kbi_challenge: Some(KbiChallenge {
                    name: String::new(),
                    instructions: String::new(),
                    prompts: vec![("Password: ".into(), false)],
                    expected_answers: vec!["pam-secret".into()],
                }),
                ..Default::default()
            },
        );
        let pam_target = make_target_cstr(&pam_server);
        let url_log = UrlLog {
            urls: std::sync::Mutex::new(Vec::new()),
            drops: Arc::new(AtomicUsize::new(0)),
        };
        let key_ctx = RealKeyCtx {
            key: test_key.clone(),
            drops: Arc::new(AtomicUsize::new(0)),
        };
        let dev_key = thurm_device_key {
            ctx: (&raw const key_ctx) as *mut c_void,
            public_sec1: pub_sec1.as_ptr(),
            public_len: pub_sec1.len(),
            sign: Some(real_sign),
        };
        let pw = b"pam-secret";
        let auth_a = thurm_ssh_auth {
            auth_ctx: (&raw const url_log) as *mut c_void,
            auth_drop: Some(drop_url_log),
            on_prompt: None,
            on_check_url: Some(record_url),
            cancel: std::ptr::null(),
            password: pw.as_ptr(),
            password_len: pw.len(),
            private_key_pem: std::ptr::null(),
            private_key_pem_len: 0,
            key_passphrase: std::ptr::null(),
            key_passphrase_len: 0,
            allow_tailscale_ssh: false,
            skip_device_key: false,
        };
        let mut err = std::ptr::null_mut();
        let client = unsafe {
            thurm_direct_connect_fd_with_auth(
                pam_server.connect_socketpair().into_raw_fd(),
                pam_target.as_ptr(),
                dev_key,
                Some(drop_real_key),
                &auth_a,
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(err.is_null(), "Scenario A failed unexpectedly");
        assert!(!client.is_null());
        unsafe { crate::thurm_disconnect(client) };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while (url_log.drops.load(Ordering::SeqCst) < 1
            || key_ctx.drops.load(Ordering::SeqCst) < 1)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(url_log.drops.load(Ordering::SeqCst), 1);
        assert_eq!(key_ctx.drops.load(Ordering::SeqCst), 1);
        assert!(url_log.urls.lock().unwrap().is_empty());

        // Scenario B: Encrypted PEM with `key_passphrase = NULL` returns `"passphrase_required"`
        // (NOT `"auth_cancelled"`) when `on_check_url != NULL` and `on_prompt == NULL`.
        let enc_pem =
            b"-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n";
        let auth_b = thurm_ssh_auth {
            auth_ctx: (&raw const url_log) as *mut c_void,
            auth_drop: Some(drop_url_log),
            on_prompt: None,
            on_check_url: Some(record_url),
            cancel: std::ptr::null(),
            password: std::ptr::null(),
            password_len: 0,
            private_key_pem: enc_pem.as_ptr(),
            private_key_pem_len: enc_pem.len(),
            key_passphrase: std::ptr::null(),
            key_passphrase_len: 0,
            allow_tailscale_ssh: false,
            skip_device_key: false,
        };
        let mut err = std::ptr::null_mut();
        let client = unsafe {
            thurm_direct_connect_fd_with_auth(
                pam_server.connect_socketpair().into_raw_fd(),
                pam_target.as_ptr(),
                dev_key,
                Some(drop_real_key),
                &auth_b,
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(client.is_null());
        assert!(!err.is_null());
        let err_str = unsafe { std::ffi::CStr::from_ptr(err) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::thurm_string_free(err) };
        let err_val: serde_json::Value = serde_json::from_str(&err_str).unwrap();
        assert_eq!(err_val["kind"], "passphrase_required");
        assert_eq!(url_log.drops.load(Ordering::SeqCst), 2);
        assert_eq!(key_ctx.drops.load(Ordering::SeqCst), 2);

        // Scenario C: Rejected DeviceKey on a server advertising `password` and
        // `keyboard-interactive` returns `"key_rejected"` (NOT `"auth_cancelled"`) when
        // `on_check_url != NULL` and `on_prompt == NULL`.
        let multi_server = serve_with(
            &test_key,
            Options {
                reject_publickey: true,
                password: Some("server-pw".into()),
                kbi_challenge: Some(KbiChallenge {
                    name: "PAM".into(),
                    instructions: String::new(),
                    prompts: vec![("Password: ".into(), false)],
                    expected_answers: vec!["server-pw".into()],
                }),
                ..Default::default()
            },
        );
        let multi_target = make_target_cstr(&multi_server);
        let auth_c = thurm_ssh_auth {
            auth_ctx: (&raw const url_log) as *mut c_void,
            auth_drop: Some(drop_url_log),
            on_prompt: None,
            on_check_url: Some(record_url),
            cancel: std::ptr::null(),
            password: std::ptr::null(),
            password_len: 0,
            private_key_pem: std::ptr::null(),
            private_key_pem_len: 0,
            key_passphrase: std::ptr::null(),
            key_passphrase_len: 0,
            allow_tailscale_ssh: false,
            skip_device_key: false,
        };
        let mut err = std::ptr::null_mut();
        let client = unsafe {
            thurm_direct_connect_fd_with_auth(
                multi_server.connect_socketpair().into_raw_fd(),
                multi_target.as_ptr(),
                dev_key,
                Some(drop_real_key),
                &auth_c,
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(client.is_null());
        assert!(!err.is_null());
        let err_str = unsafe { std::ffi::CStr::from_ptr(err) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::thurm_string_free(err) };
        let err_val: serde_json::Value = serde_json::from_str(&err_str).unwrap();
        assert_eq!(err_val["kind"], "key_rejected");
        assert_eq!(url_log.drops.load(Ordering::SeqCst), 3);
        assert_eq!(key_ctx.drops.load(Ordering::SeqCst), 3);
        assert!(url_log.urls.lock().unwrap().is_empty());
    }

    #[test]
    fn direct_app_capabilities_never_advertise_deflate() {
        // Direct connections default `DirectTarget.ssh_compression` to `true`, so `APP_CAPABILITIES`
        // must never advertise `CAP_DEFLATE` or `CAP_DEFLATE_V2` (preventing double compression).
        assert!(!APP_CAPABILITIES.contains(&thurm_proto::CAP_DEFLATE));
        assert!(!APP_CAPABILITIES.contains(&thurm_proto::CAP_DEFLATE_V2));
        assert!(REMOTE_CAPABILITIES.contains(&thurm_proto::CAP_DEFLATE));
        assert!(REMOTE_CAPABILITIES.contains(&thurm_proto::CAP_DEFLATE_V2));
    }

    unsafe extern "C" fn count_dial_drop(ctx: *mut c_void) {
        let counter = unsafe { &*(ctx as *const AtomicUsize) };
        counter.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn failing_dial_fd(
        _ctx: *mut c_void,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> c_int {
        let msg = b"no route\0";
        if !err_buf.is_null() && err_cap >= msg.len() {
            unsafe {
                std::ptr::copy_nonoverlapping(msg.as_ptr().cast::<c_char>(), err_buf, msg.len());
            }
        }
        -1
    }

    #[test]
    fn tailnet_connect_fd_with_dialer_runs_dial_drop_once_on_errors_and_none_dialer() {
        let drops = Arc::new(AtomicUsize::new(0));
        let dial_ctx = Arc::as_ptr(&drops) as *mut c_void;

        // 1. Invalid fd (< 0) with dialer -> NULL and dial_drop invoked once.
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_tailnet_connect_fd_with_dialer(
                -1,
                c"wss://node.ts.net/v1/connect".as_ptr(),
                Some(failing_dial_fd),
                dial_ctx,
                Some(count_dial_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // 2. NULL url with dialer -> NULL and dial_drop invoked once.
        let (ours, _theirs) = UnixStream::pair().unwrap();
        use std::os::fd::IntoRawFd as _;
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_tailnet_connect_plain_fd_with_dialer(
                ours.into_raw_fd(),
                std::ptr::null(),
                Some(failing_dial_fd),
                dial_ctx,
                Some(count_dial_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 2);

        // 3. dial_fd == None still runs dial_drop once immediately.
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_tailnet_connect_fd_with_dialer(
                -1,
                c"wss://node.ts.net/v1/connect".as_ptr(),
                None,
                dial_ctx,
                Some(count_dial_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 3);

        // 4. Connect handshake failure on closed peer fd -> NULL and dial_drop runs once.
        let (ours, theirs) = UnixStream::pair().unwrap();
        drop(theirs);
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_tailnet_connect_plain_fd_with_dialer(
                ours.into_raw_fd(),
                c"ws://127.0.0.1/v1/connect".as_ptr(),
                Some(failing_dial_fd),
                dial_ctx,
                Some(count_dial_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(drops.load(Ordering::SeqCst), 4);
    }

    fn sha1(data: &[u8]) -> [u8; 20] {
        let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
        let mut msg = data.to_vec();
        let bit_len = (data.len() as u64) * 8;
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in msg.chunks_exact(64) {
            let mut w = [0u32; 80];
            for (i, word) in chunk.chunks_exact(4).enumerate() {
                w[i] = u32::from_be_bytes(word.try_into().unwrap());
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let [mut a, mut b, mut c, mut d, mut e] = h;
            for (i, &wi) in w.iter().enumerate() {
                let (f, k) = match i {
                    0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                    20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                    40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                    _ => (b ^ c ^ d, 0xCA62C1D6),
                };
                let temp = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = temp;
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
        }
        let mut out = [0u8; 20];
        for (i, word) in h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn b64(bytes: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as usize;
            let b1 = *chunk.get(1).unwrap_or(&0) as usize;
            let b2 = *chunk.get(2).unwrap_or(&0) as usize;
            out.push(T[b0 >> 2] as char);
            out.push(T[((b0 & 3) << 4) | (b1 >> 4)] as char);
            out.push(if chunk.len() > 1 {
                T[((b1 & 0xf) << 2) | (b2 >> 6)] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                T[b2 & 0x3f] as char
            } else {
                '='
            });
        }
        out
    }

    fn ws_accept_handshake(ws: &mut UnixStream) {
        use std::io::{Read as _, Write as _};
        let mut req = Vec::new();
        let mut buf = [0u8; 1];
        while !req.ends_with(b"\r\n\r\n") {
            ws.read_exact(&mut buf).unwrap();
            req.push(buf[0]);
        }
        let req_str = String::from_utf8_lossy(&req);
        let key = req_str
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("Sec-WebSocket-Key")
                    .then(|| v.trim())
            })
            .unwrap();
        let accept = b64(&sha1(
            format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
        ));
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        ws.write_all(resp.as_bytes()).unwrap();
    }

    fn ws_write_frame(ws: &mut UnixStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
        use std::io::Write as _;
        let mut hdr = Vec::with_capacity(10);
        hdr.push(0x80 | opcode);
        if payload.len() < 126 {
            hdr.push(payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            hdr.push(126);
            hdr.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            hdr.push(127);
            hdr.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        ws.write_all(&hdr)?;
        ws.write_all(payload)
    }

    fn ws_read_frame(ws: &mut UnixStream) -> std::io::Result<Option<(u8, Vec<u8>)>> {
        use std::io::Read as _;
        let mut h = [0u8; 2];
        if let Err(e) = ws.read_exact(&mut h) {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                return Ok(None);
            }
            return Err(e);
        }
        let opcode = h[0] & 0x0f;
        let masked = (h[1] & 0x80) != 0;
        let len7 = h[1] & 0x7f;
        let len = match len7 {
            0..=125 => len7 as usize,
            126 => {
                let mut b = [0u8; 2];
                ws.read_exact(&mut b)?;
                u16::from_be_bytes(b) as usize
            }
            _ => {
                let mut b = [0u8; 8];
                ws.read_exact(&mut b)?;
                u64::from_be_bytes(b) as usize
            }
        };
        let mut mask = [0u8; 4];
        if masked {
            ws.read_exact(&mut mask)?;
        }
        let mut payload = vec![0u8; len];
        ws.read_exact(&mut payload)?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        Ok(Some((opcode, payload)))
    }

    fn spawn_ws_daemon_bridge(
        mut ws_peer: UnixStream,
        uploaded: Arc<std::sync::Mutex<Vec<u8>>>,
        download_bytes: Vec<u8>,
    ) -> std::thread::JoinHandle<()> {
        use std::io::{Read as _, Write as _};
        use thurm_proto::stream::{StreamClose, StreamFrame};
        use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

        std::thread::spawn(move || {
            ws_accept_handshake(&mut ws_peer);
            let (bridge_sock, daemon_sock) = UnixStream::pair().unwrap();
            let mut bridge_rd = bridge_sock.try_clone().unwrap();
            let mut bridge_wr = bridge_sock;
            let mut ws_rd = ws_peer.try_clone().unwrap();
            let mut ws_wr = ws_peer;

            let up_thread = std::thread::spawn(move || {
                while let Ok(Some((opcode, payload))) = ws_read_frame(&mut ws_rd) {
                    match opcode {
                        0x02 => {
                            if bridge_wr.write_all(&payload).is_err() {
                                break;
                            }
                        }
                        0x08 => break,
                        0x09 => {
                            let _ = ws_write_frame(&mut ws_rd, 0x0a, &payload);
                        }
                        _ => {}
                    }
                }
                let _ = bridge_wr.shutdown(std::net::Shutdown::Both);
            });

            let down_thread = std::thread::spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                while let Ok(n) = bridge_rd.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if ws_write_frame(&mut ws_wr, 0x02, &buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = ws_write_frame(&mut ws_wr, 0x08, &[]);
                let _ = ws_wr.shutdown(std::net::Shutdown::Both);
            });

            let mut r = std::io::BufReader::new(daemon_sock.try_clone().unwrap());
            let mut w = daemon_sock;
            while let Ok(Some(frame)) = codec::read_frame(&mut r) {
                let env: Envelope = codec::decode(&frame).unwrap();
                match env.request {
                    Request::Hello { .. } => {
                        let msg = ServerMessage::Response {
                            id: env.id,
                            result: Ok(Response::Hello {
                                version: thurm_proto::PROTOCOL_VERSION,
                                daemon_pid: 1,
                                restored: false,
                                build: "test".into(),
                                capabilities: thurm_proto::CAPABILITIES
                                    .iter()
                                    .map(|c| (*c).to_owned())
                                    .collect(),
                            }),
                        };
                        let _ = w.write_all(&codec::encode(&msg).unwrap());
                    }
                    Request::UploadBegin { .. } => {
                        let msg = ServerMessage::Response {
                            id: env.id,
                            result: Ok(Response::Ticket {
                                ticket: "ws-up".into(),
                                expires_ms: 10_000,
                            }),
                        };
                        let _ = w.write_all(&codec::encode(&msg).unwrap());
                    }
                    Request::DownloadBegin { path, .. } => {
                        let msg = ServerMessage::Response {
                            id: env.id,
                            result: Ok(Response::Download(thurm_proto::DownloadInfo {
                                ticket: Some("ws-down".into()),
                                expires_ms: 10_000,
                                name: "dl.bin".into(),
                                path,
                                size: download_bytes.len() as u64,
                                modified: 0,
                                version: None,
                                not_modified: false,
                            })),
                        };
                        let _ = w.write_all(&codec::encode(&msg).unwrap());
                    }
                    Request::StreamOpen { ticket } => {
                        let msg = ServerMessage::Response {
                            id: env.id,
                            result: Ok(Response::Ok),
                        };
                        let _ = w.write_all(&codec::encode(&msg).unwrap());
                        if ticket == "ws-up" {
                            while let Ok(Some(sf)) = thurm_proto::stream::read_frame(&mut r) {
                                match sf {
                                    StreamFrame::Data(d) => {
                                        uploaded.lock().unwrap().extend_from_slice(&d);
                                    }
                                    StreamFrame::End => {
                                        let _ = thurm_proto::stream::write_frame(
                                            &mut w,
                                            &StreamFrame::Close(StreamClose::Ok),
                                        );
                                        break;
                                    }
                                    StreamFrame::Close(_) => break,
                                }
                            }
                        } else if ticket == "ws-down" {
                            let _ = thurm_proto::stream::write_frame(
                                &mut w,
                                &StreamFrame::Data(download_bytes.clone()),
                            );
                            let _ = thurm_proto::stream::write_frame(&mut w, &StreamFrame::End);
                            let _ = thurm_proto::stream::read_frame(&mut r);
                            let _ = thurm_proto::stream::write_frame(
                                &mut w,
                                &StreamFrame::Close(StreamClose::Ok),
                            );
                        }
                        break;
                    }
                    _ => {
                        let msg = ServerMessage::Response {
                            id: env.id,
                            result: Ok(Response::Ok),
                        };
                        let _ = w.write_all(&codec::encode(&msg).unwrap());
                    }
                }
            }
            let _ = w.shutdown(std::net::Shutdown::Both);
            let _ = up_thread.join();
            let _ = down_thread.join();
        })
    }

    #[test]
    fn tailnet_connect_plain_fd_with_dialer_transfers_and_defers_dial_drop_until_opener_drops() {
        use std::ffi::CStr;
        use std::io::{Read as _, Write as _};
        use std::os::fd::IntoRawFd as _;

        struct DialState {
            drops: AtomicUsize,
            dials: AtomicUsize,
            uploaded: Arc<std::sync::Mutex<Vec<u8>>>,
            download_bytes: Vec<u8>,
            bridges: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
        }

        unsafe extern "C" fn test_dial_fd(
            ctx: *mut c_void,
            _err_buf: *mut c_char,
            _err_cap: usize,
        ) -> c_int {
            let st = unsafe { &*(ctx as *const DialState) };
            st.dials.fetch_add(1, Ordering::SeqCst);
            let (ours, theirs) = UnixStream::pair().unwrap();
            let jh = spawn_ws_daemon_bridge(theirs, st.uploaded.clone(), st.download_bytes.clone());
            st.bridges.lock().unwrap().push(jh);
            ours.into_raw_fd()
        }

        unsafe extern "C" fn test_dial_drop(ctx: *mut c_void) {
            let st = unsafe { &*(ctx as *const DialState) };
            st.drops.fetch_add(1, Ordering::SeqCst);
        }

        let dir = std::path::PathBuf::from(format!("/tmp/thurm-ffi-mob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("up.bin");
        let dst_path = dir.join("down.bin");
        std::fs::File::create(&src_path)
            .unwrap()
            .write_all(b"tailnet-dialer-upload")
            .unwrap();

        let state = Arc::new(DialState {
            drops: AtomicUsize::new(0),
            dials: AtomicUsize::new(0),
            uploaded: Arc::new(std::sync::Mutex::new(Vec::new())),
            download_bytes: b"tailnet-dialer-download".to_vec(),
            bridges: std::sync::Mutex::new(Vec::new()),
        });
        let (primary_ours, primary_theirs) = UnixStream::pair().unwrap();
        let primary_bridge = spawn_ws_daemon_bridge(
            primary_theirs,
            state.uploaded.clone(),
            state.download_bytes.clone(),
        );

        let mut err = std::ptr::null_mut();
        let client = unsafe {
            thurm_tailnet_connect_plain_fd_with_dialer(
                primary_ours.into_raw_fd(),
                c"ws://127.0.0.1/v1/connect".as_ptr(),
                Some(test_dial_fd),
                Arc::as_ptr(&state) as *mut c_void,
                Some(test_dial_drop),
                c"ios-test".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(
            err.is_null(),
            "{}",
            unsafe { CStr::from_ptr(err) }.to_string_lossy()
        );
        assert!(!client.is_null());
        assert!(unsafe { crate::thurm_has_capability(client, c"transfer".as_ptr()) });

        struct TransferResult {
            tx: std::sync::mpsc::Sender<serde_json::Value>,
        }
        unsafe extern "C" fn transfer_cb(ctx: *mut c_void, json: *const c_char) {
            let r = unsafe { &*(ctx as *const TransferResult) };
            let s = unsafe { CStr::from_ptr(json) }.to_str().unwrap();
            let v: serde_json::Value = serde_json::from_str(s).unwrap();
            if v.get("finished") == Some(&serde_json::Value::Bool(true)) {
                let _ = r.tx.send(v);
            }
        }

        // Upload via dial_fd secondary stream.
        let (up_tx, up_rx) = std::sync::mpsc::channel();
        let up_res = TransferResult { tx: up_tx };
        let files_json =
            std::ffi::CString::new(serde_json::json!([{"path": src_path}]).to_string()).unwrap();
        let up_id = unsafe {
            crate::transfer::thurm_upload(
                client,
                1,
                files_json.as_ptr(),
                Some(transfer_cb),
                (&up_res as *const TransferResult).cast_mut().cast(),
            )
        };
        assert_ne!(up_id, 0);
        let up_done = up_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(up_done["error"], serde_json::Value::Null, "{up_done}");
        assert_eq!(*state.uploaded.lock().unwrap(), b"tailnet-dialer-upload");

        // Download via dial_fd secondary stream.
        let (dl_tx, dl_rx) = std::sync::mpsc::channel();
        let dl_res = TransferResult { tx: dl_tx };
        let dst_c = std::ffi::CString::new(dst_path.to_str().unwrap()).unwrap();
        let dl_id = unsafe {
            crate::transfer::thurm_download(
                client,
                1,
                c"dl.bin".as_ptr(),
                dst_c.as_ptr(),
                std::ptr::null(),
                0,
                Some(transfer_cb),
                (&dl_res as *const TransferResult).cast_mut().cast(),
            )
        };
        assert_ne!(dl_id, 0);
        let dl_done = dl_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(dl_done["error"], serde_json::Value::Null, "{dl_done}");
        let mut downloaded = Vec::new();
        std::fs::File::open(&dst_path)
            .unwrap()
            .read_to_end(&mut downloaded)
            .unwrap();
        assert_eq!(downloaded, b"tailnet-dialer-download");
        assert_eq!(state.dials.load(Ordering::SeqCst), 2);

        // Hold an extra opener clone across disconnect to verify dial_drop waits until the last
        // reference drops.
        let held_opener = unsafe { crate::client_ref(client) }
            .unwrap()
            .opener
            .clone()
            .unwrap();
        unsafe { crate::thurm_disconnect(client) };
        assert_eq!(state.drops.load(Ordering::SeqCst), 0);
        drop(held_opener);
        assert_eq!(state.drops.load(Ordering::SeqCst), 1);

        primary_bridge.join().unwrap();
        for jh in state.bridges.lock().unwrap().drain(..) {
            jh.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tailnet_connect_fd_and_dialer_reject_closed_fd_without_aborting() {
        const SENTINEL: &str = "THURM_FFI_CLOSED_FD_CHILD";
        if std::env::var_os(SENTINEL).as_deref() != Some(std::ffi::OsStr::new("1")) {
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::tailnet_connect_fd_and_dialer_reject_closed_fd_without_aborting",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = std::process::Command::new(exe)
                .args(["--exact", &test_name, "--nocapture"])
                .env(SENTINEL, "1")
                .output()
                .expect("run closed-fd subprocess test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "closed-fd subprocess test failed or did not run ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            return;
        }

        use std::ffi::CStr;
        use std::io::Write as _;
        use std::os::fd::IntoRawFd as _;

        struct ClosedDialState {
            drops: AtomicUsize,
            dials: AtomicUsize,
        }

        unsafe extern "C" fn closed_dial_fd(
            ctx: *mut c_void,
            _err_buf: *mut c_char,
            _err_cap: usize,
        ) -> c_int {
            let st = unsafe { &*(ctx as *const ClosedDialState) };
            st.dials.fetch_add(1, Ordering::SeqCst);
            let (ours, _theirs) = UnixStream::pair().unwrap();
            let raw = ours.into_raw_fd();
            unsafe { libc::close(raw) };
            raw
        }

        unsafe extern "C" fn closed_dial_drop(ctx: *mut c_void) {
            let st = unsafe { &*(ctx as *const ClosedDialState) };
            st.drops.fetch_add(1, Ordering::SeqCst);
        }

        // 1. Primary fd already closed before calling `thurm_tailnet_connect_fd_with_dialer`.
        let st = Arc::new(ClosedDialState {
            drops: AtomicUsize::new(0),
            dials: AtomicUsize::new(0),
        });
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let closed_primary = ours.into_raw_fd();
        unsafe { libc::close(closed_primary) };
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_tailnet_connect_fd_with_dialer(
                closed_primary,
                c"wss://node.ts.net/v1/connect".as_ptr(),
                Some(closed_dial_fd),
                Arc::as_ptr(&st) as *mut c_void,
                Some(closed_dial_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        let err_str = unsafe { CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned();
        unsafe { crate::thurm_string_free(err) };
        assert!(
            err_str.contains("invalid socket"),
            "unexpected error for closed primary fd: {err_str}"
        );
        assert_eq!(st.drops.load(Ordering::SeqCst), 1);

        // 2. Secondary fd returned by `dial_fd` already closed -> upload errors cleanly without aborting.
        let dir = std::env::temp_dir().join(format!("thurm-ffi-ebadf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("up.bin");
        std::fs::File::create(&src_path)
            .unwrap()
            .write_all(b"closed-fd-test")
            .unwrap();

        let uploaded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (primary_ours, primary_theirs) = UnixStream::pair().unwrap();
        let primary_bridge = spawn_ws_daemon_bridge(primary_theirs, uploaded, Vec::new());

        let mut err = std::ptr::null_mut();
        let client = unsafe {
            thurm_tailnet_connect_plain_fd_with_dialer(
                primary_ours.into_raw_fd(),
                c"ws://127.0.0.1/v1/connect".as_ptr(),
                Some(closed_dial_fd),
                Arc::as_ptr(&st) as *mut c_void,
                Some(closed_dial_drop),
                c"ios-test".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(
            err.is_null(),
            "{}",
            unsafe { CStr::from_ptr(err) }.to_string_lossy()
        );
        assert!(!client.is_null());

        struct UploadDone {
            tx: std::sync::mpsc::Sender<serde_json::Value>,
        }
        unsafe extern "C" fn on_done(ctx: *mut c_void, json: *const c_char) {
            let r = unsafe { &*(ctx as *const UploadDone) };
            let s = unsafe { CStr::from_ptr(json) }.to_str().unwrap();
            let v: serde_json::Value = serde_json::from_str(s).unwrap();
            if v.get("finished") == Some(&serde_json::Value::Bool(true)) {
                let _ = r.tx.send(v);
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let done_ctx = UploadDone { tx };
        let files_json =
            std::ffi::CString::new(serde_json::json!([{"path": src_path}]).to_string()).unwrap();
        let id = unsafe {
            crate::transfer::thurm_upload(
                client,
                1,
                files_json.as_ptr(),
                Some(on_done),
                (&done_ctx as *const UploadDone).cast_mut().cast(),
            )
        };
        assert_ne!(id, 0);
        let done = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let msg = done["error"].as_str().unwrap_or_default();
        assert!(
            msg.contains("invalid socket"),
            "expected invalid socket error from closed dial_fd, got {done}"
        );
        assert_eq!(st.dials.load(Ordering::SeqCst), 1);

        unsafe { crate::thurm_disconnect(client) };
        assert_eq!(st.drops.load(Ordering::SeqCst), 2);
        primary_bridge.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tailnet_connect_fd_and_dialer_reject_unallocated_and_nonsocket_fds() {
        const SENTINEL: &str = "THURM_FFI_PRIMARY_NONSOCKET_CHILD";
        if std::env::var_os(SENTINEL).as_deref() != Some(std::ffi::OsStr::new("1")) {
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::tailnet_connect_fd_and_dialer_reject_unallocated_and_nonsocket_fds",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = std::process::Command::new(exe)
                .args(["--exact", &test_name, "--nocapture"])
                .env(SENTINEL, "1")
                .output()
                .expect("run primary non-socket fd subprocess test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "primary non-socket fd subprocess test failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            return;
        }

        use std::ffi::CStr;
        use std::io::Read as _;
        use std::os::fd::{FromRawFd as _, IntoRawFd as _, OwnedFd};
        use std::os::unix::net::UnixDatagram;

        // 1. Unallocatable fd (`c_int::MAX`) is rejected without racing on the fd table.
        let drops_max = Arc::new(AtomicUsize::new(0));
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_tailnet_connect_fd_with_dialer(
                c_int::MAX,
                c"wss://node.ts.net/v1/connect".as_ptr(),
                Some(failing_dial_fd),
                Arc::as_ptr(&drops_max) as *mut c_void,
                Some(count_dial_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        let err_str = unsafe { CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned();
        unsafe { crate::thurm_string_free(err) };
        assert!(
            err_str.contains("invalid socket"),
            "unexpected error for c_int::MAX fd: {err_str}"
        );
        assert_eq!(drops_max.load(Ordering::SeqCst), 1);

        // 2. Live non-socket pipe fd is rejected AND closed by ownership takeover.
        let mut pipe_fds = [-1 as c_int; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        let mut pipe_read = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) });
        let pipe_write = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };
        let pipe_fd = pipe_write.into_raw_fd();

        let drops_pipe = Arc::new(AtomicUsize::new(0));
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_tailnet_connect_fd_with_dialer(
                pipe_fd,
                c"wss://node.ts.net/v1/connect".as_ptr(),
                Some(failing_dial_fd),
                Arc::as_ptr(&drops_pipe) as *mut c_void,
                Some(count_dial_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        let err_str = unsafe { CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned();
        unsafe { crate::thurm_string_free(err) };
        assert!(
            err_str.contains("invalid socket"),
            "unexpected error for pipe fd: {err_str}"
        );
        assert_eq!(drops_pipe.load(Ordering::SeqCst), 1);
        assert_eq!(unsafe { libc::fcntl(pipe_fd, libc::F_GETFD) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF),
            "non-socket pipe fd leaked instead of being closed"
        );
        let mut eof_buf = [0u8; 1];
        assert_eq!(pipe_read.read(&mut eof_buf).unwrap(), 0);
        drop(pipe_read);

        // 3. Live datagram socket (`SOCK_DGRAM`) is rejected with EPROTOTYPE AND closed.
        let (dgram_a, _dgram_b) = UnixDatagram::pair().unwrap();
        let dgram_fd = dgram_a.into_raw_fd();
        let drops_dgram = Arc::new(AtomicUsize::new(0));
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_tailnet_connect_fd_with_dialer(
                dgram_fd,
                c"wss://node.ts.net/v1/connect".as_ptr(),
                Some(failing_dial_fd),
                Arc::as_ptr(&drops_dgram) as *mut c_void,
                Some(count_dial_drop),
                c"ios".as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        let err_str = unsafe { CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned();
        unsafe { crate::thurm_string_free(err) };
        assert!(
            err_str.contains("invalid socket"),
            "unexpected error for datagram fd: {err_str}"
        );
        assert_eq!(drops_dgram.load(Ordering::SeqCst), 1);
        assert_eq!(unsafe { libc::fcntl(dgram_fd, libc::F_GETFD) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF),
            "datagram socket fd leaked instead of being closed"
        );
    }

    #[test]
    fn fd_dialer_closes_open_non_stream_fds_without_leaking() {
        const SENTINEL: &str = "THURM_FFI_DIALER_CLOSE_CHILD";
        if std::env::var_os(SENTINEL).as_deref() != Some(std::ffi::OsStr::new("1")) {
            let exe = std::env::current_exe().expect("current_exe");
            let test_name = format!(
                "{}::fd_dialer_closes_open_non_stream_fds_without_leaking",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = std::process::Command::new(exe)
                .args(["--exact", &test_name, "--nocapture"])
                .env(SENTINEL, "1")
                .output()
                .expect("run dialer non-stream fd subprocess test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "dialer non-stream fd subprocess test failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            return;
        }

        use std::io::Read as _;
        use std::os::fd::{FromRawFd as _, IntoRawFd as _, OwnedFd};
        use std::os::unix::net::UnixDatagram;
        use std::sync::atomic::AtomicI32;

        unsafe extern "C" fn return_fixed_fd(
            ctx: *mut c_void,
            _err_buf: *mut c_char,
            _err_cap: usize,
        ) -> c_int {
            let slot = unsafe { &*(ctx as *const AtomicI32) };
            slot.swap(-1, Ordering::SeqCst)
        }

        // 1. Live pipe fd (`ENOTSOCK`) is rejected AND closed by `FdDialer::dial`.
        let mut pipe_fds = [-1 as c_int; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        let mut pipe_read = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) });
        let pipe_write_fd = pipe_fds[1];
        let fd_slot = AtomicI32::new(pipe_write_fd);
        let dialer = FdDialer {
            guard: DialCtxGuard::new((&fd_slot as *const AtomicI32).cast_mut().cast(), None),
            dial_fd: return_fixed_fd,
        };
        let err = dialer.dial().unwrap_err().to_string();
        assert!(
            err.contains("tailnet dial returned invalid socket"),
            "unexpected pipe dial error: {err}"
        );
        assert_eq!(unsafe { libc::fcntl(pipe_write_fd, libc::F_GETFD) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
        let mut eof_buf = [0u8; 1];
        assert_eq!(pipe_read.read(&mut eof_buf).unwrap(), 0);
        drop(pipe_read);

        // 2. Live datagram socket (`EPROTOTYPE`) is rejected AND closed by `FdDialer::dial`.
        let (dgram_a, _dgram_b) = UnixDatagram::pair().unwrap();
        let dgram_fd = dgram_a.into_raw_fd();
        fd_slot.store(dgram_fd, Ordering::SeqCst);
        let err = dialer.dial().unwrap_err().to_string();
        assert!(
            err.contains("tailnet dial returned invalid socket"),
            "unexpected dgram dial error: {err}"
        );
        assert_eq!(unsafe { libc::fcntl(dgram_fd, libc::F_GETFD) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
    }

    #[test]
    fn mobile_keepalive_constants_and_sends_initial_ping() {
        use std::os::unix::net::UnixStream;
        use thurm_proto::{Envelope, Response, ServerMessage, codec};

        assert_eq!(MOBILE_KEEPALIVE_EVERY, std::time::Duration::from_secs(15));
        assert_eq!(
            MOBILE_KEEPALIVE_SILENT_LIMIT,
            std::time::Duration::from_secs(45)
        );

        let (c_stream, mut s_stream) = UnixStream::pair().unwrap();
        let (ping_tx, ping_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let hello: Envelope = codec::read_message(&mut s_stream).unwrap().unwrap();
            codec::write_message(
                &mut s_stream,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: String::new(),
                        capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.into()],
                    }),
                },
            )
            .unwrap();
            // Wait for keepalive's immediate initial Ping without responding.
            if let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s_stream) {
                let _ = ping_tx.send(env.request);
            }
            let mut buf = [0u8; 1];
            let _ = std::io::Read::read(&mut s_stream, &mut buf);
        });

        let client = ::thurm_client::Client::from_stream(
            c_stream,
            "mobile-test",
            false,
            APP_CAPABILITIES,
            |_| {},
            || {},
        )
        .unwrap();
        enable_mobile_keepalive(&client);
        let ping = ping_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("enable_mobile_keepalive must send initial Ping");
        assert!(matches!(ping, thurm_proto::Request::Ping));
        assert!(client.is_alive());
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn wg_inspect_config_validates_and_never_leaks_secrets() {
        let priv_key = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        let pub_key = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
        let psk = "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=";

        // Pre-populated `*err` pointer is reset cleanly on success.
        let mut dummy: c_char = 0;
        let mut err: *mut c_char = &mut dummy;

        // 1. wg-quick .conf document
        let conf = format!(
            "[Interface]\nPrivateKey = {priv_key}\nAddress = 10.0.10.2/24\nMTU = 1380\n\n\
             [Peer]\nPublicKey = {pub_key}\nPresharedKey = {psk}\nEndpoint = 203.0.113.5:51820\nAllowedIPs = 10.0.10.0/24\nPersistentKeepalive = 25\n"
        );
        let c_conf = std::ffi::CString::new(conf).unwrap();
        let res = unsafe { thurm_wg_inspect_config(c_conf.as_ptr(), &mut err) };
        assert!(err.is_null());
        assert!(!res.is_null());
        let json_str = unsafe { std::ffi::CStr::from_ptr(res) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::thurm_string_free(res) };

        assert!(!json_str.contains(priv_key), "private_key leaked!");
        assert!(!json_str.contains(psk), "preshared_key leaked!");
        let v: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(v["endpoint"], "203.0.113.5:51820");
        assert_eq!(v["server_public_key"], pub_key);
        assert_eq!(v["addresses"], serde_json::json!(["10.0.10.2/24"]));
        assert_eq!(v["allowed_ips"], serde_json::json!(["10.0.10.0/24"]));
        assert_eq!(v["mtu"], 1380);
        assert_eq!(v["persistent_keepalive_secs"], 25);
        assert_eq!(v["has_preshared_key"], true);

        // 2. JSON WireGuardSpec
        let spec_json = serde_json::json!({
            "profile": "unifi",
            "endpoint": "vpn.example.com:51820",
            "server_public_key": pub_key,
            "private_key": priv_key,
            "address": "10.0.10.3/24",
            "allowed_ips": ["10.0.10.0/24"]
        })
        .to_string();
        let c_spec = std::ffi::CString::new(spec_json).unwrap();
        let res2 = unsafe { thurm_wg_inspect_config(c_spec.as_ptr(), &mut err) };
        assert!(err.is_null());
        assert!(!res2.is_null());
        let json_str2 = unsafe { std::ffi::CStr::from_ptr(res2) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::thurm_string_free(res2) };
        assert!(!json_str2.contains(priv_key));
        let v2: serde_json::Value = serde_json::from_str(&json_str2).unwrap();
        assert_eq!(v2["mtu"], 1280);
        assert_eq!(v2["has_preshared_key"], false);

        // 3. Invalid config fails with structured error JSON and still never leaks keys.
        let bad_json = serde_json::json!({
            "endpoint": "not-an-endpoint",
            "server_public_key": pub_key,
            "private_key": priv_key,
            "address": "10.0.10.3/24"
        })
        .to_string();
        let c_bad = std::ffi::CString::new(bad_json).unwrap();
        let res3 = unsafe { thurm_wg_inspect_config(c_bad.as_ptr(), &mut err) };
        assert!(res3.is_null());
        assert!(!err.is_null());
        let err_str = unsafe { std::ffi::CStr::from_ptr(err) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::thurm_string_free(err) };
        assert!(!err_str.contains(priv_key));
        let ev: serde_json::Value = serde_json::from_str(&err_str).unwrap();
        assert_eq!(ev["kind"], "invalid_config");

        // 4. Oversized input rejected before JSON parsing.
        let huge = format!("{{\"endpoint\":\"{}\"}}", "x".repeat(thurm_wg::config::MAX_CONF_BYTES + 1));
        let c_huge = std::ffi::CString::new(huge).unwrap();
        let mut err4: *mut c_char = std::ptr::null_mut();
        let res4 = unsafe { thurm_wg_inspect_config(c_huge.as_ptr(), &mut err4) };
        assert!(res4.is_null());
        assert!(!err4.is_null());
        let err_str4 = unsafe { std::ffi::CStr::from_ptr(err4) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::thurm_string_free(err4) };
        assert!(err_str4.contains("maximum size"), "{err_str4}");
    }

    #[test]
    fn ssh_and_direct_fd_reject_combining_wireguard_and_fd() {
        let key = thurm_device_key {
            ctx: std::ptr::null_mut(),
            public_sec1: [4u8; 65].as_ptr(),
            public_len: 65,
            sign: Some(dummy_sign),
        };
        let target_ssh = serde_json::json!({
            "host": "10.0.10.5",
            "port": 22,
            "user": "me",
            "host_keys": ["SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"],
            "wireguard": {
                "profile": "home",
                "endpoint": "203.0.113.5:51820",
                "server_public_key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                "private_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
                "address": "10.0.10.2/24"
            }
        })
        .to_string();
        let c_ssh = std::ffi::CString::new(target_ssh).unwrap();
        let c_name = std::ffi::CString::new("ios-test").unwrap();
        let (a1, _b1) = std::os::unix::net::UnixStream::pair().unwrap();
        let raw_fd1 = std::os::fd::IntoRawFd::into_raw_fd(a1);
        let mut err: *mut c_char = std::ptr::null_mut();
        let client = unsafe {
            thurm_ssh_connect_fd(
                raw_fd1,
                c_ssh.as_ptr(),
                key,
                c_name.as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(client.is_null());
        assert!(!err.is_null());
        let err_s = unsafe { std::ffi::CStr::from_ptr(err) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::thurm_string_free(err) };
        assert!(err_s.contains("fd connection"), "{err_s}");

        let target_direct = serde_json::json!({
            "host": "10.0.10.5",
            "port": 22,
            "user": "me",
            "host_keys": ["SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"],
            "mode": "ssh",
            "wireguard": {
                "profile": "home",
                "endpoint": "203.0.113.5:51820",
                "server_public_key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                "private_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
                "address": "10.0.10.2/24"
            }
        })
        .to_string();
        let c_direct = std::ffi::CString::new(target_direct).unwrap();
        let (a2, _b2) = std::os::unix::net::UnixStream::pair().unwrap();
        let raw_fd2 = std::os::fd::IntoRawFd::into_raw_fd(a2);
        let mut err2: *mut c_char = std::ptr::null_mut();
        let client2 = unsafe {
            thurm_direct_connect_fd(
                raw_fd2,
                c_direct.as_ptr(),
                key,
                c_name.as_ptr(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err2,
            )
        };
        assert!(client2.is_null());
        assert!(!err2.is_null());
        let err_s2 = unsafe { std::ffi::CStr::from_ptr(err2) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::thurm_string_free(err2) };
        assert!(err_s2.contains("fd connection"), "{err_s2}");
    }

    #[test]
    fn mobile_capabilities_omit_cap_browser() {
        assert!(!APP_CAPABILITIES.contains(&thurm_proto::CAP_BROWSER));
        assert!(!REMOTE_CAPABILITIES.contains(&thurm_proto::CAP_BROWSER));
        assert!(!REMOTE_CAPABILITIES_NO_PORTS.contains(&thurm_proto::CAP_BROWSER));
        assert!(!APP_CAPABILITIES.contains(&thurm_proto::CAP_EXT_OPEN_APP));
        assert!(!REMOTE_CAPABILITIES.contains(&thurm_proto::CAP_EXT_OPEN_APP));
        assert!(!REMOTE_CAPABILITIES_NO_PORTS.contains(&thurm_proto::CAP_EXT_OPEN_APP));
    }

    #[test]
    fn mobile_capabilities_do_not_duplicate_protocol_discover_or_host_book_caps() {
        for cap in [
            thurm_proto::CAP_TAILNET_DISCOVER,
            thurm_proto::CAP_HOST_BOOK_SYNC,
        ] {
            assert!(thurm_proto::CAPABILITIES.contains(&cap));
            assert!(!APP_CAPABILITIES.contains(&cap));
            assert!(!REMOTE_CAPABILITIES.contains(&cap));
            assert!(!REMOTE_CAPABILITIES_NO_PORTS.contains(&cap));
        }
    }

    #[test]
    fn tailnet_probe_url_validation_and_fd_probe() {
        use std::ffi::{CStr, CString};
        use std::os::fd::IntoRawFd as _;

        // Valid wss:// URLs (allow_plain = false and true).
        for (raw, allow_plain, expected) in [
            (
                "wss://mac.tail1234.ts.net/v1/connect",
                false,
                "wss://mac.tail1234.ts.net/v1/connect",
            ),
            (
                "wss://mac.tail1234.ts.net:443/v1/connect",
                false,
                "wss://mac.tail1234.ts.net/v1/connect",
            ),
            (
                "wss://mac.tail1234.ts.net./v1/connect",
                true,
                "wss://mac.tail1234.ts.net/v1/connect",
            ),
            (
                "ws://100.64.0.10:7297/v1/connect",
                true,
                "ws://100.64.0.10:7297/v1/connect",
            ),
            (
                "ws://[fd7a:115c:a1e0::1]:7297/v1/connect",
                true,
                "ws://[fd7a:115c:a1e0::1]:7297/v1/connect",
            ),
            (
                "ws://mac.tail1234.ts.net:7297/v1/connect",
                true,
                "ws://mac.tail1234.ts.net:7297/v1/connect",
            ),
        ] {
            assert_eq!(
                validate_tailnet_probe_url(raw, allow_plain).unwrap(),
                expected,
                "{raw}"
            );
        }

        // Rejected SSRF / malformed URLs for both direct probe and fd probe.
        for bad in [
            "",
            "http://mac.tail1234.ts.net/v1/connect",
            "https://mac.tail1234.ts.net/v1/connect",
            "wss://user@mac.tail1234.ts.net/v1/connect",
            "wss://mac.tail1234.ts.net/v1/connect?token=secret",
            "wss://mac.tail1234.ts.net/v1/connect#frag",
            "wss://mac.tail1234.ts.net/other",
            "wss://mac.tail1234.ts.net/v1/connect/",
            "wss://mac.tail1234.ts.net:8443/v1/connect",
            "wss://100.64.0.10/v1/connect",
            "wss://127.0.0.1/v1/connect",
            "wss://2130706433/v1/connect",
            "wss://0x7f000001/v1/connect",
            "wss://0177.0.0.1/v1/connect",
            "wss://0177.0000.0000.0001/v1/connect",
            "wss://0x7f.0.0.1/v1/connect",
            "wss://127.1/v1/connect",
            "wss://0x7f.1/v1/connect",
            "wss://singlelabel/v1/connect",
            "wss://[::1]/v1/connect",
            "wss://localhost/v1/connect",
            "wss://sub.localhost/v1/connect",
            "wss://printer.local/v1/connect",
            "wss://mac.tail1234.ts.net\\@evil.example/v1/connect",
            "wss://mac\u{202E}.tail1234.ts.net/v1/connect",
        ] {
            assert!(
                validate_tailnet_probe_url(bad, false).is_err(),
                "probe must reject {bad:?}"
            );
            assert!(
                validate_tailnet_probe_url(bad, true).is_err(),
                "fd probe must reject {bad:?}"
            );
        }

        // Direct probe rejects ws:// even with valid tailnet IP + :7297; fd probe rejects non-tailnet IPs and wrong ports.
        assert!(validate_tailnet_probe_url("ws://100.64.0.10:7297/v1/connect", false).is_err());
        for bad_fd in [
            "ws://100.64.0.10/v1/connect",
            "ws://100.64.0.10:8080/v1/connect",
            "ws://127.0.0.1:7297/v1/connect",
            "ws://169.254.169.254:7297/v1/connect",
            "ws://192.168.1.1:7297/v1/connect",
            "ws://[::1]:7297/v1/connect",
            "ws://localhost:7297/v1/connect",
        ] {
            assert!(
                validate_tailnet_probe_url(bad_fd, true).is_err(),
                "fd probe must reject {bad_fd:?}"
            );
        }

        // Direct FFI rejection closes invalid-URL fd without leaking and returns JSON error/not_thurm.
        let (ours_bad, _theirs_bad) = UnixStream::pair().unwrap();
        let raw_bad = ours_bad.into_raw_fd();
        let bad_ptr = unsafe {
            thurm_tailnet_probe_fd(raw_bad, c"http://127.0.0.1:7297/v1/connect".as_ptr(), 0)
        };
        assert!(!bad_ptr.is_null());
        let bad_s = unsafe { CStr::from_ptr(bad_ptr) }.to_str().unwrap().to_owned();
        unsafe { crate::thurm_string_free(bad_ptr) };
        let bad_v: serde_json::Value = serde_json::from_str(&bad_s).unwrap();
        assert_eq!(bad_v["status"], "not_thurm", "{bad_v}");
        assert!(bad_v["error"].is_string(), "{bad_v}");
        assert!(
            validate_open_fd(raw_bad).is_err(),
            "thurm_tailnet_probe_fd must close rejected fd"
        );

        let direct_bad_ptr =
            unsafe { thurm_tailnet_probe(c"wss://127.0.0.1/v1/connect".as_ptr(), 0) };
        let direct_bad_s = unsafe { CStr::from_ptr(direct_bad_ptr) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { crate::thurm_string_free(direct_bad_ptr) };
        let direct_bad_v: serde_json::Value = serde_json::from_str(&direct_bad_s).unwrap();
        assert_eq!(direct_bad_v["status"], "not_thurm", "{direct_bad_v}");
        assert!(direct_bad_v["error"].is_string(), "{direct_bad_v}");

        // End-to-end ws:// probe over pre-dialed FD returns ready + protocol + build.
        let (ours, theirs) = UnixStream::pair().unwrap();
        let uploaded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let bridge = spawn_ws_daemon_bridge(theirs, uploaded, Vec::new());
        let url_c = CString::new("ws://100.64.0.10:7297/v1/connect").unwrap();
        let ok_ptr = unsafe { thurm_tailnet_probe_fd(ours.into_raw_fd(), url_c.as_ptr(), 1500) };
        assert!(!ok_ptr.is_null());
        let ok_s = unsafe { CStr::from_ptr(ok_ptr) }.to_str().unwrap().to_owned();
        unsafe { crate::thurm_string_free(ok_ptr) };
        let ok_v: serde_json::Value = serde_json::from_str(&ok_s).unwrap();
        assert_eq!(ok_v["status"], "ready", "{ok_v}");
        assert_eq!(ok_v["protocol"], thurm_proto::PROTOCOL_VERSION, "{ok_v}");
        assert_eq!(ok_v["url"], "ws://100.64.0.10:7297/v1/connect", "{ok_v}");
        let _ = bridge.join();
    }

    #[test]
    fn iroh_connect_validation_and_end_to_end_with_secondary_stream_opener() {
        use std::ffi::{CStr, CString};
        use std::io::{Read as _, Write as _};
        use thurm_proto::{Envelope, PROTOCOL_VERSION, Request, Response, ServerMessage, codec};

        let _guard = crate::iroh::test_serial_lock().lock();
        crate::iroh::reset_for_test();

        // 1. Fails cleanly when not initialized.
        let valid_id = "11".repeat(32);
        let uninit_target =
            CString::new(serde_json::json!({ "endpoint_id": valid_id }).to_string()).unwrap();
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_iroh_connect(
                uninit_target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                std::ptr::null(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        let err_s = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
        unsafe { crate::thurm_string_free(err) };
        assert!(err_s.contains("not initialized"), "{err_s}");

        // 2. Start an offline loopback IrohServerHandle and offline FFI IrohClient.
        let client_sk = thurm_iroh::generate_secret_key();
        let client_peer = crate::iroh::init_offline_for_test(client_sk).expect("init client");

        let server_sk = thurm_iroh::generate_secret_key();
        let (server, accept_stream) = thurm_iroh::IrohServerHandle::start(
            thurm_iroh::IrohServerConfig {
                secret_key: server_sk,
                relay_url: None,
                discovery: false,
                disable_relay: true,
                initial_peers: vec![thurm_iroh::PeerMeta {
                    id: client_peer,
                    name: Some("iPhone".into()),
                    source: thurm_iroh::PeerSource::Paired,
                }],
            },
        )
        .expect("start iroh server");
        let server_addr = server.addr();
        let server_id = server.endpoint_id().to_string();
        let direct_addrs: Vec<std::net::SocketAddr> = server_addr.ip_addrs().copied().collect();
        assert!(!direct_addrs.is_empty(), "server must expose loopback addr");

        // 3. Rejects invalid relay URL and pre-cancelled token.
        let bad_relay = CString::new(
            serde_json::json!({
                "endpoint_id": server_id,
                "relay_url": "http://insecure.example.com"
            })
            .to_string(),
        )
        .unwrap();
        err = std::ptr::null_mut();
        let c = unsafe {
            thurm_iroh_connect(
                bad_relay.as_ptr(),
                c"Thurm iOS".as_ptr(),
                std::ptr::null(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        unsafe { crate::thurm_string_free(err) };

        let cancel = thurm_cancel_token_new();
        unsafe { thurm_cancel_token_cancel(cancel) };
        let good_target = CString::new(
            serde_json::json!({
                "endpoint_id": server_id,
                "timeout_ms": 5000,
                "direct_addrs": direct_addrs,
            })
            .to_string(),
        )
        .unwrap();
        err = std::ptr::null_mut();
        let c = unsafe {
            thurm_iroh_connect(
                good_target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                cancel,
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        let cancel_msg = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
        unsafe {
            crate::thurm_string_free(err);
            thurm_cancel_token_free(cancel);
        }
        assert!(cancel_msg.contains("cancelled"), "{cancel_msg}");

        // 4. Serve primary daemon stream (Hello + any Ping requests) and secondary echo stream.
        let server_thread = std::thread::spawn(move || {
            let mut primary = accept_stream.accept().expect("accept primary");
            assert_eq!(primary.peer_id(), client_peer);
            let primary_thread = std::thread::spawn(move || {
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut primary) {
                    let resp = match env.request {
                        Request::Hello { .. } => Response::Hello {
                            version: PROTOCOL_VERSION,
                            daemon_pid: std::process::id(),
                            restored: false,
                            build: "test-iroh".into(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|s| (*s).to_owned())
                                .collect(),
                        },
                        Request::Ping => Response::Ok,
                        other => panic!("unexpected request on primary stream: {other:?}"),
                    };
                    if codec::write_message(
                        &mut primary,
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(resp),
                        },
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            });

            // Secondary stream opened via IrohStreamOpener.
            let mut secondary = accept_stream.accept().expect("accept secondary");
            let mut buf = [0u8; 5];
            secondary.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"hello");
            secondary.write_all(b"world").unwrap();
            secondary.flush().unwrap();
            drop(secondary);

            primary_thread.join().expect("primary thread finished");
        });

        let fresh_cancel = thurm_cancel_token_new();
        err = std::ptr::null_mut();
        let client = unsafe {
            thurm_iroh_connect(
                good_target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                fresh_cancel,
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        unsafe { thurm_cancel_token_free(fresh_cancel) };
        if !err.is_null() {
            let msg = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
            unsafe { crate::thurm_string_free(err) };
            panic!("thurm_iroh_connect failed: {msg}");
        }
        assert!(!client.is_null());

        // Ping over the connected FFI client.
        let reply_ptr = unsafe { crate::thurm_request_timeout(client, c"\"Ping\"".as_ptr(), 5000) };
        assert!(!reply_ptr.is_null());
        let reply = unsafe { CStr::from_ptr(reply_ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe { crate::thurm_string_free(reply_ptr) };
        assert_eq!(reply, "\"Ok\"");

        // Verify IrohStreamOpener is attached and opens a working secondary QUIC stream.
        let opener = unsafe { (*client).opener.clone() }.expect("IrohStreamOpener attached");
        let mut sec = opener
            .open_raw(Duration::from_secs(5))
            .expect("open secondary stream");
        sec.write_all(b"hello").unwrap();
        sec.flush().unwrap();
        let mut resp = [0u8; 5];
        sec.read_exact(&mut resp).unwrap();
        assert_eq!(&resp, b"world");
        drop(sec);

        unsafe { crate::thurm_disconnect(client) };
        server_thread.join().expect("server thread finished");
        server.shutdown();
        crate::iroh::reset_for_test();
    }

    #[test]
    fn iroh_connect_remaining_hello_budget_fails_closed_when_expired() {
        let now = std::time::Instant::now();
        assert_eq!(remaining_hello_budget(now, now), None);
        assert_eq!(
            remaining_hello_budget(now - Duration::from_millis(1), now),
            None
        );
        assert_eq!(
            remaining_hello_budget(now + Duration::from_millis(250), now),
            Some(Duration::from_millis(250))
        );
    }

    #[test]
    fn iroh_connect_honors_cancellation_while_waiting_for_hello() {
        use std::ffi::{CStr, CString};
        use thurm_proto::{Envelope, Request, codec};

        let _guard = crate::iroh::test_serial_lock().lock();
        crate::iroh::reset_for_test();

        let client_sk = thurm_iroh::generate_secret_key();
        let client_peer = crate::iroh::init_offline_for_test(client_sk).expect("init client");

        let server_sk = thurm_iroh::generate_secret_key();
        let (server, accept_stream) = thurm_iroh::IrohServerHandle::start(
            thurm_iroh::IrohServerConfig {
                secret_key: server_sk,
                relay_url: None,
                discovery: false,
                disable_relay: true,
                initial_peers: vec![thurm_iroh::PeerMeta {
                    id: client_peer,
                    name: Some("iPhone".into()),
                    source: thurm_iroh::PeerSource::Paired,
                }],
            },
        )
        .expect("start iroh server");
        let server_id = server.endpoint_id().to_string();
        let direct_addrs: Vec<std::net::SocketAddr> = server.addr().ip_addrs().copied().collect();

        let (hello_seen_tx, hello_seen_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let server_thread = std::thread::spawn(move || {
            let mut primary = accept_stream.accept().expect("accept primary");
            let env = codec::read_message::<_, Envelope>(&mut primary)
                .expect("read hello")
                .expect("hello envelope");
            assert!(matches!(env.request, Request::Hello { .. }));
            let _ = hello_seen_tx.send(());
            // Hold stream open without replying until the test finishes.
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });

        let target = CString::new(
            serde_json::json!({
                "endpoint_id": server_id,
                "timeout_ms": 10000,
                "direct_addrs": direct_addrs,
            })
            .to_string(),
        )
        .unwrap();
        let cancel = thurm_cancel_token_new();
        let cancel_addr = cancel as usize;
        let canceller = std::thread::spawn(move || {
            hello_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("fake daemon should receive Hello");
            unsafe { thurm_cancel_token_cancel(cancel_addr as *mut thurm_cancel_token) };
        });

        let started = std::time::Instant::now();
        let mut err = std::ptr::null_mut();
        let client = unsafe {
            thurm_iroh_connect(
                target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                cancel,
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        let elapsed = started.elapsed();

        canceller.join().expect("canceller joined");
        let _ = release_tx.send(());
        server_thread.join().expect("server thread joined");
        assert!(client.is_null(), "cancelled connect must return null client");
        assert!(!err.is_null(), "cancelled connect must populate err");
        let err_s = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
        unsafe {
            crate::thurm_string_free(err);
            thurm_cancel_token_free(cancel);
        }
        assert!(err_s.contains("cancelled"), "expected cancelled, got: {err_s}");
        assert!(
            elapsed < Duration::from_secs(3),
            "cancellation during Hello took too long: {elapsed:?}"
        );

        server.shutdown();
        crate::iroh::reset_for_test();
    }

    #[test]
    fn iroh_connect_evicts_stalled_pooled_connection_and_retries_fresh() {
        use std::ffi::{CStr, CString};
        use thurm_proto::{Envelope, PROTOCOL_VERSION, Request, Response, ServerMessage, codec};

        let _guard = crate::iroh::test_serial_lock().lock();
        crate::iroh::reset_for_test();

        let client_sk = thurm_iroh::generate_secret_key();
        let client_peer = crate::iroh::init_offline_for_test(client_sk).expect("init client");

        let server_sk = thurm_iroh::generate_secret_key();
        let (server, accept_stream) = thurm_iroh::IrohServerHandle::start(
            thurm_iroh::IrohServerConfig {
                secret_key: server_sk,
                relay_url: None,
                discovery: false,
                disable_relay: true,
                initial_peers: vec![thurm_iroh::PeerMeta {
                    id: client_peer,
                    name: Some("iPhone".into()),
                    source: thurm_iroh::PeerSource::Paired,
                }],
            },
        )
        .expect("start iroh server");
        let server_id = server.endpoint_id().to_string();
        let direct_addrs: Vec<std::net::SocketAddr> = server.addr().ip_addrs().copied().collect();

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let server_thread = std::thread::spawn(move || {
            let serve_hello = |stream: &mut thurm_iroh::IrohStream| {
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut *stream) {
                    let resp = match env.request {
                        Request::Hello { .. } => Response::Hello {
                            version: PROTOCOL_VERSION,
                            daemon_pid: std::process::id(),
                            restored: false,
                            build: "test-iroh".into(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|s| (*s).to_owned())
                                .collect(),
                        },
                        Request::Ping => Response::Ok,
                        other => panic!("unexpected request: {other:?}"),
                    };
                    if codec::write_message(
                        &mut *stream,
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(resp),
                        },
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            };

            // 1. Initial connection succeeds and populates IrohClient's pool.
            let mut s1 = accept_stream.accept().expect("accept initial stream");
            let first_conn_id = s1.connection_id().expect("in-process connection id");
            serve_hello(&mut s1);
            drop(s1);

            // 2. Next stream on the SAME pooled QUIC connection emits an observable event then
            // stalls Hello (simulates zombie pool + ensures abandoned events are never delivered).
            let mut s2 = accept_stream
                .accept_timeout(Duration::from_secs(5))
                .expect("accept reused pooled stream");
            assert_eq!(s2.connection_id(), Some(first_conn_id));
            let stalled_env = codec::read_message::<_, Envelope>(&mut s2)
                .expect("read stalled hello")
                .expect("stalled hello envelope");
            assert!(matches!(stalled_env.request, Request::Hello { .. }));
            let _ = codec::write_message(
                &mut s2,
                &ServerMessage::Event(thurm_proto::Event::Bell { pane: 999 }),
            );

            // 3. After detaching the zombie connection, client must dial a fresh QUIC connection.
            // Emit ordered Bell markers before and after the Hello response to verify held-event
            // replay ordering without live events overtaking buffered events.
            if let Ok(mut s3) = accept_stream.accept_timeout(Duration::from_secs(8)) {
                assert_ne!(
                    s3.connection_id(),
                    Some(first_conn_id),
                    "retry must open a fresh QUIC connection instead of reusing stalled conn"
                );
                // Verify `stream_abort.abort()` reset/closed the stalled stream promptly even
                // though `s2` kept its send half open (not merely timing out).
                let _ = s2.set_read_timeout(Some(Duration::from_secs(2)));
                let mut probe_buf = [0u8; 1];
                let s2_read = std::io::Read::read(&mut s2, &mut probe_buf);
                assert!(
                    matches!(s2_read, Ok(0))
                        || matches!(
                            &s2_read,
                            Err(e)
                                if e.kind() != std::io::ErrorKind::WouldBlock
                                    && e.kind() != std::io::ErrorKind::TimedOut
                        ),
                    "stalled stream s2 must observe client reset/EOF promptly: {s2_read:?}"
                );
                let env = codec::read_message::<_, Envelope>(&mut s3)
                    .expect("read retry hello")
                    .expect("retry hello envelope");
                assert!(matches!(env.request, Request::Hello { .. }));
                codec::write_message(
                    &mut s3,
                    &ServerMessage::Event(thurm_proto::Event::Bell { pane: 101 }),
                )
                .expect("write pre-hello marker");
                codec::write_message(
                    &mut s3,
                    &ServerMessage::Response {
                        id: env.id,
                        result: Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: std::process::id(),
                            restored: false,
                            build: "test-iroh".into(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|s| (*s).to_owned())
                                .collect(),
                        }),
                    },
                )
                .expect("write hello response");
                codec::write_message(
                    &mut s3,
                    &ServerMessage::Event(thurm_proto::Event::Bell { pane: 202 }),
                )
                .expect("write post-hello marker");
                serve_hello(&mut s3);
            }
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
            drop(s2);
        });

        let target = CString::new(
            serde_json::json!({
                "endpoint_id": server_id,
                "timeout_ms": 8000,
                "direct_addrs": direct_addrs,
            })
            .to_string(),
        )
        .unwrap();

        let mut err = std::ptr::null_mut();
        let c1 = unsafe {
            thurm_iroh_connect(
                target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                std::ptr::null(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(!c1.is_null(), "initial connect must succeed");
        unsafe { crate::thurm_disconnect(c1) };

        let started = std::time::Instant::now();
        let seen_events = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        unsafe extern "C" fn capture_events(ctx: *mut c_void, json: *const c_char) {
            let log = unsafe { &*(ctx as *const parking_lot::Mutex<Vec<String>>) };
            if !json.is_null() {
                let s = unsafe { CStr::from_ptr(json) }
                    .to_string_lossy()
                    .into_owned();
                log.lock().push(s);
            }
        }
        err = std::ptr::null_mut();
        let c2 = unsafe {
            thurm_iroh_connect(
                target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                std::ptr::null(),
                Some(capture_events),
                None,
                Arc::as_ptr(&seen_events) as *mut c_void,
                &mut err,
            )
        };
        let elapsed = started.elapsed();

        let mut pre_disconnect_events: Vec<String> = Vec::new();
        if !c2.is_null() {
            // Wait briefly for the post-Hello marker event (pane 202) to be delivered.
            let wait_until = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < wait_until {
                if seen_events.lock().iter().any(|e| e.contains("202")) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let reply_ptr = unsafe { crate::thurm_request_timeout(c2, c"\"Ping\"".as_ptr(), 3000) };
            assert!(!reply_ptr.is_null());
            let reply = unsafe { CStr::from_ptr(reply_ptr) }
                .to_string_lossy()
                .into_owned();
            // Snapshot delivered events before tearing down `c2` (whose own close may emit
            // `"Disconnected"`).
            pre_disconnect_events = seen_events.lock().clone();
            unsafe {
                crate::thurm_string_free(reply_ptr);
                crate::thurm_disconnect(c2);
            }
            assert_eq!(reply, "\"Ok\"");
        }
        let _ = done_tx.send(());
        server_thread.join().expect("server thread joined");

        if !err.is_null() {
            let msg = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
            unsafe { crate::thurm_string_free(err) };
            server.shutdown();
            crate::iroh::reset_for_test();
            panic!("expected stale pooled connection to evict and reconnect fresh, got error: {msg} after {elapsed:?}");
        }
        assert!(!c2.is_null());
        assert!(
            elapsed < Duration::from_secs(7),
            "fresh retry should complete within 8s budget, took {elapsed:?}"
        );
        assert!(
            !pre_disconnect_events.iter().any(|e| e.contains("999")),
            "abandoned attempt events must never reach callback: {pre_disconnect_events:?}"
        );
        assert!(
            !pre_disconnect_events.iter().any(|e| e == "\"Disconnected\""),
            "abandoned attempt must not emit a spurious Disconnected event: {pre_disconnect_events:?}"
        );
        let idx_101 = pre_disconnect_events.iter().position(|e| e.contains("101"));
        let idx_202 = pre_disconnect_events.iter().position(|e| e.contains("202"));
        assert!(
            matches!((idx_101, idx_202), (Some(a), Some(b)) if a < b),
            "pre-Hello held marker (101) must be replayed strictly before live marker (202): {pre_disconnect_events:?}"
        );

        server.shutdown();
        crate::iroh::reset_for_test();
    }

    #[test]
    fn iroh_connect_hello_failure_detaches_without_closing_sibling_stream() {
        use std::ffi::{CStr, CString};
        use std::time::Duration;
        use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

        let _guard = crate::iroh::test_serial_lock().lock();
        crate::iroh::reset_for_test();

        let client_sk = thurm_iroh::generate_secret_key();
        let client_id = thurm_iroh::PeerId::from_inner(client_sk.public());
        let server_sk = thurm_iroh::generate_secret_key();
        let (server, accept_stream) = thurm_iroh::IrohServerHandle::start(
            thurm_iroh::IrohServerConfig {
                secret_key: server_sk,
                relay_url: None,
                discovery: false,
                initial_peers: vec![thurm_iroh::PeerMeta {
                    id: client_id,
                    name: Some("sibling-test".into()),
                    source: thurm_iroh::PeerSource::Paired,
                }],
                disable_relay: true,
            },
        )
        .expect("start loopback iroh server");
        let _ = crate::iroh::init_offline_for_test(client_sk).expect("init offline iroh client");

        let server_id = server.endpoint_id().to_string();
        let direct_addrs: Vec<String> = server
            .addr()
            .ip_addrs()
            .map(|a| a.to_string())
            .collect();

        let serve_loop = |mut stream: thurm_iroh::IrohStream| {
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
                let resp = match env.request {
                    Request::Hello { .. } => Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: std::process::id(),
                        restored: false,
                        build: "test-iroh".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|s| (*s).to_owned())
                            .collect(),
                    },
                    Request::Ping => Response::Ok,
                    other => panic!("unexpected request: {other:?}"),
                };
                if codec::write_message(
                    &mut stream,
                    &ServerMessage::Response {
                        id: env.id,
                        result: Ok(resp),
                    },
                )
                .is_err()
                {
                    break;
                }
            }
        };

        let server_thread = std::thread::spawn(move || {
            // 1. Accept first healthy session (s1) on conn 1 and serve it on a background thread.
            let s1 = accept_stream.accept().expect("accept s1");
            let conn1_id = s1.connection_id().expect("conn1 id");
            let t1 = std::thread::spawn(move || serve_loop(s1));

            // 2. Accept second stream (s2) on the SAME pooled conn 1 and immediately refuse/drop
            // it (simulating daemon MAX_ACTIVE_CLIENTS rejecting only the new stream).
            let s2 = accept_stream
                .accept_timeout(Duration::from_secs(5))
                .expect("accept refused s2");
            assert_eq!(s2.connection_id(), Some(conn1_id));
            drop(s2);

            // 3. Retry must dial a fresh QUIC connection (conn 2) and succeed while s1 stays open.
            let s3 = accept_stream
                .accept_timeout(Duration::from_secs(5))
                .expect("accept retry s3");
            assert_ne!(s3.connection_id(), Some(conn1_id));
            let t3 = std::thread::spawn(move || serve_loop(s3));

            t1.join().expect("s1 thread");
            t3.join().expect("s3 thread");
        });

        let target = CString::new(
            serde_json::json!({
                "endpoint_id": server_id,
                "timeout_ms": 8000,
                "direct_addrs": direct_addrs,
            })
            .to_string(),
        )
        .unwrap();

        let mut err = std::ptr::null_mut();
        let c1 = unsafe {
            thurm_iroh_connect(
                target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                std::ptr::null(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(!c1.is_null(), "c1 must connect");

        // Second connect hits stream-level refusal on conn 1, detaches conn 1 without closing it,
        // and succeeds on fresh conn 2.
        err = std::ptr::null_mut();
        let c2 = unsafe {
            thurm_iroh_connect(
                target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                std::ptr::null(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(!c2.is_null(), "c2 must succeed on retry");

        // Both c1 (existing sibling stream on conn 1) and c2 must still answer Ping.
        for (label, client) in [("c1", c1), ("c2", c2)] {
            let reply_ptr =
                unsafe { crate::thurm_request_timeout(client, c"\"Ping\"".as_ptr(), 3000) };
            assert!(!reply_ptr.is_null(), "{label} Ping must succeed");
            let reply = unsafe { CStr::from_ptr(reply_ptr) }
                .to_string_lossy()
                .into_owned();
            unsafe { crate::thurm_string_free(reply_ptr) };
            assert_eq!(reply, "\"Ok\"", "{label} expected Ok");
        }

        unsafe {
            crate::thurm_disconnect(c1);
            crate::thurm_disconnect(c2);
        }
        server_thread.join().expect("server thread");
        server.shutdown();
        crate::iroh::reset_for_test();
    }

    #[test]
    fn iroh_connect_aborts_when_pre_hello_event_backlog_overflows() {
        use std::ffi::{CStr, CString};
        use std::time::Duration;
        use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

        let _guard = crate::iroh::test_serial_lock().lock();
        crate::iroh::reset_for_test();

        let client_sk = thurm_iroh::generate_secret_key();
        let client_id = thurm_iroh::PeerId::from_inner(client_sk.public());
        let server_sk = thurm_iroh::generate_secret_key();
        let (server, accept_stream) = thurm_iroh::IrohServerHandle::start(
            thurm_iroh::IrohServerConfig {
                secret_key: server_sk,
                relay_url: None,
                discovery: false,
                initial_peers: vec![thurm_iroh::PeerMeta {
                    id: client_id,
                    name: Some("backlog-test".into()),
                    source: thurm_iroh::PeerSource::Paired,
                }],
                disable_relay: true,
            },
        )
        .expect("start loopback iroh server");
        let _ = crate::iroh::init_offline_for_test(client_sk).expect("init offline iroh client");

        let server_id = server.endpoint_id().to_string();
        let direct_addrs: Vec<String> = server
            .addr()
            .ip_addrs()
            .map(|a| a.to_string())
            .collect();

        let server_thread = std::thread::spawn(move || {
            // 1. Keep healthy sibling stream c1 open on conn 1.
            let mut s1 = accept_stream.accept().expect("accept s1");
            let t1 = std::thread::spawn(move || {
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s1) {
                    let resp = match env.request {
                        Request::Hello { .. } => Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: std::process::id(),
                            restored: false,
                            build: "test-iroh".into(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|s| (*s).to_owned())
                                .collect(),
                        },
                        Request::Ping => Response::Ok,
                        other => panic!("unexpected request: {other:?}"),
                    };
                    if codec::write_message(
                        &mut s1,
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(resp),
                        },
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            });

            // 2. Flood >256 events on stream 2 before ever answering Hello.
            let mut s2 = accept_stream
                .accept_timeout(Duration::from_secs(5))
                .expect("accept flooding s2");
            let env = codec::read_message::<_, Envelope>(&mut s2)
                .expect("read s2 hello")
                .expect("s2 hello envelope");
            assert!(matches!(env.request, Request::Hello { .. }));
            for i in 0..300u64 {
                if codec::write_message(
                    &mut s2,
                    &ServerMessage::Event(thurm_proto::Event::Bell { pane: i }),
                )
                .is_err()
                {
                    break;
                }
            }
            drop(s2);
            t1.join().expect("s1 thread");
        });

        let target = CString::new(
            serde_json::json!({
                "endpoint_id": server_id,
                "timeout_ms": 5000,
                "direct_addrs": direct_addrs,
            })
            .to_string(),
        )
        .unwrap();

        let mut err = std::ptr::null_mut();
        let c1 = unsafe {
            thurm_iroh_connect(
                target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                std::ptr::null(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(!c1.is_null(), "c1 must connect");

        // Second connect overflows pre-Hello event backlog -> aborts with distinct error without
        // disturbing c1.
        err = std::ptr::null_mut();
        let c2 = unsafe {
            thurm_iroh_connect(
                target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                std::ptr::null(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c2.is_null(), "flooded Hello must abort");
        assert!(!err.is_null());
        let msg = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(msg, "hello event backlog exceeded");

        // Existing sibling stream c1 stays healthy.
        let reply_ptr = unsafe { crate::thurm_request_timeout(c1, c"\"Ping\"".as_ptr(), 3000) };
        assert!(!reply_ptr.is_null());
        let reply = unsafe { CStr::from_ptr(reply_ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe {
            crate::thurm_string_free(reply_ptr);
            crate::thurm_disconnect(c1);
        }
        assert_eq!(reply, "\"Ok\"");

        server_thread.join().expect("server thread");
        server.shutdown();
        crate::iroh::reset_for_test();
    }

    #[test]
    fn iroh_connect_allows_large_post_hello_event_burst_without_overflow() {
        use std::ffi::{CStr, CString};
        use std::time::Duration;
        use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

        let _guard = crate::iroh::test_serial_lock().lock();
        crate::iroh::reset_for_test();

        let client_sk = thurm_iroh::generate_secret_key();
        let client_id = thurm_iroh::PeerId::from_inner(client_sk.public());
        let server_sk = thurm_iroh::generate_secret_key();
        let (server, accept_stream) = thurm_iroh::IrohServerHandle::start(
            thurm_iroh::IrohServerConfig {
                secret_key: server_sk,
                relay_url: None,
                discovery: false,
                initial_peers: vec![thurm_iroh::PeerMeta {
                    id: client_id,
                    name: Some("post-hello-burst".into()),
                    source: thurm_iroh::PeerSource::Paired,
                }],
                disable_relay: true,
            },
        )
        .expect("start loopback iroh server");
        let _ = crate::iroh::init_offline_for_test(client_sk).expect("init offline iroh client");

        let server_id = server.endpoint_id().to_string();
        let direct_addrs: Vec<String> = server
            .addr()
            .ip_addrs()
            .map(|a| a.to_string())
            .collect();

        const POST_HELLO_BURST: u64 = 300;
        let server_thread = std::thread::spawn(move || {
            let mut s = accept_stream.accept().expect("accept stream");
            let env = codec::read_message::<_, Envelope>(&mut s)
                .expect("read hello")
                .expect("hello envelope");
            assert!(matches!(env.request, Request::Hello { .. }));
            // Send 1 pre-Hello event, then Hello reply, then >256 post-Hello events immediately.
            codec::write_message(
                &mut s,
                &ServerMessage::Event(thurm_proto::Event::Bell { pane: 0 }),
            )
            .expect("write pre-hello bell");
            codec::write_message(
                &mut s,
                &ServerMessage::Response {
                    id: env.id,
                    result: Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: std::process::id(),
                        restored: false,
                        build: "test-iroh".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                },
            )
            .expect("write hello response");
            for i in 1..=POST_HELLO_BURST {
                codec::write_message(
                    &mut s,
                    &ServerMessage::Event(thurm_proto::Event::Bell { pane: i }),
                )
                .expect("write post-hello bell");
            }
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut s) {
                if matches!(env.request, Request::Ping) {
                    let _ = codec::write_message(
                        &mut s,
                        &ServerMessage::Response {
                            id: env.id,
                            result: Ok(Response::Ok),
                        },
                    );
                }
            }
        });

        let target = CString::new(
            serde_json::json!({
                "endpoint_id": server_id,
                "timeout_ms": 5000,
                "direct_addrs": direct_addrs,
            })
            .to_string(),
        )
        .unwrap();

        let seen = Arc::new(parking_lot::Mutex::new(Vec::<u64>::new()));
        unsafe extern "C" fn capture_bells(ctx: *mut c_void, json: *const c_char) {
            let log = unsafe { &*(ctx as *const parking_lot::Mutex<Vec<u64>>) };
            if !json.is_null() {
                let s = unsafe { CStr::from_ptr(json) }.to_string_lossy();
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&s)
                    && let Some(pane) = val.get("Bell").and_then(|b| b.get("pane")).and_then(|p| p.as_u64())
                {
                    log.lock().push(pane);
                }
            }
        }

        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_iroh_connect(
                target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                std::ptr::null(),
                Some(capture_bells),
                None,
                Arc::as_ptr(&seen) as *mut c_void,
                &mut err,
            )
        };
        assert!(!c.is_null(), "post-Hello burst must not trigger handshake overflow");
        assert!(err.is_null());

        let wait_until = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < wait_until {
            if seen.lock().len() == (POST_HELLO_BURST as usize + 1) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let expected: Vec<u64> = (0..=POST_HELLO_BURST).collect();
        assert_eq!(*seen.lock(), expected, "pre- and post-Hello events must arrive in exact order");

        let reply_ptr = unsafe { crate::thurm_request_timeout(c, c"\"Ping\"".as_ptr(), 3000) };
        assert!(!reply_ptr.is_null());
        let reply = unsafe { CStr::from_ptr(reply_ptr) }.to_string_lossy().into_owned();
        unsafe {
            crate::thurm_string_free(reply_ptr);
            crate::thurm_disconnect(c);
        }
        assert_eq!(reply, "\"Ok\"");

        server_thread.join().expect("server thread");
        server.shutdown();
        crate::iroh::reset_for_test();
    }

    #[test]
    fn iroh_connect_reports_endpoint_closed_when_client_was_shut_down() {
        use std::ffi::{CStr, CString};

        let _guard = crate::iroh::test_serial_lock().lock();
        crate::iroh::reset_for_test();

        let client_sk = thurm_iroh::generate_secret_key();
        let _ = crate::iroh::init_offline_for_test(client_sk).expect("init client");
        let client = crate::iroh::current_client().expect("initialized client");
        // Simulate the underlying endpoint closing while still in the global slot.
        client.shutdown();

        let target = CString::new(
            serde_json::json!({
                "endpoint_id": "11".repeat(32),
                "timeout_ms": 2000,
            })
            .to_string(),
        )
        .unwrap();
        let mut err = std::ptr::null_mut();
        let c = unsafe {
            thurm_iroh_connect(
                target.as_ptr(),
                c"Thurm iOS".as_ptr(),
                std::ptr::null(),
                None,
                None,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        assert!(c.is_null());
        assert!(!err.is_null());
        let msg = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
        unsafe { crate::thurm_string_free(err) };
        assert_eq!(msg, "iroh endpoint closed");

        crate::iroh::reset_for_test();
    }
}
