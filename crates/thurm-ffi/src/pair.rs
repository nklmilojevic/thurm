//! One-scan pairing ([`thurm_iroh::pair`]) for the Mac app, which shows the code, and the iOS app,
//! which scans it. Events and commands are JSON objects; see `include/thurm.h`.

use std::ffi::{CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::Receiver;
use serde::Deserialize;
use serde_json::{Value, json};
use thurm_iroh::pair::{
    HostProgress, PairClosed, PairEnd, PairHost, PairHostConfig, PairHostEvent, PairPhone,
    PairPhoneEvent, PairTicket,
};
use zeroize::Zeroizing;

use crate::{into_c, opt_str};

pub type thurm_pair_cb = Option<unsafe extern "C" fn(ctx: *mut c_void, json: *const c_char)>;

const DIAL_TIMEOUT: Duration = Duration::from_secs(20);

/// Runs the callback on a thread of its own, one event at a time, until stopped.
struct Events {
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct Callback {
    cb: unsafe extern "C" fn(*mut c_void, *const c_char),
    ctx: *mut c_void,
}

// SAFETY: the contract in `thurm.h` lets the callback run on any thread with `ctx`.
unsafe impl Send for Callback {}

impl Callback {
    fn call(&self, event: &Value) {
        let text = Zeroizing::new(event.to_string());
        if let Ok(text) = CString::new(text.as_str()) {
            // SAFETY: `ctx` stays valid until `Events::stop` returned, which joins this thread.
            unsafe { (self.cb)(self.ctx, text.as_ptr()) };
        }
    }
}

impl Events {
    fn start<E: Send + 'static>(
        events: Receiver<E>,
        callback: Callback,
        encode: fn(&E) -> Value,
    ) -> Result<Self, String> {
        let stopped = Arc::new(AtomicBool::new(false));
        let quiet = stopped.clone();
        let thread = std::thread::Builder::new()
            .name("thurm-pair-events".into())
            .spawn(move || {
                for event in events {
                    if quiet.load(Ordering::Acquire) {
                        return;
                    }
                    if catch_unwind(AssertUnwindSafe(|| callback.call(&encode(&event)))).is_err() {
                        log::error!("a pairing event panicked");
                    }
                }
            })
            .map_err(|e| format!("start pairing events: {e}"))?;
        Ok(Self {
            stopped,
            thread: Some(thread),
        })
    }

    /// No callback starts after this.
    fn silence(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    /// Waits for a callback that is running.
    fn join(&mut self) {
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

fn callback(cb: thurm_pair_cb, ctx: *mut c_void) -> Result<Callback, String> {
    cb.map(|cb| Callback { cb, ctx })
        .ok_or_else(|| "no pairing callback".to_owned())
}

fn parse<'a, T: Deserialize<'a>>(json: Option<&'a str>, what: &str) -> Result<T, String> {
    let json = json.ok_or_else(|| format!("no {what}"))?;
    serde_json::from_str(json).map_err(|e| format!("bad {what}: {e}"))
}

unsafe fn boxed<T>(made: Result<T, String>, err: *mut *mut c_char) -> *mut T {
    if !err.is_null() {
        unsafe { *err = std::ptr::null_mut() };
    }
    match made {
        Ok(made) => Box::into_raw(Box::new(made)),
        Err(e) => {
            if !err.is_null() {
                unsafe { *err = into_c(e) };
            }
            std::ptr::null_mut()
        }
    }
}

pub struct thurm_pair_host {
    host: PairHost,
    events: Events,
}

#[derive(Deserialize)]
struct HostConfig {
    #[serde(default)]
    relay_url: Option<String>,
    #[serde(default)]
    offline: bool,
}

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum HostCommand {
    NewCode,
    Offer {
        #[serde(default)]
        id: u64,
        payload: Value,
    },
    Ask {
        request: u64,
    },
    NameTaken {
        request: u64,
        suggested: String,
    },
    Approve {
        request: u64,
    },
    Decline {
        request: u64,
    },
    Progress {
        request: u64,
        #[serde(flatten)]
        progress: HostProgress,
    },
    Done {
        request: u64,
        hosts: Vec<HostProgress>,
    },
    Fail {
        request: u64,
        message: String,
    },
}

fn host_event(event: &PairHostEvent) -> Value {
    match event {
        PairHostEvent::Code {
            ticket,
            shown_for,
            relay_refused,
        } => json!({
            "event": "code",
            "pair": ticket,
            "shown_for": shown_for.as_secs(),
            "relay_refused": relay_refused,
        }),
        PairHostEvent::Withdrawn => json!({"event": "withdrawn"}),
        PairHostEvent::Connected { offer } => json!({"event": "connected", "offer": offer}),
        PairHostEvent::Request(request) => json!({
            "event": "request",
            "request": request.id,
            "registration": request.registration,
            "replace": request.replace,
            "endpoint_id": request.endpoint_id.to_string(),
        }),
        PairHostEvent::Disconnected => json!({"event": "disconnected"}),
        PairHostEvent::SecondDevice => json!({"event": "second_device"}),
        PairHostEvent::Ended(end) => {
            let reason = match end {
                PairEnd::Offline => "offline",
                PairEnd::Refused => "refused",
                PairEnd::TwoDevices => "two_devices",
                PairEnd::Broken => "broken",
            };
            json!({"event": "ended", "reason": reason})
        }
    }
}

fn phone_event(event: &PairPhoneEvent) -> Value {
    match event {
        PairPhoneEvent::Message(message) => json!({"event": "message", "message": message}),
        PairPhoneEvent::Closed(why) => {
            let reason = match why {
                PairClosed::Finished => "finished",
                PairClosed::BadCode => "bad_code",
                PairClosed::Refused => "refused",
                PairClosed::TwoDevices => "two_devices",
                PairClosed::Unsupported => "unsupported",
                PairClosed::Ended => "ended",
                PairClosed::Unreachable => "unreachable",
                PairClosed::Lost => "lost",
            };
            json!({"event": "closed", "reason": reason})
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pair_host_start(
    config_json: *const c_char,
    cb: thurm_pair_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_pair_host {
    let config = unsafe { opt_str(config_json) };
    let start = || {
        let callback = callback(cb, ctx)?;
        let config: HostConfig = parse(config, "pairing config")?;
        let (host, events) = PairHost::start(PairHostConfig {
            relay_url: config.relay_url,
            disable_relay: config.offline,
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
        let events = Events::start(events, callback, host_event)?;
        Ok(thurm_pair_host { host, events })
    };
    unsafe { boxed(start(), err) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pair_host_command(
    host: *const thurm_pair_host,
    command_json: *const c_char,
) -> bool {
    let Some(host) = (unsafe { host.as_ref() }) else {
        return false;
    };
    let command = match parse(unsafe { opt_str(command_json) }, "pairing command") {
        Ok(command) => command,
        Err(e) => {
            log::warn!("{e}");
            return false;
        }
    };
    let host = &host.host;
    match command {
        HostCommand::Ask { request } => return host.ask(request),
        HostCommand::NameTaken { request, suggested } => {
            return host.name_taken(request, suggested);
        }
        HostCommand::Approve { request } => return host.approve(request),
        HostCommand::Decline { request } => return host.decline(request),
        HostCommand::Offer { id, payload } => return host.offer(id, payload),
        HostCommand::NewCode => host.new_code(),
        HostCommand::Progress { request, progress } => host.progress(request, progress),
        HostCommand::Done { request, hosts } => host.done(request, hosts),
        HostCommand::Fail { request, message } => host.fail(request, message),
    }
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pair_host_stop(host: *mut thurm_pair_host) {
    if host.is_null() {
        return;
    }
    let mut host = unsafe { Box::from_raw(host) };
    host.events.silence();
    host.host.stop();
    host.events.join();
}

pub struct thurm_pair_phone {
    phone: PairPhone,
    events: Events,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pair_short_code(
    name: *const c_char,
    pair_json: *const c_char,
    err: *mut *mut c_char,
) -> *mut c_char {
    if !err.is_null() {
        unsafe { *err = std::ptr::null_mut() };
    }
    let make = || {
        let name = unsafe { opt_str(name) }.ok_or("no pairing host name")?;
        let ticket: PairTicket = parse(unsafe { opt_str(pair_json) }, "pairing code")?;
        thurm_remote::pairing::ShortCode::new(name, ticket).to_link()
    };
    match make() {
        Ok(link) => into_c(link),
        Err(e) => {
            if !err.is_null() {
                unsafe { *err = into_c(e) };
            }
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pair_phone_connect(
    pair_json: *const c_char,
    cb: thurm_pair_cb,
    ctx: *mut c_void,
    err: *mut *mut c_char,
) -> *mut thurm_pair_phone {
    let pair = unsafe { opt_str(pair_json) };
    let connect = || {
        let callback = callback(cb, ctx)?;
        let ticket: PairTicket = parse(pair, "pairing code")?;
        let client = crate::iroh::current_client()
            .ok_or("iroh client is not initialized (thurm_iroh_init)")?;
        let (phone, events) = PairPhone::connect(&client, &ticket, Vec::new(), DIAL_TIMEOUT)
            .map_err(|e| e.to_string())?;
        let events = Events::start(events, callback, phone_event)?;
        Ok(thurm_pair_phone { phone, events })
    };
    unsafe { boxed(connect(), err) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pair_phone_register(
    phone: *const thurm_pair_phone,
    registration: *const c_char,
    replace: bool,
) -> bool {
    match unsafe { (phone.as_ref(), opt_str(registration)) } {
        (Some(phone), Some(registration)) => phone.phone.register(registration.to_owned(), replace),
        _ => false,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_pair_phone_close(phone: *mut thurm_pair_phone) {
    if phone.is_null() {
        return;
    }
    let mut phone = unsafe { Box::from_raw(phone) };
    phone.events.silence();
    phone.phone.close();
    phone.events.join();
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn record(ctx: *mut c_void, json: *const c_char) {
        let seen = unsafe { &*ctx.cast::<crossbeam_channel::Sender<Value>>() };
        let text = unsafe { opt_str(json) }.unwrap();
        seen.send(serde_json::from_str(text).unwrap()).unwrap();
    }

    fn c(text: &str) -> CString {
        CString::new(text).unwrap()
    }

    /// Reports each event, then waits to be let go.
    struct Gate {
        seen: crossbeam_channel::Sender<Value>,
        release: Receiver<()>,
    }

    unsafe extern "C" fn gated(ctx: *mut c_void, json: *const c_char) {
        let gate = unsafe { &*ctx.cast::<Gate>() };
        let text = unsafe { opt_str(json) }.unwrap();
        gate.seen.send(serde_json::from_str(text).unwrap()).unwrap();
        let _ = gate.release.recv_timeout(Duration::from_secs(10));
    }

    #[test]
    fn a_host_takes_commands_and_stop_waits_for_the_running_callback() {
        let wait = Duration::from_secs(10);
        let (seen, events) = crossbeam_channel::unbounded();
        let (let_go, release) = crossbeam_channel::unbounded();
        let gate = Box::new(Gate { seen, release });
        let ctx = std::ptr::from_ref(gate.as_ref())
            .cast_mut()
            .cast::<c_void>();
        let mut err = std::ptr::null_mut();
        let config = c(r#"{"offline":true}"#);
        let host = unsafe { thurm_pair_host_start(config.as_ptr(), Some(gated), ctx, &mut err) };
        assert!(!host.is_null() && err.is_null());
        let code = events.recv_timeout(wait).unwrap();
        assert_eq!(code["event"], "code");
        serde_json::from_value::<PairTicket>(code["pair"].clone()).unwrap();
        let_go.send(()).unwrap();

        let send = |text: &str| unsafe { thurm_pair_host_command(host, c(text).as_ptr()) };
        assert!(!send(r#"{"cmd":"approve","request":1}"#), "nobody asked");
        assert!(!send(r#"{"cmd":"unheard_of"}"#));
        assert!(!send("not json"));
        assert!(send(
            r#"{"cmd":"progress","request":1,"host":"mac","state":"added"}"#
        ));
        assert!(send(r#"{"cmd":"new_code"}"#));
        assert_eq!(events.recv_timeout(wait).unwrap()["event"], "code");

        // That callback is still running.
        let host = host as usize;
        let (stopped, done) = crossbeam_channel::bounded(1);
        let stopping = std::thread::spawn(move || {
            unsafe { thurm_pair_host_stop(host as *mut thurm_pair_host) };
            stopped.send(()).unwrap();
        });
        assert!(done.recv_timeout(Duration::from_secs(1)).is_err());
        let_go.send(()).unwrap();
        done.recv_timeout(wait).unwrap();
        stopping.join().unwrap();
        assert!(events.try_recv().is_err(), "nothing after stop");
        drop(gate);
    }

    #[test]
    fn an_offer_id_goes_in_and_comes_back() {
        let command: HostCommand =
            serde_json::from_str(r#"{"cmd":"offer","id":3,"payload":{"v":1}}"#).unwrap();
        assert!(matches!(command, HostCommand::Offer { id: 3, .. }));
        let event = host_event(&PairHostEvent::Connected { offer: Some(3) });
        assert_eq!(event, json!({"event": "connected", "offer": 3}));
        let event = host_event(&PairHostEvent::Connected { offer: None });
        assert_eq!(event["offer"], Value::Null);
    }

    #[test]
    fn bad_arguments_are_errors_not_crashes() {
        let null = std::ptr::null_mut::<c_void>();
        unsafe {
            for config in [std::ptr::null(), c("{").into_raw().cast_const()] {
                let mut err = std::ptr::null_mut();
                assert!(thurm_pair_host_start(config, Some(record), null, &mut err).is_null());
                assert!(!err.is_null());
                crate::thurm_string_free(err);
                if !config.is_null() {
                    drop(CString::from_raw(config.cast_mut()));
                }
            }
            let empty = c("{}");
            assert!(
                thurm_pair_host_start(empty.as_ptr(), None, null, std::ptr::null_mut()).is_null()
            );
            assert!(
                thurm_pair_phone_connect(empty.as_ptr(), Some(record), null, std::ptr::null_mut())
                    .is_null()
            );
            assert!(!thurm_pair_host_command(std::ptr::null(), empty.as_ptr()));
            assert!(!thurm_pair_phone_register(
                std::ptr::null(),
                empty.as_ptr(),
                false
            ));
            thurm_pair_host_stop(std::ptr::null_mut());
            thurm_pair_phone_close(std::ptr::null_mut());
            let mut err = std::ptr::null_mut();
            assert!(thurm_pair_short_code(std::ptr::null(), empty.as_ptr(), &mut err).is_null());
            assert!(!err.is_null());
            crate::thurm_string_free(err);
            assert!(thurm_pair_short_code(c("studio").as_ptr(), empty.as_ptr(), &mut err).is_null());
            assert!(!err.is_null());
            crate::thurm_string_free(err);
        }
    }

    #[test]
    fn short_code_encodes_compact_link_and_matches_vector() {
        let name = c("studio");
        let pair = c(
            r#"{"id":"030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122","relay":"https://euw1-1.relay.n0.iroh.link./","secret":"oKGio6SlpqeoqaqrrK2urw"}"#,
        );
        let mut err = std::ptr::null_mut();
        let raw = unsafe { thurm_pair_short_code(name.as_ptr(), pair.as_ptr(), &mut err) };
        assert!(!raw.is_null() && err.is_null());
        let link = unsafe { opt_str(raw) }.unwrap().to_owned();
        unsafe { crate::thurm_string_free(raw) };
        assert_eq!(
            link,
            "THURM://PAIR/AMBQIBIGA4EASCQLBQGQ4DYQCEJBGFAVCYLRQGI2DMOB2HQ7EAQSFIFBUKR2JJNGU6UKTKVLVSW25LY2MV2XOMJNGEXHEZLMMF4S43RQFZUXE33IFZWGS3TLFZZXI5LENFXQ"
        );
    }
}
