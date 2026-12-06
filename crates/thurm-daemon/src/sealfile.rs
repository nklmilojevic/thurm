//! Ephemeral RAM-only AES-256-GCM sealed temp files for idle scrollback suspension.
//!
//! Each daemon instance generates a single 256-bit key in memory from `/dev/urandom` and zeroizes
//! it on drop. Sealed files live in a private `0o700` directory (`<state_dir>/suspend`) opened
//! strictly with `O_NOFOLLOW`, `O_CREAT | O_EXCL`, `0o600`, and standard `read`/`write` (never
//! `mmap`). After a crash or reboot, the key is gone forever and [`SealStore::sweep_stale_files`]
//! unlinks any orphaned files.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering, compiler_fence};

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

const MAGIC: &[u8; 8] = b"THURMSUS";
const VERSION: u32 = 1;
const KEY_LEN: usize = 32;
const FILE_ID_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = MAGIC.len() + 4 + FILE_ID_LEN + NONCE_LEN;
const AAD_LEN: usize = MAGIC.len() + 4 + FILE_ID_LEN + 8 + 1;
const CHUNK_PLAIN_CAP: usize = 64 * 1024;
const MAX_CHUNKS: u64 = 1_048_576;

pub(crate) const DEFAULT_MAX_SEALED_FILE_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_PLAIN_BYTES: usize = 128 * 1024 * 1024;

/// Ephemeral 256-bit key kept only in RAM and zeroized on drop.
pub(crate) struct SealKey([u8; KEY_LEN]);

impl SealKey {
    pub(crate) fn generate() -> io::Result<Self> {
        let mut key = [0u8; KEY_LEN];
        read_random(&mut key)?;
        Ok(Self(key))
    }
}

impl Drop for SealKey {
    fn drop(&mut self) {
        for b in &mut self.0 {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        compiler_fence(Ordering::SeqCst);
    }
}

impl std::fmt::Debug for SealKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SealKey").field(&"[REDACTED]").finish()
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

    /// Removes orphaned `.seal` files left by an earlier crashed daemon (their key is gone).
    pub(crate) fn sweep_stale_files(&self) -> io::Result<usize> {
        let dir_fd = match self.open_private_dir_fd() {
            Ok(fd) => fd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let mut dir_stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(dir_fd.as_raw_fd(), &mut dir_stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let Ok(meta) = std::fs::symlink_metadata(&self.dir) else {
            return Ok(0);
        };
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != dir_stat.st_dev as u64 || meta.ino() != dir_stat.st_ino as u64 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "suspend directory changed during sweep",
            ));
        }
        let mut removed = 0usize;
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if validate_rel_filename(name_str).is_err() || !name_str.ends_with(".seal") {
                continue;
            }
            if let Ok(name_c) = CString::new(name.as_bytes()) {
                let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name_c.as_ptr(), 0) };
                if rc == 0 {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    /// Compresses (`gzip`) and encrypts (`AES-256-GCM`, chunked) `plaintext` into a new
    /// exclusive `0o600` file inside `self.dir`, returning `(filename, sealed_file_bytes)`.
    pub(crate) fn seal(&self, pane_id: u64, plaintext: &[u8]) -> io::Result<(String, u64)> {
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
        let mut base_nonce = [0u8; NONCE_LEN];
        read_random(&mut base_nonce)?;

        let sealed = encrypt_chunks(&self.key, &file_id, &base_nonce, &compressed, self.max_sealed_bytes)?;
        let sealed_len = sealed.len() as u64;

        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let id_hex: String = file_id[..8].iter().map(|b| format!("{b:02x}")).collect();
        let filename = format!("pane-{pane_id}-{seq}-{id_hex}.seal");
        validate_rel_filename(&filename)?;
        let name_c = CString::new(filename.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid filename"))?;

        let dir_fd = self.ensure_private_dir_fd()?;
        let file_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                name_c.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_WRONLY | libc::O_CLOEXEC,
                0o600,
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
        Ok((filename, sealed_len))
    }

    /// Reads, verifies, decrypts, and decompresses `filename` from `self.dir`.
    pub(crate) fn unseal(&self, filename: &str) -> io::Result<Vec<u8>> {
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

        let compressed = decrypt_reader(&self.key, &mut file, self.max_sealed_bytes)?;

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
    if st.st_size < 0 || (st.st_size as u64) > max_bytes {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("sealed file size ({}) exceeds limit ({max_bytes})", st.st_size),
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

fn read_random(buf: &mut [u8]) -> io::Result<()> {
    File::open("/dev/urandom")?.read_exact(buf)
}

fn chunk_nonce(base: &[u8; NONCE_LEN], chunk_index: u64) -> io::Result<[u8; NONCE_LEN]> {
    if chunk_index >= MAX_CHUNKS {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "chunk index exceeds bound",
        ));
    }
    let mut nonce = *base;
    let idx = chunk_index.to_le_bytes();
    for i in 0..8 {
        nonce[4 + i] ^= idx[i];
    }
    Ok(nonce)
}

fn chunk_aad(file_id: &[u8; FILE_ID_LEN], chunk_index: u64, is_final: bool) -> [u8; AAD_LEN] {
    let mut aad = [0u8; AAD_LEN];
    aad[..8].copy_from_slice(MAGIC);
    aad[8..12].copy_from_slice(&VERSION.to_le_bytes());
    aad[12..28].copy_from_slice(file_id);
    aad[28..36].copy_from_slice(&chunk_index.to_le_bytes());
    aad[36] = u8::from(is_final);
    aad
}

fn encrypt_chunks(
    key: &SealKey,
    file_id: &[u8; FILE_ID_LEN],
    base_nonce: &[u8; NONCE_LEN],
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
    out.extend_from_slice(base_nonce);

    let chunks: Vec<&[u8]> = if compressed.is_empty() {
        vec![&[]]
    } else {
        compressed.chunks(CHUNK_PLAIN_CAP).collect()
    };
    let last = chunks.len() - 1;
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let chunk_index = idx as u64;
        let is_final = idx == last;
        let nonce = chunk_nonce(base_nonce, chunk_index)?;
        let aad = chunk_aad(file_id, chunk_index, is_final);
        let ct = cipher
            .encrypt(&nonce.into(), Payload { msg: chunk, aad: &aad })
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
    let mut base_nonce = [0u8; NONCE_LEN];
    base_nonce.copy_from_slice(&header[28..40]);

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

        let nonce = chunk_nonce(&base_nonce, chunk_index)?;
        let aad = chunk_aad(&file_id, chunk_index, is_final);
        let pt = cipher
            .decrypt(
                &nonce.into(),
                Payload {
                    msg: &ct_buf,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    "sealed chunk authentication failed",
                )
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
        let dir = std::env::temp_dir().join(format!(
            "thurm-sealfile-{name}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn roundtrip_empty_small_and_multichunk() {
        let root = temp_dir("roundtrip");
        let store = SealStore::new(root.join("suspend")).unwrap();

        // Empty
        let (f0, _) = store.seal(1, b"").unwrap();
        assert_eq!(store.unseal(&f0).unwrap(), b"");

        // Small
        let small = b"hello scrollback \x1b[32mgreen\x1b[0m\r\n";
        let (f1, _) = store.seal(2, small).unwrap();
        assert_eq!(store.unseal(&f1).unwrap(), small);

        // Multi-chunk (> 64 KiB even after gzip by using pseudo-random incompressible bytes)
        let mut big = vec![0u8; 200 * 1024];
        read_random(&mut big).unwrap();
        let (f2, bytes) = store.seal(3, &big).unwrap();
        assert!(bytes > CHUNK_PLAIN_CAP as u64);
        assert_eq!(store.unseal(&f2).unwrap(), big);

        // Permissions are strictly 0o600 on file and 0o700 on directory.
        let dir_mode = std::fs::metadata(store.dir()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = std::fs::metadata(store.dir().join(&f2))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);

        store.remove(&f0);
        store.remove(&f1);
        store.remove(&f2);
        assert!(!store.dir().join(&f2).exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wrong_key_cannot_unseal() {
        let root = temp_dir("wrong-key");
        let dir = root.join("suspend");
        let store_a = SealStore::new(dir.clone()).unwrap();
        let store_b = SealStore::new(dir).unwrap();

        let (file, _) = store_a.seal(1, b"secret token=hunter2").unwrap();
        let err = store_b.unseal(&file).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tamper_detection_covers_header_ciphertext_tag_swap_truncate_trailing_and_splice() {
        let root = temp_dir("tamper");
        let dir = root.join("suspend");
        let store = SealStore::new(dir.clone()).unwrap();

        let mut big = vec![0u8; 160 * 1024];
        read_random(&mut big).unwrap();
        let (file, _) = store.seal(1, &big).unwrap();
        let path = dir.join(&file);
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

        // 1. Corrupt header magic / version / file_id / base_nonce
        for off in [0usize, 8, 12, 28] {
            let mut bad = orig.clone();
            bad[off] ^= 0x01;
            std::fs::write(&path, &bad).unwrap();
            assert!(store.unseal(&file).is_err(), "header byte {off} undetected");
        }

        // 2. Corrupt ciphertext inside first chunk
        {
            let mut bad = orig.clone();
            bad[chunks[0].0 + 5] ^= 0x80;
            std::fs::write(&path, &bad).unwrap();
            assert!(store.unseal(&file).is_err());
        }

        // 3. Corrupt GCM tag (last byte of first chunk)
        {
            let mut bad = orig.clone();
            bad[chunks[0].1 - 1] ^= 0x40;
            std::fs::write(&path, &bad).unwrap();
            assert!(store.unseal(&file).is_err());
        }

        // 4. Swap chunks 0 and 1
        {
            let mut bad = Vec::new();
            bad.extend_from_slice(&orig[..HEADER_LEN]);
            bad.extend_from_slice(&orig[chunks[1].0..chunks[1].1]);
            bad.extend_from_slice(&orig[chunks[0].0..chunks[0].1]);
            std::fs::write(&path, &bad).unwrap();
            assert!(store.unseal(&file).is_err());
        }

        // 5. Truncate final chunk
        {
            let bad = &orig[..chunks[chunks.len() - 1].0];
            std::fs::write(&path, bad).unwrap();
            assert!(store.unseal(&file).is_err());
        }

        // 6. Trailing garbage after final chunk
        {
            let mut bad = orig.clone();
            bad.push(0x00);
            std::fs::write(&path, &bad).unwrap();
            assert!(store.unseal(&file).is_err());
        }

        // 7. Cross-file chunk splice (same key, different file_id)
        {
            let (other_file, _) = store.seal(2, &big).unwrap();
            let other = std::fs::read(dir.join(&other_file)).unwrap();
            let other_ct_len =
                u32::from_le_bytes(other[HEADER_LEN..HEADER_LEN + 4].try_into().unwrap()) as usize;
            let mut bad = Vec::new();
            bad.extend_from_slice(&orig[..HEADER_LEN]);
            bad.extend_from_slice(&other[HEADER_LEN..HEADER_LEN + 5 + other_ct_len]);
            bad.extend_from_slice(&orig[chunks[1].0..]);
            std::fs::write(&path, &bad).unwrap();
            assert!(store.unseal(&file).is_err());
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
        let (file, sealed_bytes) = writer.seal(1, &zeros).unwrap();
        assert!(sealed_bytes < 4096);

        // Enforce a 16 KiB uncompressed limit sharing the same key.
        let reader = SealStore {
            dir,
            key: SealKey(writer.key.0),
            seq: AtomicU64::new(100),
            max_sealed_bytes: 1024 * 1024,
            max_plain_bytes: 16 * 1024,
        };
        let err = reader.unseal(&file).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_symlinks_bad_permissions_and_sweeps_stale_files() {
        let root = temp_dir("symlinks");
        let dir = root.join("suspend");
        let store = SealStore::new(dir.clone()).unwrap();

        let (file, _) = store.seal(1, b"live-data").unwrap();

        // Symlink as sealed file is rejected via O_NOFOLLOW.
        let target = root.join("decoy.txt");
        std::fs::write(&target, b"decoy").unwrap();
        let sym = "sym.seal";
        std::os::unix::fs::symlink(&target, dir.join(sym)).unwrap();
        assert!(store.unseal(sym).is_err());

        // Overly permissive file mode (0o644) is rejected by fstat check.
        let path = dir.join(&file);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            store.unseal(&file).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(store.unseal(&file).unwrap(), b"live-data");

        // Stale file sweep removes orphaned `.seal` files and symlinks without touching decoy target.
        let swept = store.sweep_stale_files().unwrap();
        assert!(swept >= 2, "swept={swept}");
        assert!(!path.exists());
        assert!(!dir.join(sym).exists());
        assert!(target.exists());

        // Symlink as suspend directory itself is rejected.
        let _ = std::fs::remove_dir_all(&dir);
        let alt_dir = root.join("real-dir");
        std::fs::create_dir_all(&alt_dir).unwrap();
        std::fs::set_permissions(&alt_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&alt_dir, &dir).unwrap();
        assert!(store.seal(1, b"x").is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
