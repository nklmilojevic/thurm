#![cfg(feature = "desktop")]
//! Cross-layer C FFI integration & security tests for desktop direct SSH/Mosh hosts.

use std::ffi::{CStr, CString, c_char, c_void};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use thurm_ffi::{
    thurm_cell, thurm_client, thurm_direct_wake, thurm_disconnect, thurm_disconnect_and_wait,
    thurm_grid_info, thurm_grid_lock, thurm_grid_unlock, thurm_has_capability, thurm_hello_json,
    thurm_is_direct_host, thurm_request, thurm_string_free, thurm_subscribe,
};
use thurm_proto::{
    CAP_DEFLATE, CAP_DEFLATE_V2, CAP_EXT_FORWARDS, CAP_MOBILE, CAP_PORT_EVENTS,
};
use thurm_ssh::testing::{Options, TestKey, ed25519_keypair, serve_with, target};

type EventCb = Option<unsafe extern "C" fn(*mut c_void, *const c_char)>;
type FrameCb = Option<unsafe extern "C" fn(*mut c_void, u64)>;
type RemoteStatusCb = Option<unsafe extern "C" fn(*mut c_void, *const c_char)>;

#[allow(improper_ctypes)]
unsafe extern "C" {
    fn thurm_remotes_start(on_status: RemoteStatusCb, ctx: *mut c_void);
    fn thurm_remotes_stop();
    fn thurm_remote_kick(name: *const c_char, restart: bool);
    fn thurm_remote_call(json: *const c_char) -> *mut c_char;
    fn thurm_direct_connect_host(
        host_name: *const c_char,
        client_name: *const c_char,
        passphrase: *const c_char,
        on_event: EventCb,
        on_frame: FrameCb,
        ctx: *mut c_void,
        err: *mut *mut c_char,
    ) -> *mut thurm_client;
    fn thurm_direct_probe_host_json(
        address: *const c_char,
        user: *const c_char,
        wireguard_profile: *const c_char,
        host_keys_json: *const c_char,
        err: *mut *mut c_char,
    ) -> *mut c_char;
}

static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    prev_cfg: Option<std::ffi::OsString>,
    prev_state: Option<std::ffi::OsString>,
    prev_home: Option<std::ffi::OsString>,
    prev_ssh_auth_sock: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn isolate(dir: &Path) -> Self {
        let prev = Self {
            prev_cfg: std::env::var_os("THURM_CONFIG_DIR"),
            prev_state: std::env::var_os("THURM_STATE_DIR"),
            prev_home: std::env::var_os("HOME"),
            prev_ssh_auth_sock: std::env::var_os("SSH_AUTH_SOCK"),
        };
        let cfg = dir.join("cfg");
        let state = dir.join("state");
        let home = dir.join("home");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(home.join(".ssh"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(cfg.join("config.toml"), "").unwrap();
        unsafe {
            std::env::set_var("THURM_CONFIG_DIR", &cfg);
            std::env::set_var("THURM_STATE_DIR", &state);
            std::env::set_var("HOME", &home);
            std::env::remove_var("SSH_AUTH_SOCK");
        }
        prev
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.prev_cfg {
                Some(v) => std::env::set_var("THURM_CONFIG_DIR", v),
                None => std::env::remove_var("THURM_CONFIG_DIR"),
            }
            match &self.prev_state {
                Some(v) => std::env::set_var("THURM_STATE_DIR", v),
                None => std::env::remove_var("THURM_STATE_DIR"),
            }
            match &self.prev_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.prev_ssh_auth_sock {
                Some(v) => std::env::set_var("SSH_AUTH_SOCK", v),
                None => std::env::remove_var("SSH_AUTH_SOCK"),
            }
        }
    }
}

fn temp_dir(name: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/thurm-ffi-it-{name}-{}-{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

fn take_c_string(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
    unsafe { thurm_string_free(ptr) };
    Some(s)
}

fn remote_call(payload: Value) -> Value {
    let c_req = CString::new(payload.to_string()).unwrap();
    let res = take_c_string(unsafe { thurm_remote_call(c_req.as_ptr()) }).unwrap();
    serde_json::from_str(&res).unwrap()
}

fn find_mosh_server() -> Option<String> {
    if let Ok(out) = std::process::Command::new("sh")
        .args(["-c", "command -v mosh-server"])
        .output()
    {
        let found = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !found.is_empty() {
            return Some(found);
        }
    }
    for candidate in ["/opt/homebrew/bin/mosh-server", "/usr/local/bin/mosh-server"] {
        if Path::new(candidate).is_file() {
            return Some(candidate.to_owned());
        }
    }
    None
}

fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn assert_hello_omits_non_desktop_caps(client: *mut thurm_client) {
    let hello_json = take_c_string(unsafe { thurm_hello_json(client) }).unwrap();
    let hello_v: Value = serde_json::from_str(&hello_json).unwrap();
    let caps: Vec<String> = hello_v["Hello"]["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    for forbidden in [
        CAP_MOBILE,
        CAP_DEFLATE,
        CAP_DEFLATE_V2,
        CAP_PORT_EVENTS,
        CAP_EXT_FORWARDS,
    ] {
        let c_cap = CString::new(forbidden).unwrap();
        assert!(!unsafe { thurm_has_capability(client, c_cap.as_ptr()) });
        assert!(
            !caps.iter().any(|c| c == forbidden),
            "Hello capabilities must omit {forbidden}: {caps:?}"
        );
    }
}

#[test]
fn ffi_direct_e2e_io_nonblocking_disconnect_and_disconnect_and_wait() {
    let _serial = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_dir("e2e-ffi");
    let _env = EnvGuard::isolate(&dir);

    let (id_pub, id_pem) = ed25519_keypair([61u8; 32]);
    let id_path = dir.join("home/.ssh/id_ed25519_ffi");
    std::fs::write(&id_path, &id_pem).unwrap();
    std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let server = serve_with(
        &TestKey::new(71),
        Options {
            allowed_public_keys: vec![id_pub],
            ..Default::default()
        },
    );
    let base = target(&server);
    let expected_fp = base.host_keys[0].clone();

    extern "C" fn noop_status(_ctx: *mut c_void, _json: *const c_char) {}
    unsafe { thurm_remotes_start(Some(noop_status), std::ptr::null_mut()) };

    // Wrap real mosh-server (when installed) to capture its detached PID; otherwise test SSH transport.
    let mosh_pid_file = dir.join("real-mosh.pid");
    let mosh_wrapper = dir.join("wrap-mosh.sh");
    let using_mosh = if let Some(real_mosh) = find_mosh_server() {
        std::fs::write(
            &mosh_wrapper,
            format!(
                "#!/bin/sh\n\
                 out=$({real_mosh} \"$@\" 2>&1)\n\
                 rc=$?\n\
                 printf '%s\\n' \"$out\"\n\
                 pid=$(printf '%s\\n' \"$out\" | sed -n 's/.*pid = \\([0-9][0-9]*\\).*/\\1/p' | head -n1)\n\
                 if [ -n \"$pid\" ]; then printf '%s\\n' \"$pid\" > \"{}\"; fi\n\
                 exit $rc\n",
                mosh_pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&mosh_wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        true
    } else {
        false
    };

    let mut add_payload = json!({
        "op": "add_direct",
        "name": "moshbox",
        "address": format!("{}@{}:{}", base.user, base.host, base.port),
        "transport": if using_mosh { "mosh_only" } else { "ssh" },
        "identity_file": id_path,
        "host_keys": [expected_fp],
    });
    if using_mosh {
        add_payload["mosh_server"] = json!(mosh_wrapper);
        add_payload["mosh_ports"] = json!("60150:60170");
    }
    let add_res = remote_call(add_payload);
    assert_eq!(add_res["name"], "moshbox");
    assert_eq!(add_res["mode"], "direct");

    struct EventLog {
        frames: std::sync::atomic::AtomicUsize,
    }
    extern "C" fn on_frame(ctx: *mut c_void, _pane: u64) {
        if ctx.is_null() {
            return;
        }
        let log = unsafe { &*(ctx as *const EventLog) };
        log.frames.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    let log_ptr = Box::into_raw(Box::new(EventLog {
        frames: std::sync::atomic::AtomicUsize::new(0),
    }));

    let c_host = CString::new("moshbox").unwrap();
    let c_client = CString::new("ThurmFFITest").unwrap();
    let mut err_ptr: *mut c_char = std::ptr::null_mut();
    let client: *mut thurm_client = unsafe {
        thurm_direct_connect_host(
            c_host.as_ptr(),
            c_client.as_ptr(),
            std::ptr::null(),
            None,
            Some(on_frame),
            log_ptr as *mut c_void,
            &mut err_ptr,
        )
    };
    assert!(
        err_ptr.is_null(),
        "unexpected connect error: {:?}",
        take_c_string(err_ptr)
    );
    assert!(!client.is_null());
    assert!(unsafe { thurm_is_direct_host(client) });
    assert_hello_omits_non_desktop_caps(client);

    // CreatePane + Subscribe + Input -> Output.
    let c_create = CString::new(
        json!({
            "CreatePane": {
                "command": null,
                "cwd": null,
                "env": [],
                "size": { "cols": 80, "rows": 24, "cell_width": 8, "cell_height": 16 },
                "agent_preset": null,
                "inherit_cwd_from": null,
                "hold": false,
                "fork_from": null
            }
        })
        .to_string(),
    )
    .unwrap();
    let created_str = take_c_string(unsafe { thurm_request(client, c_create.as_ptr()) }).unwrap();
    let created_v: Value = serde_json::from_str(&created_str).unwrap();
    let pane_id = created_v["PaneCreated"]["pane"].as_u64().unwrap();

    unsafe { thurm_subscribe(client, pane_id) };
    let c_input = CString::new(
        json!({
            "Input": { "pane": pane_id, "data": b"printf 'FFI_%s\\n' OK\r".to_vec() }
        })
        .to_string(),
    )
    .unwrap();
    let input_resp = take_c_string(unsafe { thurm_request(client, c_input.as_ptr()) }).unwrap();
    assert_eq!(input_resp, "\"Ok\"");

    let wait_deadline = Instant::now() + Duration::from_secs(6);
    let mut saw_output = false;
    while Instant::now() < wait_deadline {
        let mut info = thurm_grid_info::default();
        let mut cells: *const thurm_cell = std::ptr::null();
        if unsafe { thurm_grid_lock(client, pane_id, &mut info, &mut cells) } {
            let count = usize::from(info.cols) * usize::from(info.rows);
            let slice = unsafe { std::slice::from_raw_parts(cells, count) };
            let text: String = slice
                .iter()
                .filter_map(|c| char::from_u32(c.ch).filter(|ch| *ch != '\0'))
                .collect();
            unsafe { thurm_grid_unlock(client, pane_id) };
            if text.contains("FFI_OK") {
                saw_output = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_output, "expected shell/mosh output in FFI terminal grid");
    assert!(
        unsafe { &*log_ptr }
            .frames
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0,
        "expected thurm_frame_cb to fire"
    );

    let tracked_pid = using_mosh.then(|| {
        let p: i32 = std::fs::read_to_string(&mosh_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(pid_alive(p), "mosh-server pid {p} should be running");
        p
    });

    // Bounded thurm_disconnect_and_wait(3500) cleanly closes mosh-server within deadline.
    unsafe { thurm_direct_wake(client) };
    let t0 = Instant::now();
    unsafe { thurm_disconnect_and_wait(client, 3500) };
    assert!(t0.elapsed() < Duration::from_millis(3500));
    if let Some(pid) = tracked_pid {
        let kill_deadline = Instant::now() + Duration::from_secs(2);
        while pid_alive(pid) && Instant::now() < kill_deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !pid_alive(pid),
            "mosh-server pid {pid} still alive after thurm_disconnect_and_wait"
        );
    }

    // Non-blocking thurm_disconnect returns immediately even while a slow mosh-server CreatePane is active.
    let slow_script = dir.join("slow-ffi.sh");
    std::fs::write(&slow_script, "#!/bin/sh\nsleep 3\nexit 1\n").unwrap();
    std::fs::set_permissions(&slow_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    remote_call(json!({
        "op": "set",
        "name": "moshbox",
        "key": "transport",
        "value": "mosh_only",
    }));
    remote_call(json!({
        "op": "set",
        "name": "moshbox",
        "key": "mosh_server",
        "value": slow_script,
    }));

    let client2 = unsafe {
        thurm_direct_connect_host(
            c_host.as_ptr(),
            c_client.as_ptr(),
            std::ptr::null(),
            None,
            None,
            std::ptr::null_mut(),
            &mut err_ptr,
        )
    };
    assert!(!client2.is_null());
    let c2_bits = client2 as usize;
    let create_slow = std::thread::spawn(move || {
        let ptr = c2_bits as *mut thurm_client;
        let _ = take_c_string(unsafe { thurm_request(ptr, c_create.as_ptr()) });
    });
    std::thread::sleep(Duration::from_millis(100));
    let disc_start = Instant::now();
    unsafe { thurm_disconnect(client2) };
    assert!(
        disc_start.elapsed() < Duration::from_millis(150),
        "thurm_disconnect must be strictly non-blocking (elapsed {:?})",
        disc_start.elapsed()
    );
    let _ = create_slow.join();

    unsafe { thurm_remotes_stop() };
    drop(unsafe { Box::from_raw(log_ptr) });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_security_matrix_host_keys_proxy_identity_agent_and_manager_state() {
    let _serial = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_dir("sec-matrix");
    let _env = EnvGuard::isolate(&dir);

    let (id_pub, id_pem) = ed25519_keypair([62u8; 32]);
    let id_ok = dir.join("home/.ssh/id_ok");
    std::fs::write(&id_ok, &id_pem).unwrap();
    std::fs::set_permissions(&id_ok, std::fs::Permissions::from_mode(0o600)).unwrap();

    let id_bad = dir.join("home/.ssh/id_0644");
    std::fs::write(&id_bad, &id_pem).unwrap();
    std::fs::set_permissions(&id_bad, std::fs::Permissions::from_mode(0o644)).unwrap();

    let server = serve_with(
        &TestKey::new(72),
        Options {
            allowed_public_keys: vec![id_pub],
            ..Default::default()
        },
    );
    let base = target(&server);
    let expected_fp = base.host_keys[0].clone();

    let kh_path = dir.join("home/.ssh/known_hosts");
    std::fs::write(
        dir.join("home/.ssh/config"),
        format!(
            "Host jump-alias\n\
             \tHostName {}\n\
             \tPort {}\n\
             \tUser {}\n\
             \tProxyJump bastion\n\
             \n\
             Host revoked-alias\n\
             \tHostName {}\n\
             \tPort {}\n\
             \tUser {}\n\
             \tUserKnownHostsFile {}\n\
             \tGlobalKnownHostsFile none\n",
            base.host,
            base.port,
            base.user,
            base.host,
            base.port,
            base.user,
            kh_path.display()
        ),
    )
    .unwrap();

    // 1. ProxyJump rejected by thurm_direct_probe_host_json.
    let c_jump = CString::new("jump-alias").unwrap();
    let mut err_ptr: *mut c_char = std::ptr::null_mut();
    let probe_jump = unsafe {
        thurm_direct_probe_host_json(
            c_jump.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            &mut err_ptr,
        )
    };
    assert!(probe_jump.is_null());
    let probe_err: Value = serde_json::from_str(&take_c_string(err_ptr).unwrap()).unwrap();
    err_ptr = std::ptr::null_mut();
    assert_eq!(probe_err["kind"], "unsupported_proxy_config", "{probe_err}");

    // 2. Manager status & exclusions + host_key_changed / unknown_host_key / NeedsAttention.
    let statuses: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let statuses_ptr = Arc::into_raw(Arc::clone(&statuses)) as *mut c_void;
    extern "C" fn record_status(ctx: *mut c_void, json_ptr: *const c_char) {
        if ctx.is_null() || json_ptr.is_null() {
            return;
        }
        let log = unsafe { &*(ctx as *const Mutex<Vec<Value>>) };
        let s = unsafe { CStr::from_ptr(json_ptr) }.to_str().unwrap();
        if let Ok(v) = serde_json::from_str::<Value>(s) {
            log.lock().unwrap().push(v);
        }
    }
    unsafe { thurm_remotes_start(Some(record_status), statuses_ptr) };

    remote_call(json!({
        "op": "add_direct",
        "name": "secbox",
        "address": format!("{}@{}:{}", base.user, base.host, base.port),
        "transport": "ssh",
        "identity_file": id_ok,
    }));

    // Verify .state file uses transport = direct, Forwards & PairingHosts exclude secbox.
    let state_path = thurm_config::remote_state_path("secbox");
    let st: Value = serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(st["transport"], "direct");
    let pairing = remote_call(json!({"op": "pairing_hosts"}));
    assert!(!pairing.as_array().unwrap().iter().any(|e| e["name"] == "secbox"));
    let fwd_err = remote_call(json!({"op": "forward_open", "host": "secbox", "port": 8080}));
    assert!(
        fwd_err["error"].as_str().unwrap_or("").contains("direct host"),
        "{fwd_err}"
    );

    // Connect without host_keys -> unknown_host_key & NeedsAttention.
    let c_name = CString::new("secbox").unwrap();
    let c_client = CString::new("ThurmSecTest").unwrap();
    assert!(unsafe {
        thurm_direct_connect_host(
            c_name.as_ptr(),
            c_client.as_ptr(),
            std::ptr::null(),
            None,
            None,
            std::ptr::null_mut(),
            &mut err_ptr,
        )
    }
    .is_null());
    let err_v: Value = serde_json::from_str(&take_c_string(err_ptr).unwrap()).unwrap();
    err_ptr = std::ptr::null_mut();
    assert_eq!(err_v["kind"], "unknown_host_key", "{err_v}");

    // Global kick must NOT clear NeedsAttention; explicit kick DOES wake it.
    unsafe { thurm_remote_kick(std::ptr::null(), true) };
    let status_after_global = remote_call(json!({"op": "status"}));
    assert_eq!(status_after_global[0]["phase"], "needs_attention");
    statuses.lock().unwrap().clear();
    unsafe { thurm_remote_kick(c_name.as_ptr(), true) };
    let status_after_explicit = remote_call(json!({"op": "status"}));
    assert_eq!(status_after_explicit[0]["phase"], "connected");
    assert!(
        statuses
            .lock()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "secbox" && v["transport"] == "direct")
    );

    // Wrong pinned key -> host_key_changed.
    remote_call(json!({
        "op": "set",
        "name": "secbox",
        "key": "host_keys",
        "value": ["SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU"],
    }));
    assert!(unsafe {
        thurm_direct_connect_host(
            c_name.as_ptr(),
            c_client.as_ptr(),
            std::ptr::null(),
            None,
            None,
            std::ptr::null_mut(),
            &mut err_ptr,
        )
    }
    .is_null());
    let mismatch_v: Value = serde_json::from_str(&take_c_string(err_ptr).unwrap()).unwrap();
    err_ptr = std::ptr::null_mut();
    assert_eq!(mismatch_v["kind"], "host_key_changed", "{mismatch_v}");

    // Permissive 0o644 identity_file rejected with valid host_keys.
    remote_call(json!({
        "op": "set",
        "name": "secbox",
        "key": "host_keys",
        "value": [expected_fp],
    }));
    remote_call(json!({
        "op": "set",
        "name": "secbox",
        "key": "identity_file",
        "value": id_bad,
    }));
    assert!(unsafe {
        thurm_direct_connect_host(
            c_name.as_ptr(),
            c_client.as_ptr(),
            std::ptr::null(),
            None,
            None,
            std::ptr::null_mut(),
            &mut err_ptr,
        )
    }
    .is_null());
    let perm_v: Value = serde_json::from_str(&take_c_string(err_ptr).unwrap()).unwrap();
    err_ptr = std::ptr::null_mut();
    assert_ne!(perm_v["kind"], "unknown_host_key");
    assert!(
        perm_v["message"].as_str().unwrap_or("").contains("0600")
            || perm_v["kind"] == "auth_failed"
            || perm_v["kind"] == "failed",
        "{perm_v}"
    );

    // Unsafe 0o666 agent socket under 0o777 dir fails closed with unsafe_agent_socket.
    let world_dir = dir.join("world");
    std::fs::create_dir_all(&world_dir).unwrap();
    std::fs::set_permissions(&world_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let bad_sock = world_dir.join("agent.sock");
    let _l = UnixListener::bind(&bad_sock).unwrap();
    std::fs::set_permissions(&bad_sock, std::fs::Permissions::from_mode(0o666)).unwrap();
    unsafe { std::env::set_var("SSH_AUTH_SOCK", &bad_sock) };
    remote_call(json!({
        "op": "set",
        "name": "secbox",
        "key": "identity_file",
        "value": id_ok,
    }));
    assert!(unsafe {
        thurm_direct_connect_host(
            c_name.as_ptr(),
            c_client.as_ptr(),
            std::ptr::null(),
            None,
            None,
            std::ptr::null_mut(),
            &mut err_ptr,
        )
    }
    .is_null());
    let sock_v: Value = serde_json::from_str(&take_c_string(err_ptr).unwrap()).unwrap();
    assert_eq!(sock_v["kind"], "unsafe_agent_socket", "{sock_v}");

    unsafe { thurm_remotes_stop() };
    assert!(!state_path.exists());
    drop(unsafe { Arc::from_raw(statuses_ptr as *const Mutex<Vec<Value>>) });
    let _ = std::fs::remove_dir_all(&dir);
}
