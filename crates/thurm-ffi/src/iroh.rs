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
    let dst = unsafe { std::slice::from_raw_parts_mut(out_seed_32, 32) };
    dst.copy_from_slice(&*raw);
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

/// Drops and closes any pooled Iroh connection to `endpoint_id` on the process-wide FFI client.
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

        let mut seed = [0u8; 32];
        assert!(unsafe { thurm_iroh_generate_seed(seed.as_mut_ptr()) });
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

        // Calling again with the same seed reuses the client and returns the exact same ID.
        let mut id2: *mut c_char = std::ptr::null_mut();
        assert!(unsafe { thurm_iroh_init(seed.as_ptr(), 32, &mut id2, &mut err) });
        assert!(err.is_null());
        let second = take_c_string(id2);
        assert_eq!(first, second);

        // Network change and disconnect peer on null/invalid/valid IDs do not panic.
        thurm_iroh_network_change();
        unsafe {
            thurm_iroh_disconnect_peer(std::ptr::null());
            let bad = std::ffi::CString::new("not-a-peer-id").unwrap();
            thurm_iroh_disconnect_peer(bad.as_ptr());
            let good = std::ffi::CString::new(first.clone()).unwrap();
            thurm_iroh_disconnect_peer(good.as_ptr());
        }

        reset_for_test();
    }
}
