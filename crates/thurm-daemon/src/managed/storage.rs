//! One encrypted snapshot per daemon. An empty save deletes the snapshot.
//! Expiration is measured from the last save and enforced on load.
use crate::sealfile::{self, KeyringBackend, SealKey};
use parking_lot::Mutex;
use std::ffi::CStr;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const TTL: u64 = 30 * 24 * 60 * 60;
const LIMIT: u64 = 32 * 1024 * 1024;
const STATE: &CStr = c"state.seal";
const TEMP: &CStr = c"state.tmp";

pub(super) struct Storage(Option<Mutex<Disk>>);

struct Disk {
    dir: File,
    key: SealKey,
    // An existing snapshot must authenticate before it can be replaced.
    writable: bool,
}

impl Storage {
    pub(super) fn memory() -> Self {
        Self(None)
    }

    pub(super) fn persistent(&self) -> bool {
        self.0.is_some()
    }

    pub(super) fn open(state_dir: &Path) -> Result<Self, String> {
        let ring = sealfile::default_keyring().map_err(message)?;
        Self::with_keyring(state_dir, ring.as_ref()).map_err(message)
    }

    pub(super) fn with_keyring(state_dir: &Path, ring: &dyn KeyringBackend) -> io::Result<Self> {
        let parent = sealfile::private_dir_walk(state_dir, true)?;
        let name = c"managed-chat";
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            let e = io::Error::last_os_error();
            if e.kind() != ErrorKind::AlreadyExists {
                return Err(e);
            }
        } else {
            File::from(parent.try_clone()?).sync_all()?;
        }
        let dir = File::from(sealfile::open_private_dir_at_nofollow(
            &parent,
            name,
            "managed chat",
        )?);
        sealfile::flock_retry(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB)?;
        // A crash before rename leaves only an uncommitted encrypted file.
        unlink(&dir, TEMP)?;
        let existing = snapshot(&dir)?.is_some();
        let account = format!(
            "managed-chat:{}",
            sealfile::persistent_keyring_account(state_dir)
        );
        let key = if existing {
            ring.load_key(&account)?
                .ok_or_else(|| io::Error::other("missing managed chat key"))?
        } else {
            ring.load_or_create_key(&account)?
        };
        Ok(Self(Some(Mutex::new(Disk {
            dir,
            key,
            writable: !existing,
        }))))
    }

    pub(super) fn load(&self) -> Result<Option<Vec<u8>>, String> {
        let Some(disk) = &self.0 else { return Ok(None) };
        disk.lock().load(now()?).map_err(message)
    }

    pub(super) fn save(&self, bytes: &[u8]) -> Result<(), String> {
        let Some(disk) = &self.0 else { return Ok(()) };
        disk.lock().save(bytes, now()?).map_err(message)
    }
}

fn message(err: io::Error) -> String {
    format!("managed chat storage: {err}")
}

fn now() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| "invalid system clock".to_owned())
}

fn snapshot(dir: &File) -> io::Result<Option<File>> {
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            STATE.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(e)
        };
    }
    let file = unsafe { File::from_raw_fd(fd) };
    sealfile::verify_private_regular_fd(fd, LIMIT)?;
    Ok(Some(file))
}

fn unlink(dir: &File, name: &CStr) -> io::Result<()> {
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        let e = io::Error::last_os_error();
        if e.kind() != ErrorKind::NotFound {
            return Err(e);
        }
        return Ok(());
    }
    dir.sync_all()
}

impl Disk {
    fn load(&mut self, now: u64) -> io::Result<Option<Vec<u8>>> {
        self.writable = false;
        let result = if let Some(file) = snapshot(&self.dir)? {
            let bytes = self
                .key
                .unseal_chat(file.take(LIMIT + 1), now, TTL, LIMIT)?;
            if bytes.is_none() {
                unlink(&self.dir, STATE)?;
            }
            bytes
        } else {
            None
        };
        self.writable = true;
        Ok(result)
    }

    fn save(&self, bytes: &[u8], now: u64) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::other("load managed chat state before saving"));
        }
        snapshot(&self.dir)?;
        if bytes.is_empty() {
            return unlink(&self.dir, STATE);
        }
        if bytes.len() as u64 > LIMIT {
            return Err(io::Error::other("managed chat snapshot exceeds 32 MiB"));
        }
        let sealed = self.key.seal_chat(bytes, now, TTL, LIMIT)?;
        let dir = self.dir.as_raw_fd();
        let fd = unsafe {
            libc::openat(
                dir,
                TEMP.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        let mut commit = || {
            sealfile::verify_private_regular_fd(fd, LIMIT)?;
            file.write_all(&sealed)?;
            file.sync_all()?;
            if unsafe { libc::renameat(dir, TEMP.as_ptr(), dir, STATE.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        };
        if let Err(e) = commit() {
            let _ = unlink(&self.dir, TEMP);
            return Err(e);
        }
        self.dir.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sealfile::{FileKeyring, InMemoryKeyring};
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};
    use std::path::PathBuf;

    struct Fixture {
        root: PathBuf,
        ring: InMemoryKeyring,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "managed-storage-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            Self {
                root,
                ring: InMemoryKeyring::new(),
            }
        }

        fn open(&self) -> io::Result<Storage> {
            Storage::with_keyring(&self.root, &self.ring)
        }

        fn path(&self) -> PathBuf {
            self.root.join("managed-chat/state.seal")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[test]
    fn memory_does_not_retain_snapshots() {
        let storage = Storage::memory();
        assert!(!storage.persistent());
        storage.save(b"test").unwrap();
        assert!(storage.load().unwrap().is_none());
    }

    #[test]
    fn one_writer_recovers_committed_ciphertext_and_deletes() {
        let f = Fixture::new();
        let store = f.open().unwrap();
        assert!(store.persistent());
        assert!(store.load().unwrap().is_none());
        assert_eq!(f.open().err().unwrap().kind(), ErrorKind::WouldBlock);
        let secret = b"synthetic private transcript";
        store.save(secret).unwrap();
        let first = fs::read(f.path()).unwrap();
        assert!(!first.windows(secret.len()).any(|s| s == secret));
        assert_eq!(fs::metadata(f.path()).unwrap().mode() & 0o777, 0o600);
        store.save(secret).unwrap();
        assert_ne!(fs::read(f.path()).unwrap(), first);
        let temp = f.root.join("managed-chat/state.tmp");
        fs::write(&temp, &first[..20]).unwrap();
        assert!(store.save(b"uncommitted").is_err());
        drop(store);
        let reopened = f.open().unwrap();
        assert!(!temp.exists());
        let intact = fs::read(f.path()).unwrap();
        assert!(reopened.save(b"before load").is_err());
        assert_eq!(fs::read(f.path()).unwrap(), intact);
        assert_eq!(reopened.load().unwrap().unwrap(), secret);
        reopened.save(&[]).unwrap();
        assert!(!f.path().exists());
        drop(reopened);
        assert!(f.open().unwrap().load().unwrap().is_none());
    }

    #[test]
    fn unavailable_key_or_tampering_never_resets_history() {
        let f = Fixture::new();
        f.open().unwrap().save(b"prior").unwrap();
        let original = fs::read(f.path()).unwrap();
        f.ring.set_locked(true);
        assert!(f.open().is_err());
        f.ring.set_locked(false);
        assert!(Storage::with_keyring(&f.root, &InMemoryKeyring::new()).is_err());
        assert_eq!(fs::read(f.path()).unwrap(), original);
        for offset in [44, original.len() - 1] {
            let mut corrupted = original.clone();
            corrupted[offset] ^= 128;
            fs::write(f.path(), &corrupted).unwrap();
            let store = f.open().unwrap();
            assert!(store.load().is_err());
            assert!(store.save(b"new").is_err());
            assert_eq!(fs::read(f.path()).unwrap(), corrupted);
        }
    }

    #[test]
    fn expiry_authenticates_deadline_and_unlinks_at_thirty_days() {
        let f = Fixture::new();
        let store = f.open().unwrap();
        let mut disk = store.0.as_ref().unwrap().lock();
        let start = 1_800_000_000;
        disk.save(b"old", start).unwrap();
        assert!(disk.load(start - 301).is_err());
        assert_eq!(disk.load(start + TTL - 1).unwrap().unwrap(), b"old");
        assert!(disk.load(start + TTL).unwrap().is_none());
        assert!(!f.path().exists());
    }

    #[test]
    fn refuses_links_in_state_and_key_paths() {
        let f = Fixture::new();
        let alias = f.root.join("alias");
        symlink(&f.root, &alias).unwrap();
        assert!(Storage::with_keyring(&alias.join("nested"), &f.ring).is_err());
        assert!(
            FileKeyring::new(alias.join("nested"))
                .load_or_create_key("test")
                .is_err()
        );
        assert!(!f.root.join("nested").exists());
        let dir = f.root.join("managed-chat");
        symlink(&f.root, &dir).unwrap();
        assert!(f.open().is_err());
        fs::remove_file(&dir).unwrap();
        let store = f.open().unwrap();
        let target = f.root.join("target");
        fs::write(&target, b"untouched").unwrap();
        symlink(&target, f.path()).unwrap();
        assert!(store.save(b"data").is_err());
        assert!(store.load().is_err());
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
        fs::remove_file(f.path()).unwrap();
        assert!(store.load().unwrap().is_none());
        store.save(b"data").unwrap();
        fs::hard_link(f.path(), f.root.join("linked")).unwrap();
        assert!(store.load().is_err());
    }

    #[test]
    fn cap_includes_envelope_and_failed_save_preserves_previous_state() {
        let f = Fixture::new();
        let store = f.open().unwrap();
        // v2 header and 512 records with length, final flag and GCM tag.
        let max = LIMIT as usize - 56 - 512 * (4 + 1 + 16);
        let bytes = vec![7; LIMIT as usize + 1];
        store.save(&bytes[..max]).unwrap();
        assert_eq!(fs::metadata(f.path()).unwrap().len(), LIMIT);
        assert!(store.save(&bytes[..max + 1]).is_err());
        assert!(store.save(&bytes).is_err());
        assert_eq!(store.load().unwrap().unwrap(), &bytes[..max]);
        File::options()
            .write(true)
            .open(f.path())
            .unwrap()
            .set_len(LIMIT + 1)
            .unwrap();
        assert!(store.load().is_err());
    }
}
