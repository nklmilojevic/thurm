//! Cross-platform (desktop + mobile) Iroh peer-to-peer QUIC FFI lifecycle helpers.
//!
//! Manages the process-wide FFI [`IrohClient`] used by mobile (`thurm_iroh_connect`), seed
//! generation (`thurm_iroh_generate_seed`), network path change notifications
//! (`thurm_iroh_network_change`), peer disconnect (`thurm_iroh_disconnect_peer`), and desktop
//! client EndpointId lookup (`thurm_iroh_client_endpoint_id`).

use std::ffi::c_char;
use std::str::FromStr as _;
use std::sync::OnceLock;

use parking_lot::Mutex;
use thurm_iroh::{IrohClient, IrohClientConfig, PeerId, SecretKey};
use zeroize::Zeroizing;

use crate::{into_c, opt_str};

static IROH_INIT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static IROH_CLIENT: OnceLock<Mutex<Option<IrohClient>>> = OnceLock::new();

fn init_lock() -> &'static Mutex<()> {
    IROH_INIT_LOCK.get_or_init(|| Mutex::new(()))
}

fn client_slot() -> &'static Mutex<Option<IrohClient>> {
    IROH_CLIENT.get_or_init(|| Mutex::new(None))
}

#[cfg(feature = "mobile")]
pub(crate) fn current_client() -> Option<IrohClient> {
    client_slot().lock().clone()
}

fn set_err(err: *mut *mut c_char, msg: String) {
    if !err.is_null() {
        unsafe { *err = into_c(msg) };
    }
}

fn clear_out_ptr(ptr: *mut *mut c_char) {
    if !ptr.is_null() {
        unsafe { *ptr = std::ptr::null_mut() };
    }
}

fn init_with_key(sk: SecretKey, disable_relay: bool) -> Result<PeerId, String> {
    let expected = PeerId::from_inner(sk.public());
    let _init_guard = init_lock().lock();
    if let Some(existing) = client_slot().lock().as_ref()
        && existing.endpoint_id() == expected
        && !existing.is_closed()
    {
        return Ok(expected);
    }
    let client = if disable_relay {
        IrohClient::start_with_config(IrohClientConfig {
            secret_key: sk,
            relay_url: None,
            discovery: false,
            disable_relay: true,
        })
    } else {
        IrohClient::start(sk, None, true)
    }
    .map_err(|e| format!("failed to start iroh client: {e}"))?;
    let previous = client_slot().lock().replace(client);
    if let Some(old) = previous {
        old.shutdown();
    }
    Ok(expected)
}

#[cfg(all(test, feature = "mobile"))]
pub(crate) fn init_offline_for_test(sk: SecretKey) -> Result<PeerId, String> {
    init_with_key(sk, true)
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    let _init_guard = init_lock().lock();
    let previous = client_slot().lock().take();
    if let Some(old) = previous {
        old.shutdown();
    }
}

#[cfg(test)]
pub(crate) fn test_serial_lock() -> &'static Mutex<()> {
    static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    TEST_LOCK.get_or_init(|| Mutex::new(()))
}

/// Generates a fresh 32-byte Ed25519 secret key seed into `out_seed_32`.
/// Returns `false` if `out_seed_32` is NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_iroh_generate_seed(out_seed_32: *mut u8) -> bool {
    if out_seed_32.is_null() {
        return false;
    }
    let sk = thurm_iroh::generate_secret_key();
    let raw = Zeroizing::new(sk.to_bytes());
    unsafe { std::ptr::copy_nonoverlapping(raw.as_ptr(), out_seed_32, raw.len()) };
    true
}

/// Initializes (or reuses if already initialized with the same seed) the process-wide Iroh client
/// endpoint backed by the 32-byte Ed25519 seed `seed_32`.
///
/// On success, writes the canonical 64-character lowercase hex EndpointId to `*out_endpoint_id`
/// (if non-NULL; free with [`crate::thurm_string_free`]) and returns `true`.
/// On failure, writes a UTF-8 error message to `*err` (if non-NULL; free with
/// [`crate::thurm_string_free`]) and returns `false`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_iroh_init(
    seed_32: *const u8,
    seed_len: usize,
    out_endpoint_id: *mut *mut c_char,
    err: *mut *mut c_char,
) -> bool {
    clear_out_ptr(out_endpoint_id);
    clear_out_ptr(err);
    if seed_32.is_null() || seed_len != 32 {
        set_err(err, "iroh seed must be a non-null 32-byte buffer".into());
        return false;
    }
    let mut seed = Zeroizing::new([0u8; 32]);
    let src = unsafe { std::slice::from_raw_parts(seed_32, seed_len) };
    seed.copy_from_slice(src);
    let sk = match thurm_iroh::secret_key_from_bytes(*seed) {
        Ok(sk) => sk,
        Err(e) => {
            set_err(err, e.to_string());
            return false;
        }
    };
    match init_with_key(sk, false) {
        Ok(peer_id) => {
            if !out_endpoint_id.is_null() {
                unsafe { *out_endpoint_id = into_c(peer_id.to_string()) };
            }
            true
        }
        Err(e) => {
            set_err(err, e);
            false
        }
    }
}

/// Explicitly shuts down and removes the seed-initialized FFI Iroh client endpoint so the next
/// [`thurm_iroh_init`] binds fresh UDP sockets, relay connections, and DNS state (e.g., across
/// mobile app background suspension or recovery from wedged sockets). This closes all streams on
/// that endpoint, including active sessions, port forwards, and file transfers; existing handles
/// do not switch endpoints and callers must reinitialize and reconnect to resume. Does not affect
/// `thurm-remote`'s separate desktop workspace pool. Idempotent; call off the UI main thread.
#[unsafe(no_mangle)]
pub extern "C" fn thurm_iroh_shutdown() {
    let _init_guard = init_lock().lock();
    let previous = client_slot().lock().take();
    if let Some(old) = previous {
        old.shutdown();
    }
}

/// Notifies active Iroh client endpoints (both mobile FFI client and, on desktop, `thurm-remote`'s
/// shared client) that the host network path changed (wake from sleep or interface switch).
#[unsafe(no_mangle)]
pub extern "C" fn thurm_iroh_network_change() {
    let client = client_slot().lock().clone();
    if let Some(client) = client {
        client.network_change();
    }
    #[cfg(feature = "desktop")]
    thurm_remote::iroh::notify_iroh_network_change();
}

/// Closes and evicts the seed-initialized FFI client's pooled connection to `endpoint_id`.
/// Does not affect `thurm-remote`'s separate desktop workspace pool.
/// Invalid or NULL `endpoint_id` values are ignored safely.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_iroh_disconnect_peer(endpoint_id: *const c_char) {
    let Some(raw) = (unsafe { opt_str(endpoint_id) }) else {
        return;
    };
    let Ok(peer_id) = PeerId::from_str(raw) else {
        return;
    };
    let client = client_slot().lock().clone();
    if let Some(client) = client {
        client.disconnect_peer(&peer_id);
    }
}

/// Detaches the seed-initialized FFI client's pooled connection slot for `endpoint_id` without
/// closing active QUIC streams, so existing streams stay alive while subsequent dials establish a
/// fresh connection (e.g., with an updated relay hint).
/// Does not affect `thurm-remote`'s separate desktop workspace pool.
/// Invalid or NULL `endpoint_id` values are ignored safely.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_iroh_detach_peer(endpoint_id: *const c_char) {
    let Some(raw) = (unsafe { opt_str(endpoint_id) }) else {
        return;
    };
    let Ok(peer_id) = PeerId::from_str(raw) else {
        return;
    };
    let client = client_slot().lock().clone();
    if let Some(client) = client {
        client.detach_peer(&peer_id);
    }
}

/// Returns the local Iroh client's canonical 64-character lowercase hex EndpointId (free with
/// [`crate::thurm_string_free`]), or NULL with `*err` set on failure.
///
/// On desktop (`desktop` feature), reads or creates `<config_dir>/iroh-client.key` (`0o600`).
/// On mobile-only builds, returns the EndpointId of the client initialized via `thurm_iroh_init`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thurm_iroh_client_endpoint_id(err: *mut *mut c_char) -> *mut c_char {
    clear_out_ptr(err);
    #[cfg(feature = "desktop")]
    {
        match thurm_remote::iroh::iroh_client_endpoint_id() {
            Ok(id) => into_c(id),
            Err(e) => {
                set_err(err, e);
                std::ptr::null_mut()
            }
        }
    }
    #[cfg(not(feature = "desktop"))]
    {
        let client = client_slot().lock().clone();
        match client {
            Some(c) => into_c(c.endpoint_id().to_string()),
            None => {
                set_err(err, "iroh client is not initialized".into());
                std::ptr::null_mut()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    fn take_c_string(ptr: *mut c_char) -> String {
        assert!(!ptr.is_null());
        let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        unsafe { crate::thurm_string_free(ptr) };
        s
    }

    #[test]
    fn generate_seed_rejects_null_and_writes_valid_seed() {
        assert!(!unsafe { thurm_iroh_generate_seed(std::ptr::null_mut()) });

        let mut seed = std::mem::MaybeUninit::<[u8; 32]>::uninit();
        assert!(unsafe { thurm_iroh_generate_seed(seed.as_mut_ptr().cast::<u8>()) });
        let seed = unsafe { seed.assume_init() };
        assert!(seed.iter().any(|&b| b != 0), "generated seed must be non-zero");
        assert!(thurm_iroh::secret_key_from_bytes(seed).is_ok());
    }

    #[test]
    fn init_fails_closed_on_null_bad_len_and_all_zero_seed() {
        let _guard = test_serial_lock().lock();
        reset_for_test();

        let mut out_id: *mut c_char = std::ptr::null_mut();
        let mut err: *mut c_char = std::ptr::null_mut();

        assert!(!unsafe { thurm_iroh_init(std::ptr::null(), 32, &mut out_id, &mut err) });
        assert!(out_id.is_null());
        let msg = take_c_string(err);
        assert!(msg.contains("32-byte"), "{msg}");

        let short = [1u8; 16];
        err = std::ptr::null_mut();
        assert!(!unsafe { thurm_iroh_init(short.as_ptr(), short.len(), &mut out_id, &mut err) });
        assert!(out_id.is_null());
        let _ = take_c_string(err);

        let zeros = [0u8; 32];
        err = std::ptr::null_mut();
        assert!(!unsafe { thurm_iroh_init(zeros.as_ptr(), zeros.len(), &mut out_id, &mut err) });
        assert!(out_id.is_null());
        let msg = take_c_string(err);
        assert!(msg.contains("zero"), "{msg}");

        reset_for_test();
    }

    #[test]
    fn init_is_idempotent_and_returns_canonical_hex_id() {
        let _guard = test_serial_lock().lock();
        reset_for_test();

        let mut seed = [0u8; 32];
        assert!(unsafe { thurm_iroh_generate_seed(seed.as_mut_ptr()) });

        let mut id1: *mut c_char = std::ptr::null_mut();
        let mut err: *mut c_char = std::ptr::null_mut();
        assert!(unsafe { thurm_iroh_init(seed.as_ptr(), 32, &mut id1, &mut err) });
        assert!(err.is_null());
        let first = take_c_string(id1);
        assert_eq!(first.len(), 64);
        assert!(thurm_config::validate_iroh_endpoint_id(&first).is_ok());

        // Establish a live loopback connection using the original client before re-initializing.
        let original_client = client_slot()
            .lock()
            .clone()
            .expect("client initialized");
        let client_peer = original_client.endpoint_id();
        let server_sk = thurm_iroh::generate_secret_key();
        let (server, accept_stream) = thurm_iroh::IrohServerHandle::start(
            thurm_iroh::IrohServerConfig {
                secret_key: server_sk,
                relay_url: None,
                discovery: false,
                disable_relay: true,
                initial_peers: vec![thurm_iroh::PeerMeta {
                    id: client_peer,
                    name: Some("test-client".into()),
                    source: thurm_iroh::PeerSource::Paired,
                }],
            },
        )
        .expect("start loopback server");
        let direct_addrs: Vec<std::net::SocketAddr> =
            server.addr().ip_addrs().copied().collect();
        let target = thurm_iroh::IrohTarget::new(server.endpoint_id(), None)
            .expect("valid target")
            .with_direct_addrs(direct_addrs);
        let server_thread = std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            let mut stream = accept_stream.accept().expect("accept loopback stream");
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).expect("read ping");
            assert_eq!(&buf, b"ping");
            stream.write_all(b"pong").expect("write pong");
            stream.flush().expect("flush pong");
            // Keep stream open until client finishes post-reinit check.
            stream.read_exact(&mut buf).expect("read ping2");
            assert_eq!(&buf, b"more");
            stream.write_all(b"good").expect("write good");
            stream.flush().expect("flush good");
        });
        let mut live_stream = original_client
            .open_stream(&target, std::time::Duration::from_secs(5))
            .expect("open loopback stream before reinit");
        {
            use std::io::{Read as _, Write as _};
            live_stream.write_all(b"ping").unwrap();
            live_stream.flush().unwrap();
            let mut resp = [0u8; 4];
            live_stream.read_exact(&mut resp).unwrap();
            assert_eq!(&resp, b"pong");
        }

        // Calling again with the same seed must reuse the existing client endpoint without
        // shutting it down or interrupting established connections.
        let mut id2: *mut c_char = std::ptr::null_mut();
        assert!(unsafe { thurm_iroh_init(seed.as_ptr(), 32, &mut id2, &mut err) });
        assert!(err.is_null());
        let second = take_c_string(id2);
        assert_eq!(first, second);
        {
            use std::io::{Read as _, Write as _};
            live_stream.write_all(b"more").expect("existing stream stays alive after same-seed reinit");
            live_stream.flush().unwrap();
            let mut resp = [0u8; 4];
            live_stream.read_exact(&mut resp).expect("existing stream still receives after same-seed reinit");
            assert_eq!(&resp, b"good");
        }
        drop(live_stream);
        server_thread.join().expect("server thread finished");
        server.shutdown();

        // Network change, detach peer, and disconnect peer on null/invalid/valid IDs do not panic.
        thurm_iroh_network_change();
        unsafe {
            thurm_iroh_detach_peer(std::ptr::null());
            thurm_iroh_disconnect_peer(std::ptr::null());
            let bad = std::ffi::CString::new("not-a-peer-id").unwrap();
            thurm_iroh_detach_peer(bad.as_ptr());
            thurm_iroh_disconnect_peer(bad.as_ptr());
            let good = std::ffi::CString::new(first.clone()).unwrap();
            thurm_iroh_detach_peer(good.as_ptr());
            thurm_iroh_disconnect_peer(good.as_ptr());
        }

        reset_for_test();
    }

    #[test]
    fn detach_peer_keeps_existing_stream_alive_while_evicting_pool_slot() {
        let _guard = test_serial_lock().lock();
        reset_for_test();

        // Calling detach before init is a safe no-op.
        unsafe {
            thurm_iroh_detach_peer(std::ptr::null());
        }

        let mut seed = [0u8; 32];
        assert!(unsafe { thurm_iroh_generate_seed(seed.as_mut_ptr()) });
        let mut id_ptr: *mut c_char = std::ptr::null_mut();
        let mut err: *mut c_char = std::ptr::null_mut();
        assert!(unsafe { thurm_iroh_init(seed.as_ptr(), 32, &mut id_ptr, &mut err) });
        assert!(err.is_null());
        let _ = take_c_string(id_ptr);

        let client = client_slot().lock().clone().expect("client initialized");
        let client_peer = client.endpoint_id();
        let server_sk = thurm_iroh::generate_secret_key();
        let (server, accept_stream) = thurm_iroh::IrohServerHandle::start(
            thurm_iroh::IrohServerConfig {
                secret_key: server_sk,
                relay_url: None,
                discovery: false,
                disable_relay: true,
                initial_peers: vec![thurm_iroh::PeerMeta {
                    id: client_peer,
                    name: Some("detach-test".into()),
                    source: thurm_iroh::PeerSource::Paired,
                }],
            },
        )
        .expect("start loopback server");
        let server_id_str = server.endpoint_id().to_string();
        let direct_addrs: Vec<std::net::SocketAddr> =
            server.addr().ip_addrs().copied().collect();
        let target = thurm_iroh::IrohTarget::new(server.endpoint_id(), None)
            .expect("valid target")
            .with_direct_addrs(direct_addrs);

        let server_thread = std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            let mut s1 = accept_stream.accept().expect("accept stream 1");
            let mut buf = [0u8; 4];
            s1.read_exact(&mut buf).expect("read ping1");
            assert_eq!(&buf, b"one1");
            s1.write_all(b"ack1").expect("write ack1");
            s1.flush().expect("flush ack1");

            // After detach, a second stream is opened while s1 remains alive.
            let mut s2 = accept_stream.accept().expect("accept stream 2");
            s2.read_exact(&mut buf).expect("read ping2");
            assert_eq!(&buf, b"two2");
            s2.write_all(b"ack2").expect("write ack2");
            s2.flush().expect("flush ack2");

            // s1 must still be able to exchange data after detach.
            s1.read_exact(&mut buf).expect("read s1 after detach");
            assert_eq!(&buf, b"live");
            s1.write_all(b"good").expect("write s1 after detach");
            s1.flush().expect("flush s1 after detach");
        });

        use std::io::{Read as _, Write as _};
        let mut s1 = client
            .open_stream(&target, std::time::Duration::from_secs(5))
            .expect("open stream 1");
        s1.write_all(b"one1").unwrap();
        s1.flush().unwrap();
        let mut resp = [0u8; 4];
        s1.read_exact(&mut resp).unwrap();
        assert_eq!(&resp, b"ack1");

        // Detach the pooled peer slot via FFI.
        let c_server_id = std::ffi::CString::new(server_id_str).unwrap();
        unsafe { thurm_iroh_detach_peer(c_server_id.as_ptr()) };

        // Opening a fresh stream succeeds on a new connection while s1 stays open.
        let mut s2 = client
            .open_stream(&target, std::time::Duration::from_secs(5))
            .expect("open stream 2 after detach");
        s2.write_all(b"two2").unwrap();
        s2.flush().unwrap();
        s2.read_exact(&mut resp).unwrap();
        assert_eq!(&resp, b"ack2");
        drop(s2);

        // Original stream s1 is still alive!
        s1.write_all(b"live")
            .expect("existing stream stays alive after thurm_iroh_detach_peer");
        s1.flush().unwrap();
        s1.read_exact(&mut resp)
            .expect("existing stream still receives after thurm_iroh_detach_peer");
        assert_eq!(&resp, b"good");

        drop(s1);
        server_thread.join().expect("server thread finished");
        server.shutdown();
        reset_for_test();
    }

    #[test]
    fn shutdown_is_idempotent_and_reinit_replaces_closed_client() {
        let _guard = test_serial_lock().lock();
        reset_for_test();

        // Safe before initialization.
        thurm_iroh_shutdown();

        let mut seed = [0u8; 32];
        assert!(unsafe { thurm_iroh_generate_seed(seed.as_mut_ptr()) });
        let mut id1: *mut c_char = std::ptr::null_mut();
        let mut err: *mut c_char = std::ptr::null_mut();
        assert!(unsafe { thurm_iroh_init(seed.as_ptr(), 32, &mut id1, &mut err) });
        assert!(err.is_null());
        let first_id = take_c_string(id1);

        let first_client = client_slot().lock().clone().expect("initialized client");
        assert!(!first_client.is_closed());

        // Shutting down marks the old client closed and clears the global slot.
        thurm_iroh_shutdown();
        assert!(first_client.is_closed());
        assert!(client_slot().lock().is_none());
        // Calling shutdown a second time is an idempotent no-op.
        thurm_iroh_shutdown();

        // Re-initializing with the same seed creates a brand-new live client.
        let mut id2: *mut c_char = std::ptr::null_mut();
        assert!(unsafe { thurm_iroh_init(seed.as_ptr(), 32, &mut id2, &mut err) });
        assert!(err.is_null());
        assert_eq!(take_c_string(id2), first_id);
        let second_client = client_slot().lock().clone().expect("reinitialized client");
        assert!(!second_client.is_closed());

        // If the active client closes externally, `thurm_iroh_init` replaces it instead of
        // reusing the closed endpoint.
        second_client.shutdown();
        assert!(second_client.is_closed());
        let mut id3: *mut c_char = std::ptr::null_mut();
        assert!(unsafe { thurm_iroh_init(seed.as_ptr(), 32, &mut id3, &mut err) });
        assert!(err.is_null());
        assert_eq!(take_c_string(id3), first_id);
        let third_client = client_slot().lock().clone().expect("replaced closed client");
        assert!(!third_client.is_closed());

        reset_for_test();
    }
}
