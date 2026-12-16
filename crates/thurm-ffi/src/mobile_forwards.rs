//! Mobile port forwarding FFI: attaches active mobile transport endpoints (`thurm-ssh` /
//! `thurm-tailnet-client`) to [`thurm_remote::forward::Forwards`] and exposes non-blocking open,
//! close, port-event, and query entry points for iOS. See `include/thurm.h`.

use std::ffi::{c_char, c_void};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use thurm_remote::forward::{self, ClientRegistryProvider, Endpoint, Forwards};
use thurm_remote::policy;

use crate::{
    BoundedPool, Ctx, client_ref, error_json, into_c, opt_str, thurm_client,
    thurm_remote_status_cb, thurm_response_cb,
};

#[derive(Clone, Copy)]
struct StatusCallback {
    cb: thurm_remote_status_cb,
    ctx: Ctx,
}

fn forwards_pool() -> &'static BoundedPool {
    static POOL: OnceLock<BoundedPool> = OnceLock::new();
    POOL.get_or_init(|| BoundedPool::new("thurm-forwards", 4, 64))
}

struct MobileForwards {
    forwards: Forwards,
    registry: Arc<ClientRegistryProvider>,
    cb: Arc<RwLock<Option<StatusCallback>>>,
}

impl MobileForwards {
    fn new(remembered: PathBuf) -> Arc<Self> {
        let registry = Arc::new(ClientRegistryProvider::new());
        let forwards = Forwards::with_provider(remembered, registry.clone());
        let cb: Arc<RwLock<Option<StatusCallback>>> = Arc::new(RwLock::new(None));
        let cb_ref = cb.clone();
        report_changes(&forwards, move |report| {
            let guard = cb_ref.read();
            if let Some(target) = *guard {
                emit(target.cb, target.ctx, report);
            }
        });
        Arc::new(Self {
            forwards,
            registry,
            cb,
        })
    }

    #[cfg(test)]
    fn new_with_temp_ttl(remembered: PathBuf, temp_ttl: std::time::Duration) -> Arc<Self> {
        let registry = Arc::new(ClientRegistryProvider::new());
        let forwards =
            Forwards::with_provider(remembered, registry.clone()).with_temp_ttl(temp_ttl);
        let cb: Arc<RwLock<Option<StatusCallback>>> = Arc::new(RwLock::new(None));
        let cb_ref = cb.clone();
        report_changes(&forwards, move |report| {
            let guard = cb_ref.read();
            if let Some(target) = *guard {
                emit(target.cb, target.ctx, report);
            }
        });
        Arc::new(Self {
            forwards,
            registry,
            cb,
        })
    }

    fn set_cb(&self, cb: thurm_remote_status_cb, ctx: *mut c_void) {
        let mut guard = self.cb.write();
        *guard = cb.map(|cb| StatusCallback {
            cb: Some(cb),
            ctx: Ctx(ctx),
        });
    }

    fn attach_client(&self, client: *mut thurm_client, host: *const c_char) {
        let Some(c) = (unsafe { client_ref(client) }) else {
            return;
        };
        let Some(host) = (unsafe { opt_str(host) }).filter(|s| !s.is_empty()) else {
            return;
        };
        let Some(opener) = c.opener.clone() else {
            return;
        };
        self.registry.attach(
            host,
            Endpoint {
                client: c.client.clone(),
                opener,
                epoch: c.shared.id,
            },
        );
        self.forwards.clear_moving(host);
    }

    fn host_disconnected(&self, host: *const c_char, connection_id: u64) {
        let Some(host) = (unsafe { opt_str(host) }).filter(|s| !s.is_empty()) else {
            return;
        };
        if self.registry.on_disconnect_epoch(host, connection_id) {
            self.forwards.host_disconnected(host);
            self.forwards.close_active_connections(host);
        }
    }

    fn host_moved(&self, host: *const c_char) {
        let Some(host) = (unsafe { opt_str(host) }).filter(|s| !s.is_empty()) else {
            return;
        };
        self.forwards.host_moved(host);
    }

    fn ports_changed(
        &self,
        host: *const c_char,
        pane: u64,
        ports_json: *const c_char,
        complete: bool,
    ) {
        let Some(host) = (unsafe { opt_str(host) }).filter(|s| !s.is_empty()) else {
            return;
        };
        let Some(raw) = (unsafe { opt_str(ports_json) }) else {
            return;
        };
        let ports: Vec<thurm_proto::PortEntryV2> = match serde_json::from_str(raw) {
            Ok(p) => p,
            Err(e) => {
                log::warn!("thurm_forwards_ports_changed: bad ports JSON: {e}");
                return;
            }
        };
        self.forwards.ports_changed(host, pane, ports, complete);
    }

    fn host_panes(&self, host: *const c_char, panes: *const u64, count: usize) {
        let Some(host) = (unsafe { opt_str(host) }).filter(|s| !s.is_empty()) else {
            return;
        };
        if count > 0 && panes.is_null() {
            return;
        }
        let slice = if count == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(panes, count) }
        };
        self.forwards.host_panes(host, slice);
    }

    #[allow(clippy::too_many_arguments)]
    fn open_async(
        self: &Arc<Self>,
        client: *mut thurm_client,
        host: *const c_char,
        port: u16,
        url: *const c_char,
        local_port: u16,
        cb: thurm_response_cb,
        ctx: *mut c_void,
    ) {
        let reply = move |ctx: Ctx, out: String| {
            if let Some(cb) = cb {
                unsafe { cb(ctx.0, into_c(out)) };
            }
        };
        let ctx = Ctx(ctx);
        let Some(c) = (unsafe { client_ref(client) }) else {
            return reply(ctx, error_json("not connected"));
        };
        let Some(host) = (unsafe { opt_str(host) })
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return reply(ctx, error_json("no host"));
        };
        let url = if url.is_null() {
            None
        } else {
            let Some(u) = (unsafe { opt_str(url) }) else {
                return reply(ctx, error_json("invalid url"));
            };
            (!u.is_empty()).then(|| u.to_owned())
        };
        let Some(opener) = c.opener.clone() else {
            return reply(ctx, error_json("this connection carries no port forwards"));
        };
        let target_port =
            match resolve_target_port(&host, (port > 0).then_some(port), url.as_deref()) {
                Ok(p) => p,
                Err(e) => return reply(ctx, error_json(e)),
            };
        let at = forward::loopback_of(url.as_deref());
        let client = c.client.clone();
        let epoch = c.shared.id;
        let since = self.forwards.epoch(&host);
        let preferred = (local_port > 0).then_some(local_port);
        let me = self.clone();
        if let Err(e) = forwards_pool().try_submit(move || {
            let res = (|| -> Result<Value, String> {
                if me.forwards.epoch(&host) != since {
                    return Err(format!(
                        "{host} was pointed elsewhere while the forward was opening; open it again"
                    ));
                }
                me.registry.attach_if_newer(
                    &host,
                    Endpoint {
                        client,
                        opener,
                        epoch,
                    },
                );
                me.forwards.clear_moving(&host);
                me.forwards.check_for(&host, at, false)?;
                let (fw, new) = me.forwards.open_at_since(
                    &host,
                    target_port,
                    preferred,
                    at,
                    url.as_deref(),
                    since,
                )?;
                let mut v = forward_json(&fw, url.as_deref());
                v["new"] = json!(new);
                Ok(v)
            })();
            let out = match res {
                Ok(v) => v.to_string(),
                Err(e) => error_json(e),
            };
            reply(ctx, out);
        }) {
            reply(ctx, error_json(e));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_temporary_async(
        self: &Arc<Self>,
        client: *mut thurm_client,
        host: *const c_char,
        port: u16,
        loopback: *const c_char,
        cb: thurm_response_cb,
        ctx: *mut c_void,
    ) {
        let reply = move |ctx: Ctx, out: String| {
            if let Some(cb) = cb {
                unsafe { cb(ctx.0, into_c(out)) };
            }
        };
        let ctx = Ctx(ctx);
        let Some(c) = (unsafe { client_ref(client) }) else {
            return reply(ctx, error_json("not connected"));
        };
        let Some(host) = (unsafe { opt_str(host) })
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return reply(ctx, error_json("no host"));
        };
        if port == 0 {
            return reply(ctx, error_json("port 0 is not a port to forward"));
        }
        let at = if loopback.is_null() {
            thurm_proto::stream::Loopback::Any
        } else {
            let Some(raw) = (unsafe { opt_str(loopback) }) else {
                return reply(ctx, error_json("invalid loopback target"));
            };
            match parse_loopback(raw) {
                Some(at) => at,
                None => return reply(ctx, error_json("invalid loopback target")),
            }
        };
        if c.opener.is_none() {
            return reply(ctx, error_json("this connection carries no port forwards"));
        }
        let epoch = c.shared.id;
        if !self.registry.get(&host).is_some_and(|e| e.epoch == epoch) {
            return reply(ctx, error_json("not connected"));
        }
        let since = self.forwards.epoch(&host);
        let me = self.clone();
        if let Err(e) = forwards_pool().try_submit(move || {
            let res = me.run_open_temporary(&host, epoch, since, port, at);
            let out = match res {
                Ok(v) => v.to_string(),
                Err(e) => error_json(e),
            };
            reply(ctx, out);
        }) {
            reply(ctx, error_json(e));
        }
    }

    fn run_open_temporary(
        &self,
        host: &str,
        epoch: u64,
        since: u64,
        port: u16,
        at: thurm_proto::stream::Loopback,
    ) -> Result<Value, String> {
        if self.forwards.epoch(host) != since {
            return Err(format!(
                "{host} was pointed elsewhere while the forward was opening; open it again"
            ));
        }
        if !self.registry.get(host).is_some_and(|e| e.epoch == epoch) {
            return Err("not connected".into());
        }
        self.forwards.check_for_epoch(host, at, true, Some(epoch))?;
        let (fw, new) = self.forwards.open_temporary_at_since_for_epoch(
            host,
            port,
            Some(port),
            at,
            None,
            since,
            Some(epoch),
        )?;
        let mut v = forward_json(&fw, None);
        v["new"] = json!(new);
        Ok(v)
    }

    fn close_async(self: &Arc<Self>, id: u64, cb: thurm_response_cb, ctx: *mut c_void) {
        let reply = move |ctx: Ctx, out: String| {
            if let Some(cb) = cb {
                unsafe { cb(ctx.0, into_c(out)) };
            }
        };
        let ctx = Ctx(ctx);
        let me = self.clone();
        if let Err(e) = forwards_pool().try_submit(move || {
            let out = match me.forwards.close(id) {
                Ok(fw) => forward_json(&fw, None).to_string(),
                Err(e) => error_json(e),
            };
            reply(ctx, out);
        }) {
            reply(ctx, error_json(e));
        }
    }

    fn list_json(&self) -> String {
        serde_json::to_string(&forward_list(&self.forwards)).unwrap_or_else(|_| "[]".into())
    }

    fn get_json(&self, id: u64) -> String {
        match self.forwards.get(id) {
            Some(fw) => forward_json(&fw, None).to_string(),
            None => error_json("that forward has closed"),
        }
    }

    fn known_ports_json(&self, host: *const c_char) -> String {
        let Some(host) = (unsafe { opt_str(host) }).filter(|s| !s.is_empty()) else {
            return error_json("invalid host");
        };
        serde_json::to_string(&self.forwards.known(host)).unwrap_or_else(|_| "[]".into())
    }
}

fn default_remembered_path() -> PathBuf {
    #[cfg(not(test))]
    {
        thurm_config::state_dir().join("forwards.json")
    }
    #[cfg(test)]
    {
        std::env::temp_dir()
            .join(format!("thurm-ffi-mobile-forwards-{}", std::process::id()))
            .join("forwards.json")
    }
}

fn state() -> &'static Arc<MobileForwards> {
    static STATE: OnceLock<Arc<MobileForwards>> = OnceLock::new();
    STATE.get_or_init(|| {
        forward::raise_open_file_limit();
        MobileForwards::new(default_remembered_path())
    })
}

fn resolve_target_port(host: &str, port: Option<u16>, url: Option<&str>) -> Result<u16, String> {
    let from_url = url
        .map(|u| {
            policy::LocalUrl::parse(u)
                .map(|l| l.port)
                .ok_or_else(|| format!("{u} is not a link to {host}'s localhost"))
        })
        .transpose()?;
    match (port, from_url) {
        (Some(p), Some(u)) if p != u => Err(format!(
            "port {p} and the link's port {u} differ; give one of them"
        )),
        (Some(p), _) | (None, Some(p)) => Ok(p),
        (None, None) => Err("a port or a URL to forward".into()),
    }
}

fn report_changes(f: &Forwards, out: impl Fn(&str) + Send + Sync + 'static) {
    let in_order = Arc::new(Mutex::new(()));
    let out = Arc::new(out);
    let (me, one, send) = (f.clone(), in_order.clone(), out.clone());
    f.on_change(move |change| {
        let _one_at_a_time = one.lock();
        let report = json!({ "forwards": forward_list(&me), "change": change_json(&change) });
        send(&report.to_string());
    });
    let me = f.clone();
    f.on_connections(move || {
        let _one_at_a_time = in_order.lock();
        let report = json!({ "forwards": forward_list(&me) });
        out(&report.to_string());
    });
}

fn change_json(change: &forward::Change) -> Value {
    match change {
        forward::Change::Opened { forward } => {
            json!({ "change": "opened", "forward": forward_json(forward, None) })
        }
        forward::Change::Linked { forward } => {
            json!({ "change": "linked", "forward": forward_json(forward, None) })
        }
        forward::Change::Closed { forward, why } => {
            json!({ "change": "closed", "why": why, "forward": forward_json(forward, None) })
        }
    }
}

fn forward_list(f: &Forwards) -> Vec<Value> {
    let connections = f.connections();
    f.list()
        .iter()
        .map(|fw| {
            let mut v = forward_json(fw, None);
            v["connections"] = connections.get(&fw.id).copied().unwrap_or(0).into();
            v
        })
        .collect()
}

fn forward_json(fw: &forward::Forward, url: Option<&str>) -> Value {
    let url = fw.local_url(url);
    json!({
        "id": fw.id,
        "host": fw.host,
        "remote_port": fw.remote_port,
        "local_port": fw.local,
        "url": url,
    })
}

fn emit(cb: thurm_remote_status_cb, ctx: Ctx, json: &str) {
    if let (Some(cb), Ok(s)) = (cb, std::ffi::CString::new(json)) {
        unsafe { cb(ctx.0, s.as_ptr()) };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forwards_set_cb(cb: thurm_remote_status_cb, ctx: *mut c_void) {
    state().set_cb(cb, ctx);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forwards_attach_client(
    client: *mut thurm_client,
    host: *const c_char,
) {
    state().attach_client(client, host);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forwards_host_disconnected(host: *const c_char, connection_id: u64) {
    state().host_disconnected(host, connection_id);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forwards_host_moved(host: *const c_char) {
    state().host_moved(host);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forwards_ports_changed(
    host: *const c_char,
    pane: u64,
    ports_json: *const c_char,
    complete: bool,
) {
    state().ports_changed(host, pane, ports_json, complete);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forwards_host_panes(
    host: *const c_char,
    panes: *const u64,
    count: usize,
) {
    state().host_panes(host, panes, count);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forward_open_async(
    client: *mut thurm_client,
    host: *const c_char,
    port: u16,
    url: *const c_char,
    local_port: u16,
    cb: thurm_response_cb,
    ctx: *mut c_void,
) {
    state().open_async(client, host, port, url, local_port, cb, ctx);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forward_open_temporary_async(
    client: *mut thurm_client,
    host: *const c_char,
    port: u16,
    loopback: *const c_char,
    cb: thurm_response_cb,
    ctx: *mut c_void,
) {
    state().open_temporary_async(client, host, port, loopback, cb, ctx);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forward_close_async(
    id: u64,
    cb: thurm_response_cb,
    ctx: *mut c_void,
) {
    state().close_async(id, cb, ctx);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forward_list() -> *mut c_char {
    into_c(state().list_json())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forward_get(id: u64) -> *mut c_char {
    into_c(state().get_json(id))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_forward_known_ports(host: *const c_char) -> *mut c_char {
    into_c(state().known_ports_json(host))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_local_url_port(url: *const c_char) -> i32 {
    let Some(url) = (unsafe { opt_str(url) }) else {
        return 0;
    };
    policy::LocalUrl::parse(url).map_or(0, |u| i32::from(u.port))
}

fn loopback_str(at: thurm_proto::stream::Loopback) -> &'static str {
    match at {
        thurm_proto::stream::Loopback::Any => "any",
        thurm_proto::stream::Loopback::V4 => "v4",
        thurm_proto::stream::Loopback::V6 => "v6",
    }
}

fn parse_loopback(raw: &str) -> Option<thurm_proto::stream::Loopback> {
    match raw {
        "" | "any" | "Any" => Some(thurm_proto::stream::Loopback::Any),
        "v4" | "V4" => Some(thurm_proto::stream::Loopback::V4),
        "v6" | "V6" => Some(thurm_proto::stream::Loopback::V6),
        _ => None,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_oauth_callback_target(url: *const c_char) -> *mut c_char {
    let Some(url) = (unsafe { opt_str(url) }) else {
        return std::ptr::null_mut();
    };
    let Some(ep) = policy::oauth_callback_endpoint(url) else {
        return std::ptr::null_mut();
    };
    into_c(
        json!({
            "port": ep.port,
            "loopback": loopback_str(ep.at),
            "host": ep.display_host(),
        })
        .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::thurm_client::stream::UnixSocketOpener;
    use std::ffi::{CStr, CString};
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use thurm_proto::{Envelope, Request, Response, ServerMessage, codec, stream as proto_stream};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(format!("/tmp/tmf-{name}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn spawn_echo_daemon(socket: &PathBuf, with_streams_cap: bool) -> Arc<AtomicBool> {
        let listener = UnixListener::bind(socket).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                let Ok(mut conn) = conn else { return };
                std::thread::spawn(move || {
                    while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                        match env.request {
                            Request::Hello { .. } => {
                                let caps = if with_streams_cap {
                                    thurm_proto::CAPABILITIES
                                        .iter()
                                        .map(|c| (*c).to_owned())
                                        .collect()
                                } else {
                                    vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()]
                                };
                                let msg = ServerMessage::Response {
                                    id: env.id,
                                    result: Ok(Response::Hello {
                                        version: thurm_proto::PROTOCOL_VERSION,
                                        daemon_pid: 1,
                                        restored: false,
                                        build: "test".into(),
                                        capabilities: caps,
                                    }),
                                };
                                if codec::write_message(&mut conn, &msg).is_err() {
                                    return;
                                }
                            }
                            Request::DialBegin { port } | Request::DialAt { port, .. } => {
                                let msg = ServerMessage::Response {
                                    id: env.id,
                                    result: Ok(Response::Ticket {
                                        ticket: format!("t-{port}"),
                                        expires_ms: 60_000,
                                    }),
                                };
                                if codec::write_message(&mut conn, &msg).is_err() {
                                    return;
                                }
                            }
                            Request::StreamOpen { .. } => {
                                let msg = ServerMessage::Response {
                                    id: env.id,
                                    result: Ok(Response::Ok),
                                };
                                if codec::write_message(&mut conn, &msg).is_err() {
                                    return;
                                }
                                while let Ok(Some(frame)) = proto_stream::read_frame(&mut conn) {
                                    if proto_stream::write_frame(&mut conn, &frame).is_err() {
                                        return;
                                    }
                                    if matches!(frame, proto_stream::StreamFrame::Close(_)) {
                                        return;
                                    }
                                }
                                return;
                            }
                            _ => {
                                let msg = ServerMessage::Response {
                                    id: env.id,
                                    result: Ok(Response::Ok),
                                };
                                if codec::write_message(&mut conn, &msg).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        stop
    }

    fn make_client(socket: Option<&PathBuf>, with_streams_cap: bool) -> *mut thurm_client {
        if let Some(sock) = socket {
            let sock_connect = sock.clone();
            let sock_opener = sock.clone();
            let c = crate::new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
                let cli = ::thurm_client::Client::connect(
                    ::thurm_client::ConnectOptions {
                        socket: sock_connect,
                        spawn_daemon: None,
                        client_name: "mobile-test",
                        ui: false,
                    },
                    on_ev,
                    on_disc,
                )
                .map_err(|e| e.to_string())?;
                Ok((cli, None))
            })
            .unwrap();
            unsafe {
                (*c).opener = Some(Arc::new(UnixSocketOpener(sock_opener)));
            }
            c
        } else {
            let (ours, mut peer) = UnixStream::pair().unwrap();
            let caps: Vec<String> = if with_streams_cap {
                thurm_proto::CAPABILITIES
                    .iter()
                    .map(|c| (*c).to_owned())
                    .collect()
            } else {
                vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()]
            };
            std::thread::spawn(move || {
                while let Ok(Some(frame)) = codec::read_frame(&mut peer) {
                    let env: Envelope = codec::decode(&frame).unwrap();
                    let result = match env.request {
                        Request::Hello { .. } => Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: 1,
                            restored: false,
                            build: "test".into(),
                            capabilities: caps.clone(),
                        }),
                        _ => Ok(Response::Ok),
                    };
                    let msg = ServerMessage::Response { id: env.id, result };
                    if peer.write_all(&codec::encode(&msg).unwrap()).is_err() {
                        break;
                    }
                }
            });
            crate::new_connection(None, None, std::ptr::null_mut(), |on_ev, on_disc| {
                let cli = ::thurm_client::Client::from_stream(
                    ours,
                    "mobile-direct",
                    false,
                    &[],
                    on_ev,
                    on_disc,
                )
                .map_err(|e| e.to_string())?;
                Ok((cli, None))
            })
            .unwrap()
        }
    }

    unsafe extern "C" fn capture_response(ctx: *mut c_void, json: *mut c_char) {
        let tx = unsafe { Box::from_raw(ctx as *mut std::sync::mpsc::Sender<String>) };
        let s = unsafe { CStr::from_ptr(json) }
            .to_string_lossy()
            .into_owned();
        unsafe { crate::thurm_string_free(json) };
        let _ = tx.send(s);
    }

    fn call_open(
        mf: &Arc<MobileForwards>,
        client: *mut thurm_client,
        host: *const c_char,
        port: u16,
        url: *const c_char,
        local_port: u16,
    ) -> Value {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        mf.open_async(
            client,
            host,
            port,
            url,
            local_port,
            Some(capture_response),
            Box::into_raw(Box::new(tx)).cast(),
        );
        let raw = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn call_close(mf: &Arc<MobileForwards>, id: u64) -> Value {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        mf.close_async(
            id,
            Some(capture_response),
            Box::into_raw(Box::new(tx)).cast(),
        );
        let raw = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    #[test]
    fn local_url_port_parses_loopback_http_and_rejects_others() {
        unsafe {
            assert_eq!(thurm_local_url_port(std::ptr::null()), 0);
            assert_eq!(thurm_local_url_port(c"".as_ptr()), 0);
            assert_eq!(
                thurm_local_url_port(c"https://example.com:8443/".as_ptr()),
                0
            );
            assert_eq!(thurm_local_url_port(c"ftp://localhost:21/".as_ptr()), 0);
            assert_eq!(thurm_local_url_port(c"http://localhost/".as_ptr()), 80);
            assert_eq!(thurm_local_url_port(c"https://localhost/app".as_ptr()), 443);
            assert_eq!(
                thurm_local_url_port(c"http://127.0.0.1:5173/".as_ptr()),
                5173
            );
            assert_eq!(thurm_local_url_port(c"http://[::1]:3000/x".as_ptr()), 3000);
            assert_eq!(thurm_local_url_port(c"http://0.0.0.0:8080".as_ptr()), 8080);
            assert_eq!(
                thurm_local_url_port(c"http://app.localhost:9000".as_ptr()),
                9000
            );

            let bad_utf8 = [0xffu8, 0x00];
            assert_eq!(thurm_local_url_port(bad_utf8.as_ptr().cast()), 0);
        }
    }

    #[test]
    fn open_async_rejects_null_invalid_utf8_and_openerless_clients_without_leaks() {
        let dir = TempDir::new("invalid");
        let mf = MobileForwards::new(dir.0.join("forwards.json"));

        // Null client -> error JSON synchronously.
        let v = call_open(
            &mf,
            std::ptr::null_mut(),
            c"mac".as_ptr(),
            5173,
            std::ptr::null(),
            0,
        );
        assert!(
            v["error"].as_str().unwrap().contains("not connected"),
            "{v}"
        );

        // Opener-less client (e.g. direct) -> attach is a no-op and open_async fails cleanly.
        let direct = make_client(None, true);
        mf.attach_client(direct, c"direct-host".as_ptr());
        assert!(mf.registry.get("direct-host").is_none());

        let v = call_open(
            &mf,
            direct,
            c"direct-host".as_ptr(),
            5173,
            std::ptr::null(),
            0,
        );
        assert!(
            v["error"].as_str().unwrap().contains("no port forwards"),
            "{v}"
        );

        // Null host / invalid UTF-8 host / invalid UTF-8 url.
        let sock = dir.0.join("d.sock");
        let stop = spawn_echo_daemon(&sock, true);
        let client = make_client(Some(&sock), true);

        let v = call_open(&mf, client, std::ptr::null(), 5173, std::ptr::null(), 0);
        assert!(v["error"].as_str().is_some(), "{v}");

        let bad_utf8 = [0xffu8, 0x00];
        let v = call_open(
            &mf,
            client,
            bad_utf8.as_ptr().cast(),
            5173,
            std::ptr::null(),
            0,
        );
        assert!(v["error"].as_str().is_some(), "{v}");

        let v = call_open(
            &mf,
            client,
            c"mac".as_ptr(),
            5173,
            bad_utf8.as_ptr().cast(),
            0,
        );
        assert!(v["error"].as_str().unwrap().contains("invalid url"), "{v}");

        // Invalid null/bad-utf8 calls to attach/disconnect/moved/ports/panes/known_ports do not panic.
        mf.attach_client(std::ptr::null_mut(), c"mac".as_ptr());
        mf.attach_client(client, std::ptr::null());
        mf.attach_client(client, bad_utf8.as_ptr().cast());
        mf.host_disconnected(std::ptr::null(), 1);
        mf.host_moved(std::ptr::null());
        mf.ports_changed(c"mac".as_ptr(), 1, std::ptr::null(), true);
        mf.ports_changed(c"mac".as_ptr(), 1, c"not-json".as_ptr(), true);
        mf.host_panes(c"mac".as_ptr(), std::ptr::null(), 2);
        mf.host_panes(c"mac".as_ptr(), std::ptr::null(), 0);
        let kp: Value = serde_json::from_str(&mf.known_ports_json(std::ptr::null())).unwrap();
        assert!(kp["error"].as_str().is_some());

        unsafe { crate::thurm_disconnect(direct) };
        unsafe { crate::thurm_disconnect(client) };
        stop.store(true, Ordering::Release);
    }

    #[test]
    fn open_carry_epoch_checked_disconnect_and_host_moved() {
        let dir = TempDir::new("e2e");
        let sock = dir.0.join("d.sock");
        let stop = spawn_echo_daemon(&sock, true);
        let mf = MobileForwards::new(dir.0.join("forwards.json"));

        // Missing CAP_STREAMS fails cleanly before opening a listener.
        let sock_old = dir.0.join("old.sock");
        let stop_old = spawn_echo_daemon(&sock_old, false);
        let old_daemon_client = make_client(Some(&sock_old), false);
        let v = call_open(
            &mf,
            old_daemon_client,
            c"oldbox".as_ptr(),
            5173,
            std::ptr::null(),
            0,
        );
        assert!(v["error"].as_str().unwrap().contains("too old"), "{v}");
        assert_eq!(mf.list_json(), "[]");
        unsafe { crate::thurm_disconnect(old_daemon_client) };
        stop_old.store(true, Ordering::Release);

        // Connect client 1, attach, open forward via URL, carry traffic.
        let c1 = make_client(Some(&sock), true);
        let c1_id = unsafe { &*c1 }.shared.id;
        mf.attach_client(c1, c"mac".as_ptr());

        let ports_json =
            CString::new(r#"[{"port":5173,"address":"127.0.0.1","pid":10,"command":"vite"}]"#)
                .unwrap();
        mf.ports_changed(c"mac".as_ptr(), 1, ports_json.as_ptr(), true);
        let known: Value = serde_json::from_str(&mf.known_ports_json(c"mac".as_ptr())).unwrap();
        assert_eq!(known.as_array().unwrap().len(), 1);
        assert_eq!(known[0]["port"], 5173);

        let opened = call_open(
            &mf,
            c1,
            c"mac".as_ptr(),
            0,
            c"http://localhost:5173/app?a=1".as_ptr(),
            0,
        );
        assert!(opened["error"].is_null(), "{opened}");
        assert_eq!(opened["new"], true);
        let fw_id = opened["id"].as_u64().unwrap();
        let local_port = opened["local_port"].as_u64().unwrap() as u16;
        assert_eq!(
            opened["url"],
            format!("http://localhost:{local_port}/app?a=1")
        );

        let got: Value = serde_json::from_str(&mf.get_json(fw_id)).unwrap();
        assert_eq!(got["id"], fw_id);
        let list: Value = serde_json::from_str(&mf.list_json()).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);

        // Echo data through the forward over the attached endpoint.
        let mut tcp = TcpStream::connect(("127.0.0.1", local_port)).unwrap();
        tcp.write_all(b"hello-mobile").unwrap();
        let mut buf = [0u8; 12];
        tcp.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello-mobile");

        // Reconnect client 2 before client 1's stale disconnect fires: stale disconnect must NOT
        // clear client 2 or known_ports or drop client 2's endpoint.
        let c2 = make_client(Some(&sock), true);
        let c2_id = unsafe { &*c2 }.shared.id;
        assert_ne!(c1_id, c2_id);
        mf.attach_client(c2, c"mac".as_ptr());
        mf.host_disconnected(c"mac".as_ptr(), c1_id);
        assert_eq!(mf.registry.get("mac").unwrap().epoch, c2_id);
        let known_still: Value =
            serde_json::from_str(&mf.known_ports_json(c"mac".as_ptr())).unwrap();
        assert_eq!(known_still.as_array().unwrap().len(), 1);

        // Matching disconnect clears endpoint, clears known_ports, closes active conns, and keeps
        // loopback listener alive.
        mf.host_disconnected(c"mac".as_ptr(), c2_id);
        assert!(mf.registry.get("mac").is_none());
        let known_after: Value =
            serde_json::from_str(&mf.known_ports_json(c"mac".as_ptr())).unwrap();
        assert_eq!(known_after, json!([]));
        assert_eq!(mf.forwards.list().len(), 1);
        tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut eof_buf = [0u8; 4];
        let n = tcp.read(&mut eof_buf).unwrap_or(0);
        assert_eq!(n, 0, "active forward connection outlived host_disconnected");
        drop(tcp);

        // Reattach and verify host_moved closes the forward and clears everything; then reattaching
        // a new client allows opening again.
        let c3 = make_client(Some(&sock), true);
        mf.attach_client(c3, c"mac".as_ptr());
        mf.host_moved(c"mac".as_ptr());
        assert!(mf.registry.get("mac").is_none());
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !mf.forwards.list().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let get_closed: Value = serde_json::from_str(&mf.get_json(fw_id)).unwrap();
        assert!(get_closed["error"].as_str().is_some());

        // New client after host_moved can open again.
        mf.attach_client(c3, c"mac".as_ptr());
        let reopened = call_open(&mf, c3, c"mac".as_ptr(), 5174, std::ptr::null(), 0);
        assert!(reopened["error"].is_null(), "{reopened}");
        let fw2_id = reopened["id"].as_u64().unwrap();
        let closed = call_close(&mf, fw2_id);
        assert_eq!(closed["id"], fw2_id);
        assert_eq!(mf.list_json(), "[]");

        unsafe {
            crate::thurm_disconnect(c1);
            crate::thurm_disconnect(c2);
            crate::thurm_disconnect(c3);
        }
        stop.store(true, Ordering::Release);
    }

    #[test]
    fn set_cb_null_drains_inflight_callback_and_stops_emissions() {
        let dir = TempDir::new("cb-drain");
        let sock = dir.0.join("d.sock");
        let stop = spawn_echo_daemon(&sock, true);
        let mf = MobileForwards::new(dir.0.join("forwards.json"));
        let client = make_client(Some(&sock), true);

        struct BarrierCtx {
            entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            calls: AtomicUsize,
            after_clear: AtomicBool,
            saw_after_clear: AtomicBool,
        }

        unsafe extern "C" fn on_status(ctx: *mut c_void, json: *const c_char) {
            let st = unsafe { &*(ctx as *const BarrierCtx) };
            let text = unsafe { CStr::from_ptr(json) }.to_string_lossy();
            if st.after_clear.load(Ordering::Acquire) {
                st.saw_after_clear.store(true, Ordering::Release);
            }
            st.calls.fetch_add(1, Ordering::SeqCst);
            if text.contains("cb-host") {
                if let Some(tx) = st.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = st.release.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
        }

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let ctx_data = Arc::new(BarrierCtx {
            entered: std::sync::Mutex::new(Some(entered_tx)),
            release: std::sync::Mutex::new(Some(release_rx)),
            calls: AtomicUsize::new(0),
            after_clear: AtomicBool::new(false),
            saw_after_clear: AtomicBool::new(false),
        });
        let raw = Arc::into_raw(ctx_data.clone()) as *mut c_void;

        mf.set_cb(Some(on_status), raw);
        let (open_tx, open_rx) = std::sync::mpsc::channel::<String>();
        mf.open_async(
            client,
            c"cb-host".as_ptr(),
            5180,
            std::ptr::null(),
            0,
            Some(capture_response),
            Box::into_raw(Box::new(open_tx)).cast(),
        );
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("in-flight callback never started");

        let (clear_tx, clear_rx) = std::sync::mpsc::channel();
        let mf_clear = mf.clone();
        std::thread::spawn(move || {
            mf_clear.set_cb(None, std::ptr::null_mut());
            let _ = clear_tx.send(());
        });
        assert!(
            clear_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "set_cb(NULL) returned while callback was still in flight"
        );

        release_tx.send(()).unwrap();
        clear_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("set_cb(NULL) did not finish after callback exited");

        let open_resp: Value =
            serde_json::from_str(&open_rx.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap();
        let fw_id = open_resp["id"].as_u64().unwrap();

        ctx_data.after_clear.store(true, Ordering::Release);
        let calls_at_clear = ctx_data.calls.load(Ordering::SeqCst);
        let _ = call_close(&mf, fw_id);
        assert!(!ctx_data.saw_after_clear.load(Ordering::Acquire));
        assert_eq!(ctx_data.calls.load(Ordering::SeqCst), calls_at_clear);

        unsafe {
            drop(Arc::from_raw(raw as *const BarrierCtx));
            crate::thurm_disconnect(client);
        }
        stop.store(true, Ordering::Release);
    }

    #[test]
    fn oauth_callback_target_parses_loopback_families_and_rejects_non_oauth() {
        unsafe {
            assert!(thurm_oauth_callback_target(std::ptr::null()).is_null());

            let direct = CString::new("http://localhost:5173/dashboard").unwrap();
            assert!(thurm_oauth_callback_target(direct.as_ptr()).is_null());

            let plain = CString::new("https://example.com/docs?next=%2Fhome").unwrap();
            assert!(thurm_oauth_callback_target(plain.as_ptr()).is_null());

            let localhost_oauth = CString::new(
                "https://accounts.example.com/oauth/authorize?client_id=abc&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fcallback",
            )
            .unwrap();
            let raw = thurm_oauth_callback_target(localhost_oauth.as_ptr());
            assert!(!raw.is_null());
            let parsed: Value =
                serde_json::from_str(CStr::from_ptr(raw).to_str().unwrap()).unwrap();
            crate::thurm_string_free(raw);
            assert_eq!(parsed["port"], 1455);
            assert_eq!(parsed["loopback"], "any");
            assert_eq!(parsed["host"], "localhost");

            let v4_oauth = CString::new(
                "https://auth.example.com/login?client_id=x&redirect_uri=http%3A%2F%2F127.0.0.1%3A8976%2Fcb",
            )
            .unwrap();
            let raw = thurm_oauth_callback_target(v4_oauth.as_ptr());
            assert!(!raw.is_null());
            let parsed: Value =
                serde_json::from_str(CStr::from_ptr(raw).to_str().unwrap()).unwrap();
            crate::thurm_string_free(raw);
            assert_eq!(parsed["port"], 8976);
            assert_eq!(parsed["loopback"], "v4");
            assert_eq!(parsed["host"], "127.0.0.1");

            let v6_oauth = CString::new(
                "https://auth.example.com/login?client_id=x&redirect_uri=http%3A%2F%2F%5B%3A%3A1%5D%3A9123%2Fcb",
            )
            .unwrap();
            let raw = thurm_oauth_callback_target(v6_oauth.as_ptr());
            assert!(!raw.is_null());
            let parsed: Value =
                serde_json::from_str(CStr::from_ptr(raw).to_str().unwrap()).unwrap();
            crate::thurm_string_free(raw);
            assert_eq!(parsed["port"], 9123);
            assert_eq!(parsed["loopback"], "v6");
            assert_eq!(parsed["host"], "[::1]");
        }
    }

    fn spawn_dial_recording_daemon(
        socket: &PathBuf,
    ) -> (Arc<AtomicBool>, std::sync::mpsc::Receiver<Request>) {
        let listener = UnixListener::bind(socket).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (dial_tx, dial_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                let Ok(mut conn) = conn else { return };
                let dial_tx = dial_tx.clone();
                std::thread::spawn(move || {
                    while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                        match env.request {
                            Request::Hello { .. } => {
                                let caps: Vec<String> = thurm_proto::CAPABILITIES
                                    .iter()
                                    .map(|c| (*c).to_owned())
                                    .collect();
                                let msg = ServerMessage::Response {
                                    id: env.id,
                                    result: Ok(Response::Hello {
                                        version: thurm_proto::PROTOCOL_VERSION,
                                        daemon_pid: 1,
                                        restored: false,
                                        build: "test".into(),
                                        capabilities: caps,
                                    }),
                                };
                                if codec::write_message(&mut conn, &msg).is_err() {
                                    return;
                                }
                            }
                            req @ (Request::DialBegin { .. } | Request::DialAt { .. }) => {
                                let port = match &req {
                                    Request::DialBegin { port }
                                    | Request::DialAt { port, .. } => *port,
                                    _ => 0,
                                };
                                let _ = dial_tx.send(req);
                                let msg = ServerMessage::Response {
                                    id: env.id,
                                    result: Ok(Response::Ticket {
                                        ticket: format!("t-{port}"),
                                        expires_ms: 60_000,
                                    }),
                                };
                                if codec::write_message(&mut conn, &msg).is_err() {
                                    return;
                                }
                            }
                            Request::StreamOpen { .. } => {
                                let msg = ServerMessage::Response {
                                    id: env.id,
                                    result: Ok(Response::Ok),
                                };
                                if codec::write_message(&mut conn, &msg).is_err() {
                                    return;
                                }
                                while let Ok(Some(frame)) = proto_stream::read_frame(&mut conn) {
                                    if proto_stream::write_frame(&mut conn, &frame).is_err() {
                                        return;
                                    }
                                    if matches!(frame, proto_stream::StreamFrame::Close(_)) {
                                        return;
                                    }
                                }
                                return;
                            }
                            _ => {
                                let msg = ServerMessage::Response {
                                    id: env.id,
                                    result: Ok(Response::Ok),
                                };
                                if codec::write_message(&mut conn, &msg).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        (stop, dial_rx)
    }

    #[test]
    fn open_temporary_async_binds_exact_port_forwards_loopback_family_and_expires() {
        let dir = TempDir::new("temp-oauth");
        let sock = dir.0.join("d.sock");
        let (stop, dial_rx) = spawn_dial_recording_daemon(&sock);
        let client = make_client(Some(&sock), true);
        let mf = MobileForwards::new_with_temp_ttl(
            dir.0.join("forwards.json"),
            Duration::from_millis(250),
        );

        let call_temp = |port: u16, loopback: *const c_char| -> Value {
            let (tx, rx) = std::sync::mpsc::channel::<String>();
            mf.open_temporary_async(
                client,
                c"oauth-host".as_ptr(),
                port,
                loopback,
                Some(capture_response),
                Box::into_raw(Box::new(tx)).cast(),
            );
            let raw = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            serde_json::from_str(&raw).unwrap()
        };

        // Unattached client is rejected without auto-registering.
        let unattached = call_temp(1455, c"v4".as_ptr());
        assert_eq!(unattached["error"], "not connected");
        assert!(mf.registry.get("oauth-host").is_none());

        // Attach the client via the normal registration path.
        mf.attach_client(client, c"oauth-host".as_ptr());

        // Port 0 and invalid loopback strings are rejected cleanly.
        let zero_err = call_temp(0, std::ptr::null());
        assert_eq!(zero_err["error"], "port 0 is not a port to forward");
        let bad_loopback = call_temp(1455, c"bogus".as_ptr());
        assert!(bad_loopback["error"].is_string());

        // Pick a free ephemeral IPv4 port, release it, then bind it as an exact-port temporary
        // forward with explicit IPv4 loopback family.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let exact_port = probe.local_addr().unwrap().port();
        drop(probe);

        let opened = call_temp(exact_port, c"v4".as_ptr());
        assert!(opened["error"].is_null(), "unexpected error: {opened}");
        assert_eq!(opened["local_port"], u64::from(exact_port));
        assert_eq!(opened["remote_port"], u64::from(exact_port));
        assert_eq!(opened["new"], true);
        let fw_id = opened["id"].as_u64().unwrap();

        // Connect through the local listener and verify the daemon receives Request::DialAt with
        // Loopback::V4 and exact_port (not DialBegin).
        {
            let mut stream = TcpStream::connect(("127.0.0.1", exact_port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            stream.write_all(b"hi").unwrap();
            let mut buf = [0u8; 2];
            stream.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"hi");
        }
        let dial_req = dial_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected daemon dial request");
        assert!(
            matches!(
                dial_req,
                Request::DialAt {
                    port,
                    at: thurm_proto::stream::Loopback::V4,
                } if port == exact_port
            ),
            "expected Request::DialAt(V4, {exact_port}), got {dial_req:?}"
        );

        // Temporary forward must auto-expire without calling close_async.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while mf.forwards.get(fw_id).is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            mf.forwards.get(fw_id).is_none(),
            "temporary OAuth forward should expire automatically without manual close"
        );

        unsafe { crate::thurm_disconnect(client) };
        stop.store(true, Ordering::Release);
    }

    #[test]
    fn open_temporary_async_does_not_reattach_detached_endpoint() {
        let dir = TempDir::new("temp-oauth-detach");
        let sock = dir.0.join("d.sock");
        let stop = spawn_echo_daemon(&sock, true);
        let client = make_client(Some(&sock), true);
        let mf = MobileForwards::new(dir.0.join("forwards.json"));

        mf.attach_client(client, c"detach-host".as_ptr());
        let epoch = unsafe { crate::thurm_connection_id(client) };
        let since = mf.forwards.epoch("detach-host");

        // Detach the endpoint before the queued worker executes `run_open_temporary`.
        mf.host_disconnected(c"detach-host".as_ptr(), epoch);
        assert!(mf.registry.get("detach-host").is_none());

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let exact_port = probe.local_addr().unwrap().port();
        drop(probe);

        let res = mf.run_open_temporary(
            "detach-host",
            epoch,
            since,
            exact_port,
            thurm_proto::stream::Loopback::V4,
        );
        assert_eq!(res.unwrap_err(), "not connected");
        assert!(
            mf.registry.get("detach-host").is_none(),
            "queued temporary open must never re-register a detached endpoint"
        );
        assert!(
            mf.forwards.list().is_empty(),
            "queued temporary open must not create a listener after disconnect"
        );

        unsafe { crate::thurm_disconnect(client) };
        stop.store(true, Ordering::Release);
    }

    #[test]
    fn open_temporary_rejects_disconnect_or_replacement_between_check_and_commit() {
        let dir = TempDir::new("temp-oauth-commit-race");
        let sock = dir.0.join("d.sock");
        let stop = spawn_echo_daemon(&sock, true);
        let client1 = make_client(Some(&sock), true);
        let client2 = make_client(Some(&sock), true);
        let mf = MobileForwards::new(dir.0.join("forwards.json"));

        // Case 1: Disconnect after capability check passes, before commit.
        mf.attach_client(client1, c"race-host".as_ptr());
        let epoch1 = unsafe { crate::thurm_connection_id(client1) };
        let since1 = mf.forwards.epoch("race-host");
        mf.forwards
            .check_for_epoch("race-host", thurm_proto::stream::Loopback::V4, true, Some(epoch1))
            .expect("capability check should pass for attached client1");

        mf.host_disconnected(c"race-host".as_ptr(), epoch1);

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port1 = probe.local_addr().unwrap().port();
        drop(probe);

        let err1 = mf
            .forwards
            .open_temporary_at_since_for_epoch(
                "race-host",
                port1,
                Some(port1),
                thurm_proto::stream::Loopback::V4,
                None,
                since1,
                Some(epoch1),
            )
            .unwrap_err();
        assert_eq!(err1, "not connected");
        assert!(
            mf.forwards.list().is_empty(),
            "detached endpoint must not commit a temporary listener"
        );

        // Case 2: Replacement by client2 between check and commit.
        mf.attach_client(client1, c"race-host".as_ptr());
        let since2 = mf.forwards.epoch("race-host");
        mf.forwards
            .check_for_epoch("race-host", thurm_proto::stream::Loopback::V4, true, Some(epoch1))
            .expect("capability check should pass for client1");

        mf.attach_client(client2, c"race-host".as_ptr());
        let epoch2 = unsafe { crate::thurm_connection_id(client2) };
        assert_ne!(epoch1, epoch2);

        let probe2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = probe2.local_addr().unwrap().port();
        drop(probe2);

        let err2 = mf
            .forwards
            .open_temporary_at_since_for_epoch(
                "race-host",
                port2,
                Some(port2),
                thurm_proto::stream::Loopback::V4,
                None,
                since2,
                Some(epoch1),
            )
            .unwrap_err();
        assert_eq!(err2, "not connected");
        assert!(
            mf.forwards.list().is_empty(),
            "replaced endpoint must not commit a listener for the stale connection"
        );

        unsafe {
            crate::thurm_disconnect(client1);
            crate::thurm_disconnect(client2);
        }
        stop.store(true, Ordering::Release);
    }
}
