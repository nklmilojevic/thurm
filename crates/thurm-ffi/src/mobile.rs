//! The iOS app's connections: a paired host's daemon over an in-process ssh session
//! (`thurm-ssh`), with the device key held by the app (see `thurm_device_key`), or over
//! Tailscale where the daemon serves there (`thurm-tailnet-client`), and a host without Thurm,
//! served by a daemon in the app (`thurm-direct`).

use std::ffi::{c_char, c_int, c_void};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;

use crate::{
    Ctx, client_ref, into_c, new_connection, opt_str, thurm_client, thurm_event_cb, thurm_frame_cb,
};

/// What the app says in `Hello` besides the build's capabilities: a phone that pages between
/// panes (the iPad too, holding the panes it shows), and takes the time of each agent's last
/// report (`PaneActivity`; a daemon without it sends `PaneInfo`).
const APP_CAPABILITIES: &[&str] = &[
    thurm_proto::CAP_MOBILE,
    thurm_proto::CAP_PANE_PAGER,
    thurm_proto::CAP_AGENT_ACTIVITY,
    thurm_proto::CAP_PENDING_PROMPT,
    thurm_proto::CAP_MOBILE_CLIPBOARD,
];

/// [`APP_CAPABILITIES`] for a daemon across the network (the tailnet), which deflates its events
/// for the app. The in-app daemon of `thurm_direct_connect` is no such connection.
const REMOTE_CAPABILITIES: &[&str] = &[
    thurm_proto::CAP_MOBILE,
    thurm_proto::CAP_PANE_PAGER,
    thurm_proto::CAP_AGENT_ACTIVITY,
    thurm_proto::CAP_PENDING_PROMPT,
    thurm_proto::CAP_MOBILE_CLIPBOARD,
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
    pub on_check_url: thurm_auth_url_cb,
    pub cancel: *const thurm_cancel_token,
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
    on_check_url: thurm_auth_url_cb,
}

impl thurm_ssh::AuthCallback for FfiAuthCallback {
    fn on_check_url(&self, url: &str) {
        if let (Some(cb), Ok(c_url)) = (self.on_check_url, std::ffi::CString::new(url)) {
            unsafe { cb(self._guard.ctx.0, c_url.as_ptr()) };
        }
    }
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
    let key_guard = KeyCtxGuard::new(key.ctx, key_drop);
    let (_auth_guard, mut auth_opts) = build_auth_options(auth, false);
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
    let connected = new_connection(on_event, on_frame, ctx, |on_ev, on_disc| {
        let remote = match fd {
            Some(fd) => thurm_ssh::connect_fd_with_auth(fd, &target, auth_opts, &name, on_ev, on_disc),
            None => thurm_ssh::connect_with_auth(&target, auth_opts, &name, on_ev, on_disc),
        }
        .map_err(|e| map_ssh_connect_error(&e))?;
        let transport: Box<dyn std::any::Any + Send> = Box::new(remote.session);
        Ok((remote.client, Some(transport)))
    });
    match connected {
        Ok(c) => {
            unsafe { (*c).shared.set_retention_key(Some(ssh_key_host)) };
            c
        }
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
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
    let Some(url) = (unsafe { opt_str(url) }).map(str::to_owned) else {
        set_err(err, "no address".into());
        return std::ptr::null_mut();
    };
    let name = unsafe { opt_str(client_name) }
        .unwrap_or("Thurm iOS")
        .to_owned();
    let host_key = tailnet_host_key(&url);
    let connected = new_connection(on_event, on_frame, ctx, |on_ev, on_disc| {
        let remote =
            thurm_tailnet_client::connect(&url, &name, REMOTE_CAPABILITIES, on_ev, on_disc)
                .map_err(|e| e.to_string())?;
        let transport: Box<dyn std::any::Any + Send> = Box::new(remote.session);
        Ok((remote.client, Some(transport)))
    });
    match connected {
        Ok(c) => {
            unsafe { (*c).shared.set_retention_key(host_key) };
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
    let Some(url) = (unsafe { opt_str(url) }).map(str::to_owned) else {
        set_err(err, "no address".into());
        return std::ptr::null_mut();
    };
    let name = unsafe { opt_str(client_name) }
        .unwrap_or("Thurm iOS")
        .to_owned();
    let host_key = tailnet_host_key(&url);
    let connected = new_connection(on_event, on_frame, ctx, |on_ev, on_disc| {
        let remote =
            thurm_tailnet_client::connect_plain(&url, &name, REMOTE_CAPABILITIES, on_ev, on_disc)
                .map_err(|e| e.to_string())?;
        let transport: Box<dyn std::any::Any + Send> = Box::new(remote.session);
        Ok((remote.client, Some(transport)))
    });
    match connected {
        Ok(c) => {
            unsafe { (*c).shared.set_retention_key(host_key) };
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
    unsafe { tailnet_connect_fd(false, fd, url, client_name, on_event, on_frame, ctx, err) }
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
    unsafe { tailnet_connect_fd(true, fd, url, client_name, on_event, on_frame, ctx, err) }
}

/// The body of both fd connects: `plain` admits `ws://` (see `connect_tailnet_fd`).
#[allow(clippy::too_many_arguments)]
unsafe fn tailnet_connect_fd(
    plain: bool,
    fd: c_int,
    url: *const c_char,
    client_name: *const c_char,
    on_event: thurm_event_cb,
    on_frame: thurm_frame_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_client {
    let Some(fd) = take_open_fd(fd) else {
        set_err(err, "no socket".into());
        return std::ptr::null_mut();
    };
    let Some(url) = (unsafe { opt_str(url) }).map(str::to_owned) else {
        set_err(err, "no address".into());
        return std::ptr::null_mut();
    };
    let name = unsafe { opt_str(client_name) }
        .unwrap_or("Thurm iOS")
        .to_owned();
    let host_key = tailnet_host_key(&url);
    let connected = new_connection(on_event, on_frame, ctx, |on_ev, on_disc| {
        let remote = if plain {
            thurm_tailnet_client::connect_tailnet_fd(
                fd,
                &url,
                &name,
                REMOTE_CAPABILITIES,
                on_ev,
                on_disc,
            )
        } else {
            thurm_tailnet_client::connect_fd(fd, &url, &name, REMOTE_CAPABILITIES, on_ev, on_disc)
        }
        .map_err(|e| e.to_string())?;
        let transport: Box<dyn std::any::Any + Send> = Box::new(remote.session);
        Ok((remote.client, Some(transport)))
    });
    match connected {
        Ok(c) => {
            unsafe { (*c).shared.set_retention_key(host_key) };
            c
        }
        Err(e) => {
            set_err(err, e);
            std::ptr::null_mut()
        }
    }
}

fn map_direct_connect_error(e: &thurm_direct::DirectError) -> String {
    let (kind, fingerprint, url) = match e {
        thurm_direct::DirectError::UnknownHostKey(k) => ("unknown_host_key", Some(k), None),
        thurm_direct::DirectError::HostKeyChanged(k) => ("host_key_changed", Some(k), None),
        thurm_direct::DirectError::UnsupportedHostCertificate => {
            ("unsupported_host_key", None, None)
        }
        thurm_direct::DirectError::KeyRejected => ("key_rejected", None, None),
        thurm_direct::DirectError::AuthCancelled => ("auth_cancelled", None, None),
        thurm_direct::DirectError::AuthFailed(_) => ("auth_failed", None, None),
        thurm_direct::DirectError::Failed(_) => ("failed", None, None),
        thurm_direct::DirectError::TailscaleCheckRequired(u) => {
            ("tailscale_check_required", None, Some(u))
        }
    };
    let mut obj = serde_json::json!({
        "kind": kind,
        "message": e.to_string(),
        "fingerprint": fingerprint,
    });
    if let Some(u) = url {
        obj["url"] = serde_json::Value::String(u.clone());
    }
    obj.to_string()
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
    let key_guard = KeyCtxGuard::new(key.ctx, key_drop);
    let (_auth_guard, mut auth_opts) = build_auth_options(auth, false);
    let failed =
        |message: String| serde_json::json!({"kind": "failed", "message": message}).to_string();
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
    auth_opts.allow_tailscale_ssh |= target.allow_tailscale_ssh;
    if !auth_opts.skip_device_key {
        if key.sign.is_some() || !auth_opts.allow_tailscale_ssh {
            match unsafe { app_key(&key, key_guard) } {
                Ok(k) => auth_opts.device_key = Some(k),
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
            Some(fd) => thurm_direct::serve_fd_with_auth(fd, target, auth_opts),
            None => thurm_direct::serve_with_auth(target, auth_opts),
        }
        .map_err(|e| map_direct_connect_error(&e))?;
        let client = ::thurm_client::Client::from_stream(
            stream,
            &name,
            false,
            APP_CAPABILITIES,
            on_ev,
            on_disc,
        )
        .map_err(|e| failed(e.to_string()))?;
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

/// The network changed or the app came back to the foreground: a client of
/// `thurm_direct_connect` moves its mosh sessions to new sockets now, instead of after
/// seconds of silence. Does nothing for other clients.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_direct_wake(client: *mut thurm_client) {
    let Some(c) = (unsafe { client_ref(client) }) else {
        return;
    };
    if let Some(direct) = c
        ._transport
        .as_ref()
        .and_then(|t| t.downcast_ref::<thurm_direct::Direct>())
    {
        direct.wake();
    }
}

/// The device key as an `authorized_keys` line with `comment`, for pairing. Free the result.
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
    fn mobile_capability_lists_opt_into_mobile_clipboard() {
        for caps in [APP_CAPABILITIES, REMOTE_CAPABILITIES] {
            assert!(caps.contains(&thurm_proto::CAP_MOBILE));
            assert!(caps.contains(&thurm_proto::CAP_MOBILE_CLIPBOARD));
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
            on_check_url: None,
            cancel: std::ptr::null(),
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
}
