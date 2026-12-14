//! AES-256-GCM sealed scrollback files:
//!
//! - [`SealStore`] (v1): ephemeral RAM-only key in `<state_dir>/suspend` for idle scrollback
//!   suspension. After a crash or reboot, the key is gone forever and [`SealStore::sweep_stale_files`]
//!   unlinks any orphaned files.
//! - [`PersistentSealStore`] (v2): opt-in cross-reboot encrypted scrollback in
//!   `<state_dir>/scrollback-sealed` backed by [`KeyringBackend`] (`MacOsKeychain` on macOS,
//!   `FileKeyring` in `resume_key_dir()` outside `<state_dir>` elsewhere). Derives a unique
//!   per-file 256-bit key via HMAC-SHA256 from `file_id`, `created_at`, and `expires_at`, uses
//!   a random non-zero 64-bit `nonce_salt` + 32-bit `chunk_index`, and binds all header fields +
//!   TTL metadata into GCM AAD.
//!
//! All directory and file opens strictly enforce `O_NOFOLLOW`, `O_CREAT | O_EXCL`, `0o700` dirs,
//! `0o600` regular files, `st_uid == geteuid()`, `(st_mode & 0o077) == 0`, `st_nlink == 1`,
//! `flock`, `fsync`, and standard `read`/`write` (never `mmap`).

use std::collections::HashSet;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering, compiler_fence};

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use hmac::{Hmac, KeyInit as HmacKeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::persist::SealedScrollbackHandle;

const MAGIC: &[u8; 8] = b"THURMSUS";
const VERSION: u32 = 1;
const VERSION_V2: u32 = 2;
const KEY_LEN: usize = 32;
pub(crate) const FILE_ID_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const FILE_SEQ_LEN: usize = 8;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = MAGIC.len() + 4 + FILE_ID_LEN + FILE_SEQ_LEN;
const AAD_LEN: usize = MAGIC.len() + 4 + 8 + FILE_ID_LEN + 8 + 1;
const HEADER_V2_LEN: usize = 56;
const AAD_V2_LEN: usize = 73;
const CHUNK_PLAIN_CAP: usize = 64 * 1024;
const MAX_CHUNKS: u64 = 1_048_576;
const PERSIST_SUBDIR: &str = "scrollback-sealed";
const PERSIST_MASTER_PURPOSE: &[u8] = b"thurm-scrollback-persist-v1";
const PERSIST_FILE_KEY_PURPOSE: &[u8] = b"thurm-scrollback-file-key-v2";
const MAX_FUTURE_CREATED_SKEW_SECS: u64 = 300;

pub(crate) const DEFAULT_MAX_SEALED_FILE_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_PLAIN_BYTES: usize = 128 * 1024 * 1024;

/// Metadata returned when sealing a pane's scrollback to [`SealStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SealedFile {
    pub(crate) file_name: String,
    pub(crate) file_id: [u8; FILE_ID_LEN],
    pub(crate) sealed_bytes: u64,
}

/// 256-bit key material kept in memory and zeroized on drop.
pub(crate) struct SealKey([u8; KEY_LEN]);

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

impl SealKey {
    pub(crate) fn generate() -> io::Result<Self> {
        let mut key = Self([0u8; KEY_LEN]);
        read_random(&mut key.0)?;
        Ok(key)
    }

    pub(crate) fn from_slice(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() != KEY_LEN {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("invalid key length {} (expected {KEY_LEN})", bytes.len()),
            ));
        }
        let mut key = Self([0u8; KEY_LEN]);
        key.0.copy_from_slice(bytes);
        Ok(key)
    }

    #[cfg(test)]
    pub(crate) fn clone_key(&self) -> Self {
        let mut key = Self([0u8; KEY_LEN]);
        key.0.copy_from_slice(&self.0);
        key
    }
}

impl Drop for SealKey {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

impl std::fmt::Debug for SealKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SealKey").field(&"[REDACTED]").finish()
    }
}

/// Structured error details attached to `io::Error` by [`KeyringBackend`] implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeyringError {
    Locked(i32),
    AuthFailed(i32),
}

impl std::fmt::Display for KeyringError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Locked(code) => write!(f, "keyring locked / interaction not allowed ({code})"),
            Self::AuthFailed(code) => write!(f, "keyring authentication failed ({code})"),
        }
    }
}

impl std::error::Error for KeyringError {}

pub(crate) trait KeyringBackend: Send + Sync {
    fn load_or_create_key(&self, account: &str) -> io::Result<SealKey>;
    fn load_key(&self, account: &str) -> io::Result<Option<SealKey>>;
    #[allow(dead_code)]
    fn delete_key(&self, account: &str) -> io::Result<()>;
}

/// Derives a deterministic non-secret account label scoped to `state_dir`, canonicalizing
/// existing path prefixes so symlinked ancestors (e.g. `/tmp` -> `/private/tmp`) produce the
/// same identifier before and after `state_dir` is created.
pub(crate) fn persistent_keyring_account(state_dir: &Path) -> String {
    let resolved = resolve_existing_path(state_dir).unwrap_or_else(|| state_dir.to_path_buf());
    format!("v1:{}", sha256_hex(resolved.as_os_str().as_bytes()))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn resolve_existing_path(path: &Path) -> Option<PathBuf> {
    let mut abs = std::env::current_dir().unwrap_or_default();
    abs.push(path);
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => continue,
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
        match std::fs::canonicalize(&out) {
            Ok(real) => out = real,
            Err(_) if std::fs::symlink_metadata(&out).is_err() => {}
            Err(_) => return None,
        }
    }
    Some(out)
}

#[cfg(target_os = "macos")]
pub(crate) struct MacOsKeychain;

#[cfg(target_os = "macos")]
mod macos_keychain {
    use super::*;
    use std::ffi::c_void;

    const SERVICE_NAME: &str = "com.thurm.daemon.scrollback";
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const ERR_SEC_SUCCESS: i32 = 0;
    const ERR_SEC_AUTH_FAILED: i32 = -25293;
    const ERR_SEC_DUPLICATE_ITEM: i32 = -25299;
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
    const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFDataRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFTypeID = usize;
    type CFIndex = isize;
    type OSStatus = i32;

    #[repr(C)]
    struct CfOpaque([u8; 0]);

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFAllocatorDefault: CFAllocatorRef;
        static kCFBooleanTrue: CFBooleanRef;
        static kCFBooleanFalse: CFBooleanRef;
        static kCFTypeDictionaryKeyCallBacks: CfOpaque;
        static kCFTypeDictionaryValueCallBacks: CfOpaque;

        fn CFRelease(cf: CFTypeRef);
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: CFIndex,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFDataCreate(alloc: CFAllocatorRef, bytes: *const u8, length: CFIndex) -> CFDataRef;
        fn CFDataGetTypeID() -> CFTypeID;
        fn CFDataGetLength(the_data: CFDataRef) -> CFIndex;
        fn CFDataGetBytePtr(the_data: CFDataRef) -> *const u8;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: CFIndex,
            key_callbacks: *const CfOpaque,
            value_callbacks: *const CfOpaque,
        ) -> CFDictionaryRef;
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecClass: CFStringRef;
        static kSecClassGenericPassword: CFStringRef;
        static kSecAttrService: CFStringRef;
        static kSecAttrAccount: CFStringRef;
        static kSecAttrAccessible: CFStringRef;
        static kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly: CFStringRef;
        static kSecAttrSynchronizable: CFStringRef;
        static kSecValueData: CFStringRef;
        static kSecReturnData: CFStringRef;
        static kSecMatchLimit: CFStringRef;
        static kSecMatchLimitOne: CFStringRef;

        fn SecItemAdd(attributes: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
        fn SecItemCopyMatching(query: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
        fn SecItemDelete(query: CFDictionaryRef) -> OSStatus;
    }

    struct CfRef(CFTypeRef);

    impl CfRef {
        unsafe fn from_raw(ptr: CFTypeRef) -> io::Result<Self> {
            if ptr.is_null() {
                return Err(io::Error::other("CoreFoundation allocation returned null"));
            }
            Ok(Self(ptr))
        }

        fn as_ptr(&self) -> CFTypeRef {
            self.0
        }
    }

    impl Drop for CfRef {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_string(s: &str) -> io::Result<CfRef> {
        let len = CFIndex::try_from(s.len())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "string too long for CFString"))?;
        let ptr = unsafe {
            CFStringCreateWithBytes(
                kCFAllocatorDefault,
                s.as_ptr(),
                len,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        unsafe { CfRef::from_raw(ptr) }
    }

    fn cf_data(bytes: &[u8]) -> io::Result<CfRef> {
        let len = CFIndex::try_from(bytes.len())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "buffer too long for CFData"))?;
        let ptr = unsafe { CFDataCreate(kCFAllocatorDefault, bytes.as_ptr(), len) };
        unsafe { CfRef::from_raw(ptr) }
    }

    fn cf_dict(pairs: &[(*const c_void, *const c_void)]) -> io::Result<CfRef> {
        let mut keys = Vec::with_capacity(pairs.len());
        let mut vals = Vec::with_capacity(pairs.len());
        for &(k, v) in pairs {
            keys.push(k);
            vals.push(v);
        }
        let count = CFIndex::try_from(pairs.len())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "dict too large"))?;
        let ptr = unsafe {
            CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                vals.as_ptr(),
                count,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        };
        unsafe { CfRef::from_raw(ptr) }
    }

    fn map_sec_status(status: OSStatus, op: &str) -> io::Error {
        match status {
            ERR_SEC_INTERACTION_NOT_ALLOWED => {
                io::Error::new(ErrorKind::PermissionDenied, KeyringError::Locked(status))
            }
            ERR_SEC_AUTH_FAILED => {
                io::Error::new(ErrorKind::PermissionDenied, KeyringError::AuthFailed(status))
            }
            ERR_SEC_ITEM_NOT_FOUND => io::Error::new(
                ErrorKind::NotFound,
                format!("keychain item not found during {op}"),
            ),
            _ => io::Error::other(format!("keychain {op} failed (OSStatus {status})")),
        }
    }

    impl KeyringBackend for MacOsKeychain {
        fn load_or_create_key(&self, account: &str) -> io::Result<SealKey> {
            if let Some(existing) = self.load_key(account)? {
                return Ok(existing);
            }
            let key = SealKey::generate()?;
            let service_cf = cf_string(SERVICE_NAME)?;
            let account_cf = cf_string(account)?;
            let value_cf = cf_data(&key.0)?;
            let attrs = unsafe {
                cf_dict(&[
                    (kSecClass, kSecClassGenericPassword),
                    (kSecAttrService, service_cf.as_ptr()),
                    (kSecAttrAccount, account_cf.as_ptr()),
                    (
                        kSecAttrAccessible,
                        kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
                    ),
                    (kSecAttrSynchronizable, kCFBooleanFalse),
                    (kSecValueData, value_cf.as_ptr()),
                ])?
            };
            let status = unsafe { SecItemAdd(attrs.as_ptr(), std::ptr::null_mut()) };
            match status {
                ERR_SEC_SUCCESS => Ok(key),
                ERR_SEC_DUPLICATE_ITEM => self.load_key(account)?.ok_or_else(|| {
                    io::Error::new(
                        ErrorKind::NotFound,
                        "keychain item missing after duplicate-item status",
                    )
                }),
                other => Err(map_sec_status(other, "SecItemAdd")),
            }
        }

        fn load_key(&self, account: &str) -> io::Result<Option<SealKey>> {
            let service_cf = cf_string(SERVICE_NAME)?;
            let account_cf = cf_string(account)?;
            let query = unsafe {
                cf_dict(&[
                    (kSecClass, kSecClassGenericPassword),
                    (kSecAttrService, service_cf.as_ptr()),
                    (kSecAttrAccount, account_cf.as_ptr()),
                    (kSecAttrSynchronizable, kCFBooleanFalse),
                    (kSecReturnData, kCFBooleanTrue),
                    (kSecMatchLimit, kSecMatchLimitOne),
                ])?
            };
            let mut result_ptr: CFTypeRef = std::ptr::null();
            let status = unsafe { SecItemCopyMatching(query.as_ptr(), &mut result_ptr) };
            match status {
                ERR_SEC_SUCCESS => {
                    let result = unsafe { CfRef::from_raw(result_ptr)? };
                    let type_id = unsafe { CFGetTypeID(result.as_ptr()) };
                    if type_id != unsafe { CFDataGetTypeID() } {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "keychain item has unexpected CoreFoundation type",
                        ));
                    }
                    let len = unsafe { CFDataGetLength(result.as_ptr()) };
                    if len != KEY_LEN as CFIndex {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            format!("keychain item has invalid length {len}"),
                        ));
                    }
                    let ptr = unsafe { CFDataGetBytePtr(result.as_ptr()) };
                    if ptr.is_null() {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "keychain item data pointer is null",
                        ));
                    }
                    let bytes = unsafe { std::slice::from_raw_parts(ptr, KEY_LEN) };
                    SealKey::from_slice(bytes).map(Some)
                }
                ERR_SEC_ITEM_NOT_FOUND => Ok(None),
                other => Err(map_sec_status(other, "SecItemCopyMatching")),
            }
        }

        fn delete_key(&self, account: &str) -> io::Result<()> {
            let service_cf = cf_string(SERVICE_NAME)?;
            let account_cf = cf_string(account)?;
            let query = unsafe {
                cf_dict(&[
                    (kSecClass, kSecClassGenericPassword),
                    (kSecAttrService, service_cf.as_ptr()),
                    (kSecAttrAccount, account_cf.as_ptr()),
                    (kSecAttrSynchronizable, kCFBooleanFalse),
                ])?
            };
            let status = unsafe { SecItemDelete(query.as_ptr()) };
            match status {
                ERR_SEC_SUCCESS | ERR_SEC_ITEM_NOT_FOUND => Ok(()),
                other => Err(map_sec_status(other, "SecItemDelete")),
            }
        }
    }
}

#[cfg(any(not(target_os = "macos"), test))]
pub(crate) struct FileKeyring {
    key_dir: PathBuf,
}

#[cfg(any(not(target_os = "macos"), test))]
impl FileKeyring {
    pub(crate) fn new(key_dir: PathBuf) -> Self {
        Self { key_dir }
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn from_default_dir() -> io::Result<Self> {
        let dir = thurm_config::resume_key_dir()
            .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
        Ok(Self::new(dir))
    }

    fn key_filenames(account: &str) -> io::Result<(String, String)> {
        let account_hex = match account.strip_prefix("v1:") {
            Some(hex) if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) => {
                hex.to_ascii_lowercase()
            }
            _ => sha256_hex(account.as_bytes()),
        };
        let key_name = format!("scrollback-persist-{account_hex}.key");
        let lock_name = format!("scrollback-persist-{account_hex}.lock");
        validate_rel_filename(&key_name)?;
        validate_rel_filename(&lock_name)?;
        Ok((key_name, lock_name))
    }

    fn open_private_dir_fd(&self) -> io::Result<OwnedFd> {
        private_dir_walk(&self.key_dir, false)
    }

    fn ensure_private_dir_fd(&self) -> io::Result<OwnedFd> {
        private_dir_walk(&self.key_dir, true)
    }
}

#[cfg(any(not(target_os = "macos"), test))]
impl KeyringBackend for FileKeyring {
    fn load_or_create_key(&self, account: &str) -> io::Result<SealKey> {
        let (key_name, lock_name) = Self::key_filenames(account)?;
        let key_c = CString::new(key_name.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid key filename"))?;
        let lock_c = CString::new(lock_name.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid lock filename"))?;

        let dir_fd = self.ensure_private_dir_fd()?;
        let lock_owned = open_or_create_private_lock_at(&dir_fd, &lock_c)?;
        flock_retry(lock_owned.as_raw_fd(), libc::LOCK_EX)?;

        let existing_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                key_c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if existing_fd >= 0 {
            let mut file = unsafe { File::from_raw_fd(existing_fd) };
            let len = verify_private_regular_fd(file.as_raw_fd(), KEY_LEN as u64)?;
            if len != KEY_LEN as u64 {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("keyring file has invalid length {len}"),
                ));
            }
            let mut key = SealKey([0u8; KEY_LEN]);
            file.read_exact(&mut key.0)?;
            return Ok(key);
        }
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::NotFound {
            return Err(err);
        }

        let key = SealKey::generate()?;
        let file_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                key_c.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_WRONLY | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if file_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { File::from_raw_fd(file_fd) };
        if let Err(e) = verify_private_regular_fd(file.as_raw_fd(), KEY_LEN as u64)
            .and_then(|_| file.write_all(&key.0))
            .and_then(|()| file.sync_all())
            .and_then(|()| fsync_fd(dir_fd.as_raw_fd()))
        {
            drop(file);
            unsafe { libc::unlinkat(dir_fd.as_raw_fd(), key_c.as_ptr(), 0) };
            return Err(e);
        }
        Ok(key)
    }

    fn load_key(&self, account: &str) -> io::Result<Option<SealKey>> {
        let (key_name, lock_name) = Self::key_filenames(account)?;
        let key_c = CString::new(key_name.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid key filename"))?;
        let lock_c = CString::new(lock_name.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid lock filename"))?;

        let dir_fd = match self.open_private_dir_fd() {
            Ok(fd) => fd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let lock_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                lock_c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        let _lock_owned = if lock_fd >= 0 {
            let owned = unsafe { OwnedFd::from_raw_fd(lock_fd) };
            verify_private_regular_fd(owned.as_raw_fd(), 1024)?;
            flock_retry(owned.as_raw_fd(), libc::LOCK_SH)?;
            Some(owned)
        } else {
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::NotFound {
                return Err(err);
            }
            None
        };

        let file_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                key_c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if file_fd < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(err)
            };
        }
        let mut file = unsafe { File::from_raw_fd(file_fd) };
        flock_retry(file.as_raw_fd(), libc::LOCK_SH)?;
        let len = verify_private_regular_fd(file.as_raw_fd(), KEY_LEN as u64)?;
        if len != KEY_LEN as u64 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("keyring file has invalid length {len}"),
            ));
        }
        let mut key = SealKey([0u8; KEY_LEN]);
        file.read_exact(&mut key.0)?;
        Ok(Some(key))
    }

    fn delete_key(&self, account: &str) -> io::Result<()> {
        let (key_name, lock_name) = Self::key_filenames(account)?;
        let key_c = CString::new(key_name.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid key filename"))?;
        let lock_c = CString::new(lock_name.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid lock filename"))?;

        let dir_fd = match self.open_private_dir_fd() {
            Ok(fd) => fd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let lock_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                lock_c.as_ptr(),
                libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        let _lock_owned = if lock_fd >= 0 {
            let owned = unsafe { OwnedFd::from_raw_fd(lock_fd) };
            verify_private_regular_fd(owned.as_raw_fd(), 1024)?;
            flock_retry(owned.as_raw_fd(), libc::LOCK_EX)?;
            Some(owned)
        } else {
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::NotFound {
                return Err(err);
            }
            None
        };

        if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), key_c.as_ptr(), 0) } != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::NotFound {
                return Err(err);
            }
        }
        fsync_fd(dir_fd.as_raw_fd())
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct InMemoryKeyring {
    keys: parking_lot::Mutex<std::collections::HashMap<String, SealKey>>,
    locked: std::sync::atomic::AtomicBool,
    auth_failed: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl InMemoryKeyring {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_locked(&self, locked: bool) {
        self.locked.store(locked, Ordering::Release);
    }

    pub(crate) fn set_auth_failed(&self, failed: bool) {
        self.auth_failed.store(failed, Ordering::Release);
    }

    fn check_faults(&self) -> io::Result<()> {
        if self.locked.load(Ordering::Acquire) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                KeyringError::Locked(-25308),
            ));
        }
        if self.auth_failed.load(Ordering::Acquire) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                KeyringError::AuthFailed(-25293),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
impl KeyringBackend for InMemoryKeyring {
    fn load_or_create_key(&self, account: &str) -> io::Result<SealKey> {
        self.check_faults()?;
        let mut map = self.keys.lock();
        if let Some(existing) = map.get(account) {
            return Ok(existing.clone_key());
        }
        let key = SealKey::generate()?;
        map.insert(account.to_owned(), key.clone_key());
        Ok(key)
    }

    fn load_key(&self, account: &str) -> io::Result<Option<SealKey>> {
        self.check_faults()?;
        let map = self.keys.lock();
        Ok(map.get(account).map(SealKey::clone_key))
    }

    fn delete_key(&self, account: &str) -> io::Result<()> {
        self.check_faults()?;
        self.keys.lock().remove(account);
        Ok(())
    }
}

pub(crate) fn default_keyring() -> io::Result<Arc<dyn KeyringBackend>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(MacOsKeychain))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(Arc::new(FileKeyring::from_default_dir()?))
    }
}

/// Metadata returned when sealing a persistent v2 scrollback file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersistentSealedFile {
    pub(crate) file_name: String,
    pub(crate) file_id: [u8; FILE_ID_LEN],
    pub(crate) sealed_bytes: u64,
    pub(crate) created_at: u64,
    pub(crate) expires_at: u64,
}

impl From<PersistentSealedFile> for SealedScrollbackHandle {
    fn from(f: PersistentSealedFile) -> Self {
        Self {
            file_name: f.file_name,
            file_id: f.file_id,
            sealed_bytes: f.sealed_bytes,
            created_at: f.created_at,
            expires_at: f.expires_at,
        }
    }
}

#[derive(Debug)]
pub(crate) enum PersistentUnsealError {
    Expired,
    CorruptedOrUntrusted(io::Error),
    KeyLocked(io::Error),
    KeyUnavailable(io::Error),
    NotFound,
}

impl std::fmt::Display for PersistentUnsealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Expired => write!(f, "persistent sealed scrollback expired"),
            Self::CorruptedOrUntrusted(e) => {
                write!(f, "persistent sealed scrollback corrupted or untrusted: {e}")
            }
            Self::KeyLocked(e) => write!(f, "persistent keyring locked: {e}"),
            Self::KeyUnavailable(e) => write!(f, "persistent keyring unavailable: {e}"),
            Self::NotFound => write!(f, "persistent sealed scrollback file not found"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct HeaderV2 {
    file_id: [u8; FILE_ID_LEN],
    nonce_salt: u64,
    created_at: u64,
    expires_at: u64,
    reserved_flags: u32,
}

/// Cross-reboot persistent encrypted scrollback store rooted at `<state_dir>/scrollback-sealed`.
pub(crate) struct PersistentSealStore {
    state_dir: PathBuf,
    account: String,
    keyring: Arc<dyn KeyringBackend>,
    seq: AtomicU64,
    max_sealed_bytes: u64,
    max_plain_bytes: usize,
}

impl PersistentSealStore {
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn new(state_dir: PathBuf) -> io::Result<Self> {
        let keyring = default_keyring()?;
        Ok(Self::with_keyring(state_dir, keyring))
    }

    pub(crate) fn with_keyring(state_dir: PathBuf, keyring: Arc<dyn KeyringBackend>) -> Self {
        let account = persistent_keyring_account(&state_dir);
        Self {
            state_dir,
            account,
            keyring,
            seq: AtomicU64::new(1),
            max_sealed_bytes: DEFAULT_MAX_SEALED_FILE_BYTES,
            max_plain_bytes: DEFAULT_MAX_PLAIN_BYTES,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_limits_and_keyring(
        state_dir: PathBuf,
        keyring: Arc<dyn KeyringBackend>,
        max_sealed_bytes: u64,
        max_plain_bytes: usize,
    ) -> Self {
        let account = persistent_keyring_account(&state_dir);
        Self {
            state_dir,
            account,
            keyring,
            seq: AtomicU64::new(1),
            max_sealed_bytes,
            max_plain_bytes,
        }
    }

    #[cfg(test)]
    pub(crate) fn dir(&self) -> PathBuf {
        self.state_dir.join(PERSIST_SUBDIR)
    }

    #[cfg(test)]
    pub(crate) fn account(&self) -> &str {
        &self.account
    }

    pub(crate) fn load_key(&self) -> Result<SealKey, PersistentUnsealError> {
        match self.keyring.load_key(&self.account) {
            Ok(Some(key)) => Ok(key),
            Ok(None) => Err(PersistentUnsealError::KeyUnavailable(io::Error::new(
                ErrorKind::NotFound,
                "persistent scrollback key not found in keyring",
            ))),
            Err(e) => {
                if matches!(
                    e.get_ref().and_then(|r| r.downcast_ref::<KeyringError>()),
                    Some(KeyringError::Locked(_))
                ) {
                    Err(PersistentUnsealError::KeyLocked(e))
                } else {
                    Err(PersistentUnsealError::KeyUnavailable(e))
                }
            }
        }
    }

    pub(crate) fn seal_persistent_at(
        &self,
        pane_id: u64,
        plaintext: &[u8],
        now_secs: u64,
        ttl_secs: u64,
    ) -> io::Result<PersistentSealedFile> {
        if ttl_secs == 0 || now_secs == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "persistent seal requires non-zero timestamp and TTL",
            ));
        }
        if plaintext.len() > self.max_plain_bytes {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "plaintext ({} bytes) exceeds limit ({})",
                    plaintext.len(),
                    self.max_plain_bytes
                ),
            ));
        }

        let created_at = now_secs;
        let expires_at = created_at.saturating_add(ttl_secs);

        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(plaintext)?;
        let compressed = encoder.finish()?;

        let keyring_key = self.keyring.load_or_create_key(&self.account)?;
        let persist_master = derive_persist_master(&keyring_key);

        let mut file_id = [0u8; FILE_ID_LEN];
        read_random(&mut file_id)?;
        let nonce_salt = read_nonzero_u64()?;
        let file_key = derive_file_key(&persist_master, &file_id, created_at, expires_at);

        let sealed = encrypt_chunks_v2(
            &file_key,
            pane_id,
            &file_id,
            nonce_salt,
            created_at,
            expires_at,
            &compressed,
            self.max_sealed_bytes,
        )?;
        let sealed_bytes = sealed.len() as u64;

        let seq = self
            .seq
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                cur.checked_add(1)
            })
            .map_err(|_| io::Error::other("persistent seal sequence counter exhausted"))?;
        let id_hex: String = file_id[..8].iter().map(|b| format!("{b:02x}")).collect();
        let filename = format!("persist-pane-{pane_id}-{seq}-{id_hex}.seal");
        validate_rel_filename(&filename)?;
        let name_c = CString::new(filename.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid filename"))?;

        let dir_fd = self.ensure_private_dir_fd()?;
        flock_retry(dir_fd.as_raw_fd(), libc::LOCK_SH)?;
        let file_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                name_c.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_WRONLY | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if file_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { File::from_raw_fd(file_fd) };
        if let Err(e) = flock_retry(file.as_raw_fd(), libc::LOCK_EX)
            .and_then(|()| verify_private_regular_fd(file.as_raw_fd(), self.max_sealed_bytes))
            .and_then(|_| file.write_all(&sealed))
            .and_then(|()| file.sync_all())
            .and_then(|()| fsync_fd(dir_fd.as_raw_fd()))
        {
            drop(file);
            unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name_c.as_ptr(), 0) };
            return Err(e);
        }

        Ok(PersistentSealedFile {
            file_name: filename,
            file_id,
            sealed_bytes,
            created_at,
            expires_at,
        })
    }

    pub(crate) fn unseal_persistent_at(
        &self,
        handle: &SealedScrollbackHandle,
        expected_pane_id: u64,
        now_secs: u64,
        max_ttl_secs: u64,
    ) -> Result<Vec<u8>, PersistentUnsealError> {
        validate_rel_filename(&handle.file_name)
            .map_err(PersistentUnsealError::CorruptedOrUntrusted)?;
        let name_c = CString::new(handle.file_name.as_bytes()).map_err(|_| {
            PersistentUnsealError::CorruptedOrUntrusted(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid filename",
            ))
        })?;

        let dir_fd = match self.open_private_dir_fd() {
            Ok(fd) => fd,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(PersistentUnsealError::NotFound);
            }
            Err(e) => return Err(PersistentUnsealError::CorruptedOrUntrusted(e)),
        };

        let file_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                name_c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if file_fd < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == ErrorKind::NotFound {
                Err(PersistentUnsealError::NotFound)
            } else {
                Err(PersistentUnsealError::CorruptedOrUntrusted(err))
            };
        }
        let mut file = unsafe { File::from_raw_fd(file_fd) };
        flock_retry(file.as_raw_fd(), libc::LOCK_SH)
            .map_err(PersistentUnsealError::CorruptedOrUntrusted)?;
        let file_len = verify_private_regular_fd(file.as_raw_fd(), self.max_sealed_bytes)
            .map_err(PersistentUnsealError::CorruptedOrUntrusted)?;
        if file_len != handle.sealed_bytes || file_len < HEADER_V2_LEN as u64 {
            return Err(PersistentUnsealError::CorruptedOrUntrusted(io::Error::new(
                ErrorKind::InvalidData,
                "sealed file length mismatch or truncated header",
            )));
        }

        let header = read_header_v2(&mut file).map_err(PersistentUnsealError::CorruptedOrUntrusted)?;
        if header.file_id != handle.file_id
            || header.created_at != handle.created_at
            || header.expires_at != handle.expires_at
        {
            return Err(PersistentUnsealError::CorruptedOrUntrusted(io::Error::new(
                ErrorKind::InvalidData,
                "sealed file metadata does not match handle",
            )));
        }

        if is_expired_v2(
            handle.expires_at,
            header.created_at,
            header.expires_at,
            now_secs,
            max_ttl_secs,
        ) {
            return Err(PersistentUnsealError::Expired);
        }

        let keyring_key = self.load_key()?;
        let persist_master = derive_persist_master(&keyring_key);
        let file_key = derive_file_key(
            &persist_master,
            &header.file_id,
            header.created_at,
            header.expires_at,
        );

        let compressed = decrypt_chunks_v2(
            &file_key,
            &mut file,
            expected_pane_id,
            &header,
            self.max_sealed_bytes,
        )
        .map_err(PersistentUnsealError::CorruptedOrUntrusted)?;

        let mut plain = Vec::new();
        let decoder = GzDecoder::new(&compressed[..]);
        decoder
            .take((self.max_plain_bytes as u64).saturating_add(1))
            .read_to_end(&mut plain)
            .map_err(|e| {
                PersistentUnsealError::CorruptedOrUntrusted(io::Error::new(
                    ErrorKind::InvalidData,
                    e,
                ))
            })?;
        if plain.len() > self.max_plain_bytes {
            return Err(PersistentUnsealError::CorruptedOrUntrusted(io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "decompressed scrollback exceeds limit ({} bytes)",
                    self.max_plain_bytes
                ),
            )));
        }
        Ok(plain)
    }

    pub(crate) fn sweep_persistent_at(
        &self,
        referenced_files: &HashSet<String>,
        now_secs: u64,
        max_ttl_secs: u64,
    ) -> io::Result<usize> {
        let dir_fd = match self.open_private_dir_fd() {
            Ok(fd) => fd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        flock_retry(dir_fd.as_raw_fd(), libc::LOCK_EX)?;
        let dir_guard = open_dir_stream_from_fd(&dir_fd)?;

        let mut removed = 0usize;
        loop {
            let ent = unsafe { libc::readdir(dir_guard.0) };
            if ent.is_null() {
                break;
            }
            let name_c = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let name_bytes = name_c.to_bytes();
            if name_bytes == b"." || name_bytes == b".." {
                continue;
            }
            let keep = match std::str::from_utf8(name_bytes) {
                Ok(name_str)
                    if validate_rel_filename(name_str).is_ok()
                        && name_str.ends_with(".seal")
                        && referenced_files.contains(name_str) =>
                {
                    self.should_keep_sealed_entry(&dir_fd, name_c, now_secs, max_ttl_secs)
                }
                _ => false,
            };
            if !keep && unlink_entry_at(&dir_fd, name_c) {
                removed += 1;
            }
        }
        if removed > 0 {
            fsync_fd(dir_fd.as_raw_fd())?;
        }
        Ok(removed)
    }

    fn should_keep_sealed_entry(
        &self,
        dir_fd: &OwnedFd,
        name_c: &std::ffi::CStr,
        now_secs: u64,
        max_ttl_secs: u64,
    ) -> bool {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                name_c.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return false;
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return false;
        }
        let fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                name_c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return false;
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        if flock_retry(file.as_raw_fd(), libc::LOCK_EX).is_err() {
            return false;
        }
        let Ok(file_len) = verify_private_regular_fd(file.as_raw_fd(), self.max_sealed_bytes)
        else {
            return false;
        };
        if file_len < HEADER_V2_LEN as u64 {
            return false;
        }
        let Ok(header) = read_header_v2(&mut file) else {
            return false;
        };
        !is_expired_v2(
            header.expires_at,
            header.created_at,
            header.expires_at,
            now_secs,
            max_ttl_secs,
        )
    }

    pub(crate) fn wipe_all_persistent(&self) -> io::Result<usize> {
        let dir_fd = match self.open_private_dir_fd() {
            Ok(fd) => fd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        flock_retry(dir_fd.as_raw_fd(), libc::LOCK_EX)?;
        let dir_guard = open_dir_stream_from_fd(&dir_fd)?;

        let mut removed = 0usize;
        loop {
            let ent = unsafe { libc::readdir(dir_guard.0) };
            if ent.is_null() {
                break;
            }
            let name_c = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let name_bytes = name_c.to_bytes();
            if name_bytes == b"." || name_bytes == b".." {
                continue;
            }
            if unlink_entry_at(&dir_fd, name_c) {
                removed += 1;
            }
        }
        if removed > 0 {
            fsync_fd(dir_fd.as_raw_fd())?;
        }
        Ok(removed)
    }

    pub(crate) fn remove_persistent(&self, filename: &str) {
        if validate_rel_filename(filename).is_err() {
            return;
        }
        let Ok(name_c) = CString::new(filename.as_bytes()) else {
            return;
        };
        let Ok(dir_fd) = self.open_private_dir_fd() else {
            return;
        };
        if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name_c.as_ptr(), 0) } == 0 {
            let _ = fsync_fd(dir_fd.as_raw_fd());
        }
    }

    fn ensure_private_dir_fd(&self) -> io::Result<OwnedFd> {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.state_dir)
        {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let state_fd = open_private_dir_nofollow(&self.state_dir, "state directory")?;
        let subdir_c = CString::new(PERSIST_SUBDIR).expect("static subdir");
        if unsafe { libc::mkdirat(state_fd.as_raw_fd(), subdir_c.as_ptr(), 0o700) } != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::AlreadyExists {
                return Err(err);
            }
        }
        open_private_dir_at_nofollow(&state_fd, &subdir_c, "persistent seal directory")
    }

    fn open_private_dir_fd(&self) -> io::Result<OwnedFd> {
        let state_fd = open_private_dir_nofollow(&self.state_dir, "state directory")?;
        let subdir_c = CString::new(PERSIST_SUBDIR).expect("static subdir");
        open_private_dir_at_nofollow(&state_fd, &subdir_c, "persistent seal directory")
    }
}

/// Encrypted scrollback file store rooted at `<state_dir>/suspend`.
pub(crate) struct SealStore {
    dir: PathBuf,
    key: SealKey,
    seq: AtomicU64,
    max_sealed_bytes: u64,
    max_plain_bytes: usize,
}

impl SealStore {
    pub(crate) fn new(dir: PathBuf) -> io::Result<Self> {
        Ok(Self {
            dir,
            key: SealKey::generate()?,
            seq: AtomicU64::new(1),
            max_sealed_bytes: DEFAULT_MAX_SEALED_FILE_BYTES,
            max_plain_bytes: DEFAULT_MAX_PLAIN_BYTES,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_limits(
        dir: PathBuf,
        max_sealed_bytes: u64,
        max_plain_bytes: usize,
    ) -> io::Result<Self> {
        Ok(Self {
            dir,
            key: SealKey::generate()?,
            seq: AtomicU64::new(1),
            max_sealed_bytes,
            max_plain_bytes,
        })
    }

    #[cfg(test)]
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Removes orphaned `.seal` files left by earlier crashed daemons without following symlinks
    /// or touching files owned by another live `thurmd` process.
    pub(crate) fn sweep_stale_files(&self) -> io::Result<usize> {
        let dir_fd = match self.open_private_dir_fd() {
            Ok(fd) => fd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let dup_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let dirp = unsafe { libc::fdopendir(dup_fd) };
        if dirp.is_null() {
            let err = io::Error::last_os_error();
            unsafe { libc::close(dup_fd) };
            return Err(err);
        }
        let dir_guard = DirGuard(dirp);

        let my_pid = std::process::id() as libc::pid_t;
        let mut removed = 0usize;
        loop {
            let ent = unsafe { libc::readdir(dir_guard.0) };
            if ent.is_null() {
                break;
            }
            let name_c = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let Ok(name_str) = name_c.to_str() else {
                continue;
            };
            if validate_rel_filename(name_str).is_err() || !name_str.ends_with(".seal") {
                continue;
            }
            if let Some(owner_pid) = parse_seal_pid(name_str)
                && owner_pid != my_pid
                && is_process_alive(owner_pid)
            {
                continue;
            }
            let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name_c.as_ptr(), 0) };
            if rc == 0 {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Compresses (`gzip`) and encrypts (`AES-256-GCM`, chunked) `plaintext` into a new
    /// exclusive `0o600` file inside `self.dir`, returning [`SealedFile`] metadata.
    pub(crate) fn seal(&self, pane_id: u64, plaintext: &[u8]) -> io::Result<SealedFile> {
        if plaintext.len() > self.max_plain_bytes {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "plaintext ({} bytes) exceeds limit ({})",
                    plaintext.len(),
                    self.max_plain_bytes
                ),
            ));
        }

        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(plaintext)?;
        let compressed = encoder.finish()?;

        let mut file_id = [0u8; FILE_ID_LEN];
        read_random(&mut file_id)?;
        let file_seq = self
            .seq
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                cur.checked_add(1)
            })
            .map_err(|_| io::Error::other("seal sequence counter exhausted"))?;

        let sealed = encrypt_chunks(
            &self.key,
            pane_id,
            &file_id,
            file_seq,
            &compressed,
            self.max_sealed_bytes,
        )?;
        let sealed_bytes = sealed.len() as u64;

        let id_hex: String = file_id[..8].iter().map(|b| format!("{b:02x}")).collect();
        let pid = std::process::id();
        let filename = format!("pid-{pid}-pane-{pane_id}-{file_seq}-{id_hex}.seal");
        validate_rel_filename(&filename)?;
        let name_c = CString::new(filename.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid filename"))?;

        let dir_fd = self.ensure_private_dir_fd()?;
        let file_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                name_c.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_WRONLY | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if file_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { File::from_raw_fd(file_fd) };
        if let Err(e) = verify_private_regular_fd(file.as_raw_fd(), self.max_sealed_bytes) {
            drop(file);
            unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name_c.as_ptr(), 0) };
            return Err(e);
        }
        if let Err(e) = file.write_all(&sealed).and_then(|()| file.flush()) {
            drop(file);
            unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name_c.as_ptr(), 0) };
            return Err(e);
        }
        Ok(SealedFile {
            file_name: filename,
            file_id,
            sealed_bytes,
        })
    }

    /// Reads, verifies (including `expected_pane_id` and `expected_file_id`), decrypts, and
    /// decompresses `filename` from `self.dir`.
    pub(crate) fn unseal(
        &self,
        filename: &str,
        expected_pane_id: u64,
        expected_file_id: &[u8; FILE_ID_LEN],
    ) -> io::Result<Vec<u8>> {
        validate_rel_filename(filename)?;
        let name_c = CString::new(filename.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid filename"))?;

        let dir_fd = self.open_private_dir_fd()?;
        let file_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                name_c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if file_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { File::from_raw_fd(file_fd) };
        let file_len = verify_private_regular_fd(file.as_raw_fd(), self.max_sealed_bytes)?;
        if file_len < HEADER_LEN as u64 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "sealed file header is truncated",
            ));
        }

        let compressed = decrypt_reader(
            &self.key,
            &mut file,
            expected_pane_id,
            expected_file_id,
            self.max_sealed_bytes,
        )?;

        let mut plain = Vec::new();
        let decoder = GzDecoder::new(&compressed[..]);
        decoder
            .take((self.max_plain_bytes as u64).saturating_add(1))
            .read_to_end(&mut plain)?;
        if plain.len() > self.max_plain_bytes {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "decompressed scrollback exceeds limit ({} bytes)",
                    self.max_plain_bytes
                ),
            ));
        }
        Ok(plain)
    }

    /// Unlinks `filename` directly inside `self.dir` without following symlinks.
    pub(crate) fn remove(&self, filename: &str) {
        if validate_rel_filename(filename).is_err() {
            return;
        }
        let Ok(name_c) = CString::new(filename.as_bytes()) else {
            return;
        };
        let Ok(dir_fd) = self.open_private_dir_fd() else {
            return;
        };
        unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name_c.as_ptr(), 0) };
    }

    fn ensure_private_dir_fd(&self) -> io::Result<OwnedFd> {
        use std::os::unix::fs::DirBuilderExt;
        if let Some(parent) = self.dir.parent() {
            match std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
            {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        match std::fs::DirBuilder::new().mode(0o700).create(&self.dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        self.open_private_dir_fd()
    }

    fn open_private_dir_fd(&self) -> io::Result<OwnedFd> {
        let dir_c = CString::new(self.dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid directory path"))?;
        let fd = unsafe {
            libc::open(
                dir_c.as_ptr(),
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
        let uid = unsafe { libc::geteuid() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "suspend path is not a directory",
            ));
        }
        if st.st_uid != uid || (st.st_mode & 0o077) != 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "suspend directory is not private to current user",
            ));
        }
        Ok(owned)
    }
}

fn verify_private_regular_fd(fd: std::os::fd::RawFd, max_bytes: u64) -> io::Result<u64> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let uid = unsafe { libc::geteuid() };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "sealed file is not a regular file",
        ));
    }
    if st.st_uid != uid || (st.st_mode & 0o077) != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "sealed file permissions or owner are untrusted",
        ));
    }
    if st.st_nlink != 1 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "sealed file must not have multiple hard links",
        ));
    }
    if st.st_size < 0 || (st.st_size as u64) > max_bytes {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "sealed file size ({}) exceeds limit ({max_bytes})",
                st.st_size
            ),
        ));
    }
    Ok(st.st_size as u64)
}

fn validate_rel_filename(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid sealed filename",
        ));
    }
    Ok(())
}

fn parse_seal_pid(name: &str) -> Option<libc::pid_t> {
    let rest = name.strip_prefix("pid-")?;
    let pid_str = rest.split('-').next()?;
    pid_str.parse::<libc::pid_t>().ok()
}

fn is_process_alive(pid: libc::pid_t) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn read_random(buf: &mut [u8]) -> io::Result<()> {
    File::open("/dev/urandom")?.read_exact(buf)
}

fn read_nonzero_u64() -> io::Result<u64> {
    let mut buf = [0u8; 8];
    for _ in 0..16 {
        read_random(&mut buf)?;
        let val = u64::from_le_bytes(buf);
        if val != 0 {
            return Ok(val);
        }
    }
    Err(io::Error::other("RNG returned zero nonce_salt repeatedly"))
}

struct DirGuard(*mut libc::DIR);

impl Drop for DirGuard {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.0) };
    }
}

fn open_dir_stream_from_fd(dir_fd: &OwnedFd) -> io::Result<DirGuard> {
    let dup_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        unsafe { libc::close(dup_fd) };
        return Err(err);
    }
    Ok(DirGuard(dirp))
}

fn unlink_entry_at(dir_fd: &OwnedFd, name_c: &std::ffi::CStr) -> bool {
    if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name_c.as_ptr(), 0) } == 0 {
        return true;
    }
    let err = io::Error::last_os_error();
    if matches!(err.raw_os_error(), Some(libc::EISDIR | libc::EPERM)) {
        return unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name_c.as_ptr(), libc::AT_REMOVEDIR) }
            == 0;
    }
    false
}

#[cfg(any(not(target_os = "macos"), test))]
fn open_or_create_private_lock_at(
    dir_fd: &OwnedFd,
    lock_c: &std::ffi::CStr,
) -> io::Result<OwnedFd> {
    for _ in 0..4 {
        let fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                lock_c.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd >= 0 {
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            verify_private_regular_fd(owned.as_raw_fd(), 1024)?;
            return Ok(owned);
        }
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::AlreadyExists {
            let fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    lock_c.as_ptr(),
                    libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd >= 0 {
                let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                verify_private_regular_fd(owned.as_raw_fd(), 1024)?;
                return Ok(owned);
            }
            let err2 = io::Error::last_os_error();
            if err2.kind() == ErrorKind::NotFound {
                continue;
            }
            return Err(err2);
        }
        return Err(err);
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        "could not open or create keyring lock file",
    ))
}

fn flock_retry(fd: RawFd, op: libc::c_int) -> io::Result<()> {
    loop {
        if unsafe { libc::flock(fd, op) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

fn fsync_fd(fd: RawFd) -> io::Result<()> {
    if unsafe { libc::fsync(fd) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn verify_private_dir_fd(fd: RawFd, label: &str) -> io::Result<()> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let uid = unsafe { libc::geteuid() };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("{label} is not a directory"),
        ));
    }
    if st.st_uid != uid || (st.st_mode & 0o077) != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("{label} is not private to current user"),
        ));
    }
    Ok(())
}

/// Pin each ancestor before descending, including during recursive creation.
#[cfg(any(not(target_os = "macos"), test))]
fn private_dir_walk(path: &Path, create: bool) -> io::Result<OwnedFd> {
    // macOS returns /var/folders/... for temporary directories. Start at
    // the physical path for system aliases without following any symlink.
    #[cfg(target_os = "macos")]
    let physical = if path.starts_with("/var") || path.starts_with("/tmp") {
        Some(Path::new("/private").join(path.strip_prefix("/").unwrap()))
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    let path = physical.as_deref().unwrap_or(path);
    let mut dir: OwnedFd = File::open(if path.is_absolute() { "/" } else { "." })?.into();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        let name = match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => CString::new(name.as_bytes())?,
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "invalid directory component",
                ));
            }
        };
        let parent = dir.as_raw_fd();
        // Linux permits traversal through search-only ancestors. The leaf
        // must remain readable for flock, reads and directory fsync.
        let access = if components.peek().is_none() {
            libc::O_RDONLY
        } else {
            #[cfg(target_os = "linux")]
            {
                libc::O_PATH
            }
            #[cfg(not(target_os = "linux"))]
            {
                libc::O_RDONLY
            }
        };
        let open = || unsafe {
            libc::openat(
                parent,
                name.as_ptr(),
                access | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        let mut fd = open();
        if fd < 0 && create && io::Error::last_os_error().kind() == ErrorKind::NotFound {
            // Reopen the pinned directory before making a change. O_PATH
            // descriptors cannot be synced and the parent may have moved.
            let sync_parent = unsafe {
                libc::openat(
                    parent,
                    c".".as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            let sync_parent = if sync_parent >= 0 {
                Some(unsafe { OwnedFd::from_raw_fd(sync_parent) })
            } else {
                let err = io::Error::last_os_error();
                if !cfg!(target_os = "linux") || err.kind() != ErrorKind::PermissionDenied {
                    return Err(err);
                }
                // A search and write grant permits mkdirat but not opening the
                // parent for fsync. Keep using the pinned O_PATH descriptor.
                None
            };
            if unsafe { libc::mkdirat(parent, name.as_ptr(), 0o700) } != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != ErrorKind::AlreadyExists {
                    return Err(err);
                }
            } else if let Some(sync_parent) = sync_parent {
                fsync_fd(sync_parent.as_raw_fd())?;
            }
            fd = open();
        }
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        dir = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    verify_private_dir_fd(dir.as_raw_fd(), "private directory")?;
    Ok(dir)
}

fn open_private_dir_nofollow(dir: &Path, label: &str) -> io::Result<OwnedFd> {
    let dir_c = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid directory path"))?;
    let fd = unsafe {
        libc::open(
            dir_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    verify_private_dir_fd(owned.as_raw_fd(), label)?;
    Ok(owned)
}

fn open_private_dir_at_nofollow(
    parent_fd: &OwnedFd,
    name_c: &std::ffi::CStr,
    label: &str,
) -> io::Result<OwnedFd> {
    let fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            name_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    verify_private_dir_fd(owned.as_raw_fd(), label)?;
    Ok(owned)
}

fn hmac_sha256(key: &SealKey, parts: &[&[u8]]) -> SealKey {
    let mut mac = <Hmac<Sha256> as HmacKeyInit>::new_from_slice(&key.0).expect("any key length");
    for part in parts {
        mac.update(part);
    }
    let digest = mac.finalize().into_bytes();
    let mut out = SealKey([0u8; KEY_LEN]);
    out.0.copy_from_slice(&digest);
    out
}

fn derive_persist_master(keyring_key: &SealKey) -> SealKey {
    hmac_sha256(keyring_key, &[PERSIST_MASTER_PURPOSE])
}

fn derive_file_key(
    persist_master: &SealKey,
    file_id: &[u8; FILE_ID_LEN],
    created_at: u64,
    expires_at: u64,
) -> SealKey {
    hmac_sha256(
        persist_master,
        &[
            PERSIST_FILE_KEY_PURPOSE,
            file_id,
            &created_at.to_le_bytes(),
            &expires_at.to_le_bytes(),
        ],
    )
}

fn is_expired_v2(
    handle_expires_at: u64,
    created_at: u64,
    header_expires_at: u64,
    now_secs: u64,
    max_ttl_secs: u64,
) -> bool {
    if now_secs == 0 || max_ttl_secs == 0 {
        return true;
    }
    if created_at > now_secs.saturating_add(MAX_FUTURE_CREATED_SKEW_SECS) {
        return true;
    }
    let effective_deadline = handle_expires_at
        .min(header_expires_at)
        .min(created_at.saturating_add(max_ttl_secs));
    now_secs >= effective_deadline
}

fn chunk_aad_v2(
    pane_id: u64,
    header: &HeaderV2,
    chunk_index: u64,
    is_final: bool,
) -> [u8; AAD_V2_LEN] {
    let mut aad = [0u8; AAD_V2_LEN];
    aad[..8].copy_from_slice(MAGIC);
    aad[8..12].copy_from_slice(&VERSION_V2.to_le_bytes());
    aad[12..20].copy_from_slice(&pane_id.to_le_bytes());
    aad[20..36].copy_from_slice(&header.file_id);
    aad[36..44].copy_from_slice(&header.nonce_salt.to_le_bytes());
    aad[44..52].copy_from_slice(&header.created_at.to_le_bytes());
    aad[52..60].copy_from_slice(&header.expires_at.to_le_bytes());
    aad[60..64].copy_from_slice(&header.reserved_flags.to_le_bytes());
    aad[64..72].copy_from_slice(&chunk_index.to_le_bytes());
    aad[72] = u8::from(is_final);
    aad
}

#[allow(clippy::too_many_arguments)]
fn encrypt_chunks_v2(
    key: &SealKey,
    pane_id: u64,
    file_id: &[u8; FILE_ID_LEN],
    nonce_salt: u64,
    created_at: u64,
    expires_at: u64,
    compressed: &[u8],
    max_sealed_bytes: u64,
) -> io::Result<Vec<u8>> {
    if nonce_salt == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "nonce_salt must be non-zero",
        ));
    }
    let header = HeaderV2 {
        file_id: *file_id,
        nonce_salt,
        created_at,
        expires_at,
        reserved_flags: 0,
    };
    let cipher = Aes256Gcm::new(&key.0.into());
    let mut out = Vec::with_capacity(
        HEADER_V2_LEN
            .saturating_add(compressed.len())
            .saturating_add(64)
            .min(max_sealed_bytes as usize),
    );
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION_V2.to_le_bytes());
    out.extend_from_slice(&header.file_id);
    out.extend_from_slice(&header.nonce_salt.to_le_bytes());
    out.extend_from_slice(&header.created_at.to_le_bytes());
    out.extend_from_slice(&header.expires_at.to_le_bytes());
    out.extend_from_slice(&header.reserved_flags.to_le_bytes());
    debug_assert_eq!(out.len(), HEADER_V2_LEN);

    let chunks: Vec<&[u8]> = if compressed.is_empty() {
        vec![&[]]
    } else {
        compressed.chunks(CHUNK_PLAIN_CAP).collect()
    };
    let last = chunks.len() - 1;
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let chunk_index = idx as u64;
        let is_final = idx == last;
        let nonce = chunk_nonce(nonce_salt, chunk_index)?;
        let aad = chunk_aad_v2(pane_id, &header, chunk_index, is_final);
        let ct = cipher
            .encrypt(
                &nonce.into(),
                Payload {
                    msg: chunk,
                    aad: &aad,
                },
            )
            .map_err(|_| io::Error::other("AES-256-GCM encryption failed"))?;
        let ct_len = u32::try_from(ct.len())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "chunk too large"))?;
        let record_len = 5usize.saturating_add(ct.len());
        if (out.len() as u64).saturating_add(record_len as u64) > max_sealed_bytes {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("sealed file exceeds {max_sealed_bytes} bytes"),
            ));
        }
        out.extend_from_slice(&ct_len.to_le_bytes());
        out.push(u8::from(is_final));
        out.extend_from_slice(&ct);
    }
    Ok(out)
}

fn read_header_v2(reader: &mut impl Read) -> io::Result<HeaderV2> {
    let mut header = [0u8; HEADER_V2_LEN];
    reader.read_exact(&mut header)?;
    if &header[..8] != MAGIC {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid sealed file magic",
        ));
    }
    let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
    if version != VERSION_V2 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("unsupported persistent sealed file version {version}"),
        ));
    }
    let mut file_id = [0u8; FILE_ID_LEN];
    file_id.copy_from_slice(&header[12..28]);
    let nonce_salt = u64::from_le_bytes(header[28..36].try_into().unwrap());
    if nonce_salt == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid persistent sealed file nonce_salt",
        ));
    }
    let created_at = u64::from_le_bytes(header[36..44].try_into().unwrap());
    let expires_at = u64::from_le_bytes(header[44..52].try_into().unwrap());
    let reserved_flags = u32::from_le_bytes(header[52..56].try_into().unwrap());
    if reserved_flags != 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "unsupported persistent sealed file flags",
        ));
    }
    Ok(HeaderV2 {
        file_id,
        nonce_salt,
        created_at,
        expires_at,
        reserved_flags,
    })
}

fn decrypt_chunks_v2(
    key: &SealKey,
    reader: &mut impl Read,
    expected_pane_id: u64,
    header: &HeaderV2,
    max_sealed_bytes: u64,
) -> io::Result<Vec<u8>> {
    let cipher = Aes256Gcm::new(&key.0.into());
    let mut compressed = Vec::new();
    let mut ct_buf = Vec::new();
    let mut chunk_index = 0u64;
    let mut saw_final = false;

    while let Some(ct_len) = read_chunk_len(reader)? {
        if saw_final {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "trailing data after final sealed chunk",
            ));
        }
        if !(TAG_LEN..=CHUNK_PLAIN_CAP + TAG_LEN).contains(&ct_len) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("invalid sealed chunk length {ct_len}"),
            ));
        }
        let mut flag = [0u8; 1];
        reader.read_exact(&mut flag)?;
        if flag[0] > 1 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid sealed chunk flags",
            ));
        }
        let is_final = flag[0] == 1;
        ct_buf.resize(ct_len, 0);
        reader.read_exact(&mut ct_buf)?;

        let nonce = chunk_nonce(header.nonce_salt, chunk_index)?;
        let aad = chunk_aad_v2(expected_pane_id, header, chunk_index, is_final);
        let pt = cipher
            .decrypt(
                &nonce.into(),
                Payload {
                    msg: &ct_buf,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                io::Error::new(ErrorKind::InvalidData, "sealed chunk authentication failed")
            })?;
        if (compressed.len() as u64).saturating_add(pt.len() as u64) > max_sealed_bytes {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "compressed payload exceeds limit",
            ));
        }
        compressed.extend_from_slice(&pt);
        chunk_index += 1;
        if is_final {
            saw_final = true;
        }
    }

    if !saw_final || chunk_index == 0 {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "sealed file truncated before final chunk",
        ));
    }
    Ok(compressed)
}

fn chunk_nonce(file_seq: u64, chunk_index: u64) -> io::Result<[u8; NONCE_LEN]> {
    if file_seq == 0 || chunk_index >= MAX_CHUNKS {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "nonce sequence or chunk index exceeds bound",
        ));
    }
    let idx = u32::try_from(chunk_index)
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "chunk index exceeds u32"))?;
    let mut nonce = [0u8; NONCE_LEN];
    nonce[..8].copy_from_slice(&file_seq.to_le_bytes());
    nonce[8..12].copy_from_slice(&idx.to_le_bytes());
    Ok(nonce)
}

fn chunk_aad(
    pane_id: u64,
    file_id: &[u8; FILE_ID_LEN],
    chunk_index: u64,
    is_final: bool,
) -> [u8; AAD_LEN] {
    let mut aad = [0u8; AAD_LEN];
    aad[..8].copy_from_slice(MAGIC);
    aad[8..12].copy_from_slice(&VERSION.to_le_bytes());
    aad[12..20].copy_from_slice(&pane_id.to_le_bytes());
    aad[20..36].copy_from_slice(file_id);
    aad[36..44].copy_from_slice(&chunk_index.to_le_bytes());
    aad[44] = u8::from(is_final);
    aad
}

fn encrypt_chunks(
    key: &SealKey,
    pane_id: u64,
    file_id: &[u8; FILE_ID_LEN],
    file_seq: u64,
    compressed: &[u8],
    max_sealed_bytes: u64,
) -> io::Result<Vec<u8>> {
    let cipher = Aes256Gcm::new(&key.0.into());
    let mut out = Vec::with_capacity(
        HEADER_LEN
            .saturating_add(compressed.len())
            .saturating_add(64)
            .min(max_sealed_bytes as usize),
    );
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(file_id);
    out.extend_from_slice(&file_seq.to_le_bytes());

    let chunks: Vec<&[u8]> = if compressed.is_empty() {
        vec![&[]]
    } else {
        compressed.chunks(CHUNK_PLAIN_CAP).collect()
    };
    let last = chunks.len() - 1;
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let chunk_index = idx as u64;
        let is_final = idx == last;
        let nonce = chunk_nonce(file_seq, chunk_index)?;
        let aad = chunk_aad(pane_id, file_id, chunk_index, is_final);
        let ct = cipher
            .encrypt(
                &nonce.into(),
                Payload {
                    msg: chunk,
                    aad: &aad,
                },
            )
            .map_err(|_| io::Error::other("AES-256-GCM encryption failed"))?;
        let ct_len = u32::try_from(ct.len())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "chunk too large"))?;
        let record_len = 5usize.saturating_add(ct.len());
        if (out.len() as u64).saturating_add(record_len as u64) > max_sealed_bytes {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("sealed file exceeds {max_sealed_bytes} bytes"),
            ));
        }
        out.extend_from_slice(&ct_len.to_le_bytes());
        out.push(u8::from(is_final));
        out.extend_from_slice(&ct);
    }
    Ok(out)
}

fn decrypt_reader(
    key: &SealKey,
    reader: &mut impl Read,
    expected_pane_id: u64,
    expected_file_id: &[u8; FILE_ID_LEN],
    max_sealed_bytes: u64,
) -> io::Result<Vec<u8>> {
    let mut header = [0u8; HEADER_LEN];
    reader.read_exact(&mut header)?;
    if &header[..8] != MAGIC {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid sealed file magic",
        ));
    }
    let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
    if version != VERSION {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("unsupported sealed file version {version}"),
        ));
    }
    let mut file_id = [0u8; FILE_ID_LEN];
    file_id.copy_from_slice(&header[12..28]);
    if &file_id != expected_file_id {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "sealed file identity mismatch",
        ));
    }
    let file_seq = u64::from_le_bytes(header[28..36].try_into().unwrap());
    if file_seq == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid sealed file sequence",
        ));
    }

    let cipher = Aes256Gcm::new(&key.0.into());
    let mut compressed = Vec::new();
    let mut ct_buf = Vec::new();
    let mut chunk_index = 0u64;
    let mut saw_final = false;

    while let Some(ct_len) = read_chunk_len(reader)? {
        if saw_final {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "trailing data after final sealed chunk",
            ));
        }
        if !(TAG_LEN..=CHUNK_PLAIN_CAP + TAG_LEN).contains(&ct_len) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("invalid sealed chunk length {ct_len}"),
            ));
        }
        let mut flag = [0u8; 1];
        reader.read_exact(&mut flag)?;
        if flag[0] > 1 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid sealed chunk flags",
            ));
        }
        let is_final = flag[0] == 1;
        ct_buf.resize(ct_len, 0);
        reader.read_exact(&mut ct_buf)?;

        let nonce = chunk_nonce(file_seq, chunk_index)?;
        let aad = chunk_aad(expected_pane_id, &file_id, chunk_index, is_final);
        let pt = cipher
            .decrypt(
                &nonce.into(),
                Payload {
                    msg: &ct_buf,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                io::Error::new(ErrorKind::InvalidData, "sealed chunk authentication failed")
            })?;
        if (compressed.len() as u64).saturating_add(pt.len() as u64) > max_sealed_bytes {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "compressed payload exceeds limit",
            ));
        }
        compressed.extend_from_slice(&pt);
        chunk_index += 1;
        if is_final {
            saw_final = true;
        }
    }

    if !saw_final || chunk_index == 0 {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "sealed file truncated before final chunk",
        ));
    }
    Ok(compressed)
}

fn read_chunk_len(reader: &mut impl Read) -> io::Result<Option<usize>> {
    let mut buf = [0u8; 4];
    let mut read = 0usize;
    while read < 4 {
        match reader.read(&mut buf[read..]) {
            Ok(0) => {
                return if read == 0 {
                    Ok(None)
                } else {
                    Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "truncated chunk length",
                    ))
                };
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(Some(u32::from_le_bytes(buf) as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(name: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("thurm-sealfile-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn file_keyring_rejects_intermediate_symlink_for_open_and_create() {
        let root = temp_dir("keyring-intermediate-symlink");
        let real_target = root.join("real-target");
        let existing_leaf = real_target.join("keys");
        std::fs::create_dir_all(&existing_leaf).unwrap();
        std::fs::set_permissions(&existing_leaf, std::fs::Permissions::from_mode(0o700)).unwrap();

        let link = root.join("ancestor-link");
        std::os::unix::fs::symlink(&real_target, &link).unwrap();

        // Opening an existing private 0o700 leaf through an intermediate symlink must fail.
        let open_keyring = FileKeyring::new(link.join("keys"));
        assert!(
            open_keyring.open_private_dir_fd().is_err(),
            "open_private_dir_fd must reject intermediate symlinks even with a 0o700 leaf"
        );
        assert!(
            open_keyring.ensure_private_dir_fd().is_err(),
            "ensure_private_dir_fd must reject intermediate symlinks for existing leaf"
        );

        // Creating a missing leaf through an intermediate symlink must also fail without creating it.
        let missing_leaf = real_target.join("new-keys");
        let create_keyring = FileKeyring::new(link.join("new-keys"));
        assert!(
            create_keyring.ensure_private_dir_fd().is_err(),
            "ensure_private_dir_fd must reject intermediate symlinks during creation"
        );
        assert!(
            !missing_leaf.exists(),
            "intermediate symlink rejection must not create target directory"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn create_key_directory_under_writable_search_only_parent() {
        let parent = temp_dir("write-search");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o300)).unwrap();
        let dir = private_dir_walk(&parent.join("keys"), true);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        fsync_fd(dir.unwrap().as_raw_fd()).unwrap();
        std::fs::remove_dir_all(parent).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn existing_key_directory_under_search_only_ancestor() {
        let parent = temp_dir("search-only");
        let leaf = parent.join("private");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::set_permissions(&leaf, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o100)).unwrap();
        let dir = private_dir_walk(&leaf, true);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        fsync_fd(dir.unwrap().as_raw_fd()).unwrap();
        std::fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn roundtrip_empty_small_and_multichunk() {
        let root = temp_dir("roundtrip");
        let store = SealStore::new(root.join("suspend")).unwrap();

        // Empty
        let s0 = store.seal(1, b"").unwrap();
        assert_eq!(store.unseal(&s0.file_name, 1, &s0.file_id).unwrap(), b"");

        // Small
        let small = b"hello scrollback \x1b[32mgreen\x1b[0m\r\n";
        let s1 = store.seal(2, small).unwrap();
        assert_eq!(store.unseal(&s1.file_name, 2, &s1.file_id).unwrap(), small);

        // Multi-chunk (> 64 KiB even after gzip by using pseudo-random incompressible bytes)
        let mut big = vec![0u8; 200 * 1024];
        read_random(&mut big).unwrap();
        let s2 = store.seal(3, &big).unwrap();
        assert!(s2.sealed_bytes > CHUNK_PLAIN_CAP as u64);
        assert_eq!(store.unseal(&s2.file_name, 3, &s2.file_id).unwrap(), big);

        // Permissions are strictly 0o600 on file and 0o700 on directory, with FD_CLOEXEC set.
        let dir_mode = std::fs::metadata(store.dir()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = std::fs::metadata(store.dir().join(&s2.file_name))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        let dir_fd = store.open_private_dir_fd().unwrap();
        let dir_flags = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(dir_flags & libc::FD_CLOEXEC, 0);

        store.remove(&s0.file_name);
        store.remove(&s1.file_name);
        store.remove(&s2.file_name);
        assert!(!store.dir().join(&s2.file_name).exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wrong_key_and_cross_pane_or_rollback_cannot_unseal() {
        let root = temp_dir("wrong-key");
        let dir = root.join("suspend");
        let store_a = SealStore::new(dir.clone()).unwrap();
        let store_b = SealStore::new(dir.clone()).unwrap();

        let s1 = store_a.seal(1, b"secret token=hunter2").unwrap();
        let err = store_b.unseal(&s1.file_name, 1, &s1.file_id).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);

        // Whole-file substitution across panes is rejected even under the same key.
        let s2 = store_a.seal(2, b"other pane scrollback").unwrap();
        // Copy pane 2's file over pane 1's filename (bypassing file_id check if someone only
        // checked path) -> rejected by expected_file_id AND pane_id bound in AAD.
        let pane2_bytes = std::fs::read(dir.join(&s2.file_name)).unwrap();
        std::fs::write(dir.join(&s1.file_name), &pane2_bytes).unwrap();
        let err_id = store_a.unseal(&s1.file_name, 1, &s1.file_id).unwrap_err();
        assert_eq!(err_id.kind(), ErrorKind::InvalidData);
        // Even passing s2's file_id fails if expected_pane_id does not match s2's pane_id (2).
        let err_pane = store_a.unseal(&s1.file_name, 1, &s2.file_id).unwrap_err();
        assert_eq!(err_pane.kind(), ErrorKind::InvalidData);
        // Unsealing s2 against wrong pane_id fails AAD verification.
        assert_eq!(
            store_a
                .unseal(&s2.file_name, 999, &s2.file_id)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tamper_detection_covers_header_ciphertext_tag_swap_truncate_trailing_and_malformed_chunks() {
        let root = temp_dir("tamper");
        let dir = root.join("suspend");
        let store = SealStore::new(dir.clone()).unwrap();

        let mut big = vec![0u8; 160 * 1024];
        read_random(&mut big).unwrap();
        let sealed = store.seal(1, &big).unwrap();
        let path = dir.join(&sealed.file_name);
        let orig = std::fs::read(&path).unwrap();

        // Parse chunk offsets in `orig` so we can tamper surgically.
        let mut chunks: Vec<(usize, usize)> = Vec::new();
        let mut pos = HEADER_LEN;
        while pos < orig.len() {
            let ct_len = u32::from_le_bytes(orig[pos..pos + 4].try_into().unwrap()) as usize;
            let end = pos + 5 + ct_len;
            chunks.push((pos, end));
            pos = end;
        }
        assert!(chunks.len() >= 2, "expected multi-chunk sealed file");

        // 1. Corrupt header magic / version / file_id / file_seq
        for off in [0usize, 8, 12, 28] {
            let mut bad = orig.clone();
            bad[off] ^= 0x01;
            std::fs::write(&path, &bad).unwrap();
            assert!(
                store.unseal(&sealed.file_name, 1, &sealed.file_id).is_err(),
                "header byte {off} undetected"
            );
        }

        // 2. Corrupt ciphertext inside first chunk
        {
            let mut bad = orig.clone();
            bad[chunks[0].0 + 5] ^= 0x80;
            std::fs::write(&path, &bad).unwrap();
            assert!(store.unseal(&sealed.file_name, 1, &sealed.file_id).is_err());
        }

        // 3. Corrupt GCM tag (last byte of first chunk)
        {
            let mut bad = orig.clone();
            bad[chunks[0].1 - 1] ^= 0x40;
            std::fs::write(&path, &bad).unwrap();
            assert!(store.unseal(&sealed.file_name, 1, &sealed.file_id).is_err());
        }

        // 4. Swap chunks 0 and 1
        {
            let mut bad = Vec::new();
            bad.extend_from_slice(&orig[..HEADER_LEN]);
            bad.extend_from_slice(&orig[chunks[1].0..chunks[1].1]);
            bad.extend_from_slice(&orig[chunks[0].0..chunks[0].1]);
            std::fs::write(&path, &bad).unwrap();
            assert!(store.unseal(&sealed.file_name, 1, &sealed.file_id).is_err());
        }

        // 5. Truncate final chunk
        {
            let bad = &orig[..chunks[chunks.len() - 1].0];
            std::fs::write(&path, bad).unwrap();
            assert!(store.unseal(&sealed.file_name, 1, &sealed.file_id).is_err());
        }

        // 6. Trailing garbage after final chunk (1-byte UnexpectedEof and >=4-byte InvalidData)
        for (pad, expected_kind) in [
            (&[0x00u8][..], ErrorKind::UnexpectedEof),
            (&[0x20u8, 0, 0, 0, 1, 0, 0, 0][..], ErrorKind::InvalidData),
        ] {
            let mut bad = orig.clone();
            bad.extend_from_slice(pad);
            std::fs::write(&path, &bad).unwrap();
            assert_eq!(
                store
                    .unseal(&sealed.file_name, 1, &sealed.file_id)
                    .unwrap_err()
                    .kind(),
                expected_kind
            );
        }

        // 7. Zero-chunk header-only file
        {
            std::fs::write(&path, &orig[..HEADER_LEN]).unwrap();
            assert_eq!(
                store
                    .unseal(&sealed.file_name, 1, &sealed.file_id)
                    .unwrap_err()
                    .kind(),
                ErrorKind::UnexpectedEof
            );
        }

        // 8. Chunk length < TAG_LEN and u32::MAX
        for bogus_len in [4u32, u32::MAX] {
            let mut bad = orig[..HEADER_LEN].to_vec();
            bad.extend_from_slice(&bogus_len.to_le_bytes());
            bad.push(1);
            bad.extend_from_slice(&[0u8; 32]);
            std::fs::write(&path, &bad).unwrap();
            assert_eq!(
                store
                    .unseal(&sealed.file_name, 1, &sealed.file_id)
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData
            );
        }

        // 9. Chunk flag > 1
        {
            let mut bad = orig.clone();
            bad[chunks[0].0 + 4] = 2;
            std::fs::write(&path, &bad).unwrap();
            assert_eq!(
                store
                    .unseal(&sealed.file_name, 1, &sealed.file_id)
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData
            );
        }

        // 10. Cross-file chunk splice (same key, different file_id)
        {
            let other_sealed = store.seal(2, &big).unwrap();
            let other = std::fs::read(dir.join(&other_sealed.file_name)).unwrap();
            let other_ct_len =
                u32::from_le_bytes(other[HEADER_LEN..HEADER_LEN + 4].try_into().unwrap()) as usize;
            let mut bad = Vec::new();
            bad.extend_from_slice(&orig[..HEADER_LEN]);
            bad.extend_from_slice(&other[HEADER_LEN..HEADER_LEN + 5 + other_ct_len]);
            bad.extend_from_slice(&orig[chunks[1].0..]);
            std::fs::write(&path, &bad).unwrap();
            assert!(store.unseal(&sealed.file_name, 1, &sealed.file_id).is_err());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_gzip_bomb_above_max_plain_bytes() {
        let root = temp_dir("bomb");
        let dir = root.join("suspend");
        let writer = SealStore::with_limits(dir.clone(), 1024 * 1024, 1024 * 1024).unwrap();
        // Highly compressible 256 KiB of zeros compresses to < 1 KiB.
        let zeros = vec![0u8; 256 * 1024];
        let sealed = writer.seal(1, &zeros).unwrap();
        assert!(sealed.sealed_bytes < 4096);

        // Enforce a 16 KiB uncompressed limit sharing the same key.
        let reader = SealStore {
            dir,
            key: SealKey(writer.key.0),
            seq: AtomicU64::new(100),
            max_sealed_bytes: 1024 * 1024,
            max_plain_bytes: 16 * 1024,
        };
        let err = reader
            .unseal(&sealed.file_name, 1, &sealed.file_id)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_symlinks_hardlinks_bad_permissions_and_scopes_sweep_by_pid() {
        let root = temp_dir("symlinks");
        let dir = root.join("suspend");
        let store = SealStore::new(dir.clone()).unwrap();

        let sealed = store.seal(1, b"live-data").unwrap();
        let sym_id = [0u8; FILE_ID_LEN];

        // Symlink as sealed file is rejected via O_NOFOLLOW.
        let target = root.join("decoy.txt");
        std::fs::write(&target, b"decoy").unwrap();
        let sym = "sym.seal";
        std::os::unix::fs::symlink(&target, dir.join(sym)).unwrap();
        assert!(store.unseal(sym, 1, &sym_id).is_err());

        // Overly permissive file mode (0o644) is rejected by fstat check.
        let path = dir.join(&sealed.file_name);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            store
                .unseal(&sealed.file_name, 1, &sealed.file_id)
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            store.unseal(&sealed.file_name, 1, &sealed.file_id).unwrap(),
            b"live-data"
        );

        // Hard link (st_nlink != 1) is rejected by fstat check.
        let hardlink = dir.join("hardlink.seal");
        std::fs::hard_link(&path, &hardlink).unwrap();
        assert_eq!(
            store
                .unseal(&sealed.file_name, 1, &sealed.file_id)
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        std::fs::remove_file(&hardlink).unwrap();
        assert_eq!(
            store.unseal(&sealed.file_name, 1, &sealed.file_id).unwrap(),
            b"live-data"
        );

        // Live external PID `.seal` is preserved during sweep; dead/legacy `.seal` is removed.
        let mut live_child =
            crate::pty::spawn_locked(std::process::Command::new("sleep").arg("60")).unwrap();
        let live_other_name = format!("pid-{}-pane-9-1-deadbeef.seal", live_child.id());
        let live_other_path = dir.join(&live_other_name);
        std::fs::write(&live_other_path, b"owned-by-live-daemon").unwrap();

        let dead_pid_name = "pid-99999999-pane-9-1-deadbeef.seal";
        let dead_pid_path = dir.join(dead_pid_name);
        std::fs::write(&dead_pid_path, b"owned-by-dead-daemon").unwrap();

        let swept = store.sweep_stale_files().unwrap();
        assert!(swept >= 3, "swept={swept}");
        assert!(!path.exists());
        assert!(!dir.join(sym).exists());
        assert!(!dead_pid_path.exists());
        assert!(
            live_other_path.exists(),
            "must not delete live daemon's file"
        );
        assert!(target.exists());

        let _ = live_child.kill();
        let _ = live_child.wait();

        // Once the other daemon exits, sweep cleans up its file too.
        let swept_after_exit = store.sweep_stale_files().unwrap();
        assert_eq!(swept_after_exit, 1);
        assert!(!live_other_path.exists());

        // Symlink as suspend directory itself is rejected.
        let _ = std::fs::remove_dir_all(&dir);
        let alt_dir = root.join("real-dir");
        std::fs::create_dir_all(&alt_dir).unwrap();
        std::fs::set_permissions(&alt_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&alt_dir, &dir).unwrap();
        assert!(store.seal(1, b"x").is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn seal_key_drop_zeroizes_and_debug_redacts() {
        let key = SealKey::generate().unwrap();
        assert_eq!(format!("{key:?}"), "SealKey(\"[REDACTED]\")");
        let parsed = SealKey::from_slice(&key.0).unwrap();
        assert_eq!(parsed.0, key.0);
        assert_eq!(
            SealKey::from_slice(&[0u8; 31]).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        let mut key = std::mem::ManuallyDrop::new(key);
        key.0.fill(0xA5);
        let ptr = key.0.as_ptr();
        // Safety: `key` is `ManuallyDrop<SealKey>`, so its backing `[u8; KEY_LEN]` stack storage
        // remains valid to read via volatile reads immediately after `SealKey::drop` runs.
        unsafe { std::ptr::drop_in_place(&mut *key) };
        let after: [u8; KEY_LEN] =
            std::array::from_fn(|i| unsafe { std::ptr::read_volatile(ptr.add(i)) });
        assert!(after.iter().all(|&b| b == 0));

        // Also test zeroize_bytes directly to verify deterministic zeroing.
        let mut buf = [0x5Au8; 32];
        zeroize_bytes(&mut buf);
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn persistent_rejects_gzip_bomb_and_remove_persistent_unlinks() {
        let root = temp_dir("persist-bomb");
        let state_dir = root.join("state");
        let keyring = Arc::new(InMemoryKeyring::new());
        let writer = PersistentSealStore::with_limits_and_keyring(
            state_dir.clone(),
            keyring.clone(),
            1024 * 1024,
            1024 * 1024,
        );
        let now = 1_700_000_000u64;
        let ttl = 3600u64;
        let zeros = vec![0u8; 256 * 1024];
        let sealed = writer.seal_persistent_at(1, &zeros, now, ttl).unwrap();
        assert!(sealed.sealed_bytes < 4096);

        let reader = PersistentSealStore::with_limits_and_keyring(
            state_dir.clone(),
            keyring,
            1024 * 1024,
            16 * 1024,
        );
        let handle: SealedScrollbackHandle = sealed.into();
        assert!(matches!(
            reader.unseal_persistent_at(&handle, 1, now + 10, ttl),
            Err(PersistentUnsealError::CorruptedOrUntrusted(_))
        ));

        reader.remove_persistent(&handle.file_name);
        assert!(!reader.dir().join(&handle.file_name).exists());
        assert!(matches!(
            reader.unseal_persistent_at(&handle, 1, now + 10, ttl),
            Err(PersistentUnsealError::NotFound)
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn persistent_cross_restart_roundtrip_and_distinct_per_file_keys_and_nonces() {
        let root = temp_dir("persist-roundtrip");
        let state_dir = root.join("state");
        let keyring = Arc::new(InMemoryKeyring::new());

        let store1 = PersistentSealStore::with_keyring(state_dir.clone(), keyring.clone());
        let now = 1_700_000_000u64;
        let ttl = 3600u64;

        let payload1 = b"scrollback-line-1\r\npw: \x1b[8mhunter2\x1b[28m\r\n";
        let sealed1 = store1
            .seal_persistent_at(7, payload1, now, ttl)
            .unwrap();
        assert!(sealed1.file_name.starts_with("persist-pane-7-"));
        assert_eq!(sealed1.created_at, now);
        assert_eq!(sealed1.expires_at, now + ttl);

        // Multi-chunk persistent seal across restart.
        let mut big = vec![0u8; 200 * 1024];
        read_random(&mut big).unwrap();
        let sealed2 = store1.seal_persistent_at(7, &big, now, ttl).unwrap();

        // Simulate daemon restart: brand new PersistentSealStore instance sharing the keyring.
        let store2 = PersistentSealStore::with_keyring(state_dir.clone(), keyring.clone());
        let h1: SealedScrollbackHandle = sealed1.clone().into();
        let h2: SealedScrollbackHandle = sealed2.clone().into();

        assert_eq!(
            store2
                .unseal_persistent_at(&h1, 7, now + 100, ttl)
                .unwrap(),
            payload1
        );
        assert_eq!(
            store2
                .unseal_persistent_at(&h2, 7, now + 100, ttl)
                .unwrap(),
            big
        );

        // Verify distinct random nonce_salt and distinct per-file key derivation across seals.
        let raw1 = std::fs::read(store2.dir().join(&h1.file_name)).unwrap();
        let raw2 = std::fs::read(store2.dir().join(&h2.file_name)).unwrap();
        assert_ne!(&raw1[12..28], &raw2[12..28], "file_id must be distinct");
        assert_ne!(&raw1[28..36], &raw2[28..36], "nonce_salt must be distinct");

        // Verify plaintext never appeared on disk in raw form.
        assert!(!raw1.windows(7).any(|w| w == b"hunter2"));

        // Permissions are strictly 0o700 on scrollback-sealed and 0o600 on .seal files.
        assert_eq!(
            std::fs::metadata(store2.dir()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(store2.dir().join(&h1.file_name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn persistent_tamper_wrong_key_ttl_and_keychain_faults_fail_closed() {
        let root = temp_dir("persist-tamper");
        let state_dir = root.join("state");
        let keyring = Arc::new(InMemoryKeyring::new());
        let store = PersistentSealStore::with_keyring(state_dir.clone(), keyring.clone());
        let now = 1_700_000_000u64;
        let ttl = 3600u64;

        let mut big = vec![0u8; 160 * 1024];
        read_random(&mut big).unwrap();
        let sealed = store.seal_persistent_at(4, &big, now, ttl).unwrap();
        let handle: SealedScrollbackHandle = sealed.into();
        let path = store.dir().join(&handle.file_name);
        let orig = std::fs::read(&path).unwrap();

        // 1. Wrong pane_id fails AAD authentication.
        assert!(matches!(
            store.unseal_persistent_at(&handle, 5, now + 10, ttl),
            Err(PersistentUnsealError::CorruptedOrUntrusted(_))
        ));

        // 2. Tampering with handle metadata (sealed_bytes, file_id, created_at, expires_at) fails.
        let mut bad_h = handle.clone();
        bad_h.sealed_bytes += 1;
        assert!(matches!(
            store.unseal_persistent_at(&bad_h, 4, now + 10, ttl),
            Err(PersistentUnsealError::CorruptedOrUntrusted(_))
        ));
        let mut bad_h = handle.clone();
        bad_h.expires_at += 100;
        assert!(matches!(
            store.unseal_persistent_at(&bad_h, 4, now + 10, ttl),
            Err(PersistentUnsealError::CorruptedOrUntrusted(_))
        ));

        // 3. Tampering with header bytes (magic, version, file_id, nonce_salt, created_at,
        // expires_at, reserved_flags) or zeroing nonce_salt or setting reserved_flags != 0 fails.
        for off in [0usize, 8, 12, 28, 36, 44, 52] {
            let mut bad = orig.clone();
            bad[off] ^= 0x01;
            std::fs::write(&path, &bad).unwrap();
            assert!(
                matches!(
                    store.unseal_persistent_at(&handle, 4, now + 10, ttl),
                    Err(PersistentUnsealError::CorruptedOrUntrusted(_))
                ),
                "tampered header offset {off} must fail closed"
            );
        }
        // Even if handle matches tampered expires_at/created_at, GCM AAD rejects it!
        {
            let mut bad = orig.clone();
            let forged_exp = now + 999_999;
            bad[44..52].copy_from_slice(&forged_exp.to_le_bytes());
            std::fs::write(&path, &bad).unwrap();
            let mut forged_h = handle.clone();
            forged_h.expires_at = forged_exp;
            assert!(matches!(
                store.unseal_persistent_at(&forged_h, 4, now + 10, 999_999),
                Err(PersistentUnsealError::CorruptedOrUntrusted(_))
            ));
        }
        // Zero nonce_salt rejected.
        {
            let mut bad = orig.clone();
            bad[28..36].fill(0);
            std::fs::write(&path, &bad).unwrap();
            assert!(matches!(
                store.unseal_persistent_at(&handle, 4, now + 10, ttl),
                Err(PersistentUnsealError::CorruptedOrUntrusted(_))
            ));
        }
        // Restore valid file.
        std::fs::write(&path, &orig).unwrap();

        // 4. TTL expiry checks: exact deadline, lowered max_ttl_secs, zero now_secs, future created_at.
        assert!(matches!(
            store.unseal_persistent_at(&handle, 4, now + ttl, ttl),
            Err(PersistentUnsealError::Expired)
        ));
        assert!(matches!(
            store.unseal_persistent_at(&handle, 4, now + 60, 60),
            Err(PersistentUnsealError::Expired)
        ));
        assert!(matches!(
            store.unseal_persistent_at(&handle, 4, now + 10, 0),
            Err(PersistentUnsealError::Expired)
        ));
        assert!(matches!(
            store.unseal_persistent_at(&handle, 4, 0, ttl),
            Err(PersistentUnsealError::Expired)
        ));
        assert!(matches!(
            store.unseal_persistent_at(&handle, 4, now - 301, ttl),
            Err(PersistentUnsealError::Expired)
        ));

        // 5. KeyLocked vs KeyUnavailable vs wrong key.
        keyring.set_locked(true);
        assert!(matches!(
            store.unseal_persistent_at(&handle, 4, now + 10, ttl),
            Err(PersistentUnsealError::KeyLocked(_))
        ));
        keyring.set_locked(false);

        keyring.set_auth_failed(true);
        assert!(matches!(
            store.unseal_persistent_at(&handle, 4, now + 10, ttl),
            Err(PersistentUnsealError::KeyUnavailable(_))
        ));
        keyring.set_auth_failed(false);

        // Deleted/missing key -> KeyUnavailable; rotated key -> CorruptedOrUntrusted.
        let other_keyring = Arc::new(InMemoryKeyring::new());
        let other_store = PersistentSealStore::with_keyring(state_dir.clone(), other_keyring.clone());
        assert!(matches!(
            other_store.unseal_persistent_at(&handle, 4, now + 10, ttl),
            Err(PersistentUnsealError::KeyUnavailable(_))
        ));
        other_keyring.load_or_create_key(other_store.account()).unwrap();
        assert!(matches!(
            other_store.unseal_persistent_at(&handle, 4, now + 10, ttl),
            Err(PersistentUnsealError::CorruptedOrUntrusted(_))
        ));

        // Missing file -> NotFound.
        let mut missing_h = handle.clone();
        missing_h.file_name = "persist-pane-4-999-0000000000000000.seal".into();
        assert!(matches!(
            store.unseal_persistent_at(&missing_h, 4, now + 10, ttl),
            Err(PersistentUnsealError::NotFound)
        ));

        // Reject ttl_secs == 0 on seal.
        assert!(store.seal_persistent_at(4, b"x", now, 0).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn file_keyring_and_persistent_store_enforce_symlinks_permissions_hardlinks_and_sweep() {
        let root = temp_dir("persist-symlinks");
        let state_dir = root.join("state");
        let key_dir = root.join("keys");
        let keyring = Arc::new(FileKeyring::new(key_dir.clone()));
        let store = PersistentSealStore::with_keyring(state_dir.clone(), keyring.clone());
        let now = 1_700_000_000u64;
        let ttl = 3600u64;

        // Before key creation, load_key returns Ok(None) without creating key_dir.
        assert!(keyring.load_key(store.account()).unwrap().is_none());
        assert!(!key_dir.exists());

        let s_keep = store.seal_persistent_at(1, b"keep-me", now, ttl).unwrap();
        let s_orphan = store.seal_persistent_at(2, b"orphan", now, ttl).unwrap();
        let s_expired = store
            .seal_persistent_at(3, b"expired", now.saturating_sub(4000), 100)
            .unwrap();
        let s_bad_perm = store.seal_persistent_at(4, b"bad-perm", now, ttl).unwrap();
        let s_hardlink = store.seal_persistent_at(5, b"hardlink", now, ttl).unwrap();

        // Key file in FileKeyring has 0o600 and 0o700 dir.
        let (key_name, _) = FileKeyring::key_filenames(store.account()).unwrap();
        let key_path = key_dir.join(&key_name);
        assert_eq!(
            std::fs::metadata(&key_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Bad key file permissions (0o644) -> load_key fails closed.
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            keyring.load_key(store.account()).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Symlinked key file -> load_key fails closed.
        let decoy_key = root.join("decoy.key");
        std::fs::write(&decoy_key, [9u8; 32]).unwrap();
        let saved_key_bytes = std::fs::read(&key_path).unwrap();
        std::fs::remove_file(&key_path).unwrap();
        std::os::unix::fs::symlink(&decoy_key, &key_path).unwrap();
        assert!(keyring.load_key(store.account()).is_err());
        std::fs::remove_file(&key_path).unwrap();
        std::fs::write(&key_path, &saved_key_bytes).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Symlinked .seal file, bad perms (0o644), and hardlink (st_nlink > 1) are rejected on
        // unseal AND removed by sweep_persistent_at without touching decoy targets.
        let seal_dir = store.dir();
        let decoy_target = root.join("decoy-target.txt");
        std::fs::write(&decoy_target, b"do-not-delete").unwrap();
        std::os::unix::fs::symlink(&decoy_target, seal_dir.join("sym.seal")).unwrap();

        let bad_perm_path = seal_dir.join(&s_bad_perm.file_name);
        std::fs::set_permissions(&bad_perm_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            store.unseal_persistent_at(&s_bad_perm.clone().into(), 4, now + 10, ttl),
            Err(PersistentUnsealError::CorruptedOrUntrusted(_))
        ));

        let hl_path = seal_dir.join(&s_hardlink.file_name);
        let hl_alias = root.join("alias.seal");
        std::fs::hard_link(&hl_path, &hl_alias).unwrap();
        assert!(matches!(
            store.unseal_persistent_at(&s_hardlink.clone().into(), 5, now + 10, ttl),
            Err(PersistentUnsealError::CorruptedOrUntrusted(_))
        ));

        let mut referenced = HashSet::new();
        referenced.insert(s_keep.file_name.clone());
        referenced.insert(s_expired.file_name.clone());
        referenced.insert(s_bad_perm.file_name.clone());
        referenced.insert(s_hardlink.file_name.clone());
        referenced.insert("sym.seal".to_owned());

        let swept = store.sweep_persistent_at(&referenced, now + 10, ttl).unwrap();
        assert_eq!(swept, 5, "orphan + expired + sym + bad_perm + hardlink swept");
        assert!(seal_dir.join(&s_keep.file_name).exists());
        assert!(!seal_dir.join(&s_orphan.file_name).exists());
        assert!(!seal_dir.join(&s_expired.file_name).exists());
        assert!(!bad_perm_path.exists());
        assert!(!hl_path.exists());
        assert!(!seal_dir.join("sym.seal").exists());
        assert!(decoy_target.exists(), "symlink target must remain untouched");
        assert!(hl_alias.exists(), "external hardlink target remains untouched");

        // Unsealing kept file still succeeds after sweep.
        assert_eq!(
            store
                .unseal_persistent_at(&s_keep.clone().into(), 1, now + 10, ttl)
                .unwrap(),
            b"keep-me"
        );

        // wipe_all_persistent removes remaining entries; symlinked scrollback-sealed fails closed.
        let wiped = store.wipe_all_persistent().unwrap();
        assert_eq!(wiped, 1);
        assert!(!seal_dir.join(&s_keep.file_name).exists());

        std::fs::remove_dir_all(&seal_dir).unwrap();
        let alt_seal = root.join("alt-seal-dir");
        std::fs::create_dir_all(&alt_seal).unwrap();
        std::fs::set_permissions(&alt_seal, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&alt_seal, &seal_dir).unwrap();
        assert!(store.seal_persistent_at(1, b"x", now, ttl).is_err());
        assert!(store.wipe_all_persistent().is_err());

        // delete_key removes key file cleanly.
        keyring.delete_key(store.account()).unwrap();
        assert!(keyring.load_key(store.account()).unwrap().is_none());

        // Concurrent FileKeyring::load_or_create_key across 8 threads returns the same key.
        let conc_dir = root.join("conc-keys");
        let conc_keyring = Arc::new(FileKeyring::new(conc_dir));
        let keys: Vec<[u8; KEY_LEN]> = (0..8)
            .map(|_| {
                let kr = Arc::clone(&conc_keyring);
                let acc = store.account().to_owned();
                std::thread::spawn(move || kr.load_or_create_key(&acc).unwrap().0)
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        assert!(keys.iter().all(|k| *k == keys[0]));

        let _ = std::fs::remove_dir_all(&root);
    }
}
