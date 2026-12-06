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
pub(crate) const FILE_ID_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const FILE_SEQ_LEN: usize = 8;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = MAGIC.len() + 4 + FILE_ID_LEN + FILE_SEQ_LEN;
const AAD_LEN: usize = MAGIC.len() + 4 + 8 + FILE_ID_LEN + 8 + 1;
const CHUNK_PLAIN_CAP: usize = 64 * 1024;
const MAX_CHUNKS: u64 = 1_048_576;

pub(crate) const DEFAULT_MAX_SEALED_FILE_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_PLAIN_BYTES: usize = 128 * 1024 * 1024;

/// Metadata returned when sealing a pane's scrollback to [`SealStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SealedFile {
    pub(crate) file_name: String,
    pub(crate) file_id: [u8; FILE_ID_LEN],
    pub(crate) sealed_bytes: u64,
}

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
        struct DirGuard(*mut libc::DIR);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                unsafe { libc::closedir(self.0) };
            }
        }
        let _dir_guard = DirGuard(dirp);

        let my_pid = std::process::id() as libc::pid_t;
        let mut removed = 0usize;
        loop {
            let ent = unsafe { libc::readdir(dirp) };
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
        let mut live_child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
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
}
