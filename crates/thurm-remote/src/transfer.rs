//! Files to and from a host's daemon ([`thurm_proto::CAP_TRANSFER`]), each on a byte stream of
//! its own: dropped and pasted files go up as one batch the daemon types the paths of once all
//! have landed; a file in a remote pane comes back to read here.

use std::collections::HashSet;
use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use thurm_client::stream::{self, StreamOpener, StreamReader, StreamWriter, UnixSocketOpener};
use thurm_client::{Client, ClientError};
use thurm_proto::stream::{MAX_DATA, StreamClose};
use thurm_proto::{
    CAP_COPY, CAP_TRANSFER, CAP_TRANSFER_CWD, DownloadInfo, MAX_UPLOAD_BATCH,
    MAX_UPLOAD_BATCH_BYTES, MAX_UPLOAD_DEPTH, PaneId, UploadBatch, UploadDestination,
    UploadEntryKind,
};

/// A host's daemon: the connection that asks, and the socket streams open on (the tunnel's
/// local end for a remote host).
#[derive(Clone, Copy)]
pub struct Host<'a> {
    pub client: &'a Client,
    pub socket: &'a Path,
}

/// Stops a transfer from another thread.
type WakeSlotInner = (parking_lot::Mutex<bool>, parking_lot::Condvar);
type WakeSlot = Arc<WakeSlotInner>;

fn new_wake_slot() -> WakeSlot {
    Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()))
}

fn wake_slot(slot: &WakeSlot) {
    let mut fired = slot.0.lock();
    *fired = true;
    slot.1.notify_all();
}

#[derive(Default)]
struct CancelState {
    cancelled: AtomicBool,
    waiters: parking_lot::Mutex<Vec<std::sync::Weak<WakeSlotInner>>>,
}

#[derive(Clone, Default)]
pub struct Cancel(Arc<CancelState>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
        let live: Vec<WakeSlot> = {
            let mut waiters = self.0.waiters.lock();
            let mut out = Vec::with_capacity(waiters.len());
            waiters.retain(|w| {
                if let Some(slot) = w.upgrade() {
                    out.push(slot);
                    true
                } else {
                    false
                }
            });
            out
        };
        for slot in live {
            wake_slot(&slot);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    fn subscribe(&self, slot: &WakeSlot) {
        {
            let mut waiters = self.0.waiters.lock();
            waiters.retain(|w| w.strong_count() > 0);
            waiters.push(Arc::downgrade(slot));
        }
        if self.is_cancelled() {
            wake_slot(slot);
        }
    }
}

#[derive(Clone)]
struct CancelPair {
    external: Cancel,
    internal: Cancel,
}

impl CancelPair {
    fn from_external(cancel: &Cancel) -> Self {
        Self {
            external: cancel.clone(),
            internal: Cancel::default(),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.external.is_cancelled() || self.internal.is_cancelled()
    }

    fn subscribe(&self, slot: &WakeSlot) {
        self.external.subscribe(slot);
        self.internal.subscribe(slot);
    }
}

const MAX_CONCURRENT_UPLOADS: usize = 4;

/// Controls where and how [`upload_with_options`] / [`upload_on_with_options`] sends items.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadOptions {
    pub destination: UploadDestination,
    pub allow_folders: bool,
}

/// A file to send.
#[derive(Clone, Debug)]
pub enum Upload {
    /// A file on this machine, sent under its own name.
    Path(PathBuf),
    /// A file on this machine, sent as `name` (a pasted image saved under a temporary name).
    Named { name: String, path: PathBuf },
    /// Bytes, sent as `name`.
    Data { name: String, data: Vec<u8> },
}

/// How far a transfer got.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferErrorKind {
    FileChanged,
    NoSpace,
    Disconnected,
    TerminalClosed,
}

impl TransferErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FileChanged => "file_changed",
            Self::NoSpace => "no_space",
            Self::Disconnected => "disconnected",
            Self::TerminalClosed => "terminal_closed",
        }
    }
}

#[derive(Debug)]
pub enum TransferError {
    /// The host's daemon cannot take or send files (an older version).
    Unsupported,
    Cancelled,
    /// A folder was given; only files are sent.
    Folder(String),
    /// The file is larger than the caller takes.
    TooLarge {
        size: u64,
        max: u64,
    },
    /// Reading or writing here.
    Local(String),
    /// The daemon refused, or the stream failed.
    Remote(String),
    /// Nothing is at the path asked for ([`thurm_proto::DOWNLOAD_NOT_FOUND`]).
    NotFound(String),
}

impl TransferError {
    pub fn kind(&self) -> Option<TransferErrorKind> {
        match self {
            Self::Local(msg) => {
                if msg.contains("changed since it was chosen")
                    || msg.contains("grew while it was sent")
                    || msg.contains("got shorter while it was sent")
                    || msg.contains("changed while it was sent")
                {
                    return Some(TransferErrorKind::FileChanged);
                }
                let lower = msg.to_ascii_lowercase();
                if lower.contains("no space left on device") || lower.contains("disk quota exceeded") {
                    return Some(TransferErrorKind::NoSpace);
                }
                None
            }
            Self::Remote(msg) => {
                if msg.contains("bytes announced arrived") {
                    return Some(TransferErrorKind::FileChanged);
                }
                let lower = msg.to_ascii_lowercase();
                if msg.contains("not enough free space")
                    || msg.contains("too few more files")
                    || msg.contains("not enough space in")
                    || lower.contains("no space left on device")
                    || lower.contains("disk quota exceeded")
                {
                    return Some(TransferErrorKind::NoSpace);
                }
                if msg.contains("This terminal has closed")
                    || msg.contains("no such pane:")
                    || msg.contains("no pane ")
                {
                    return Some(TransferErrorKind::TerminalClosed);
                }
                if msg.contains("the connection was lost")
                    || msg.contains("connection to thurmd lost")
                    || msg.contains("cannot connect to thurmd:")
                    || msg.contains("thurmd did not answer in time")
                    || msg.contains("the upload stalled")
                    || msg.contains("the upload's stream ended")
                    || msg.contains("the app sending the files went away")
                    || lower.contains("broken pipe")
                    || lower.contains("connection reset")
                    || lower.contains("unexpected end of file")
                {
                    return Some(TransferErrorKind::Disconnected);
                }
                None
            }
            _ => None,
        }
    }

    /// Whether this remote error carries the daemon's partial-publication detail suffix
    /// (`" (<n> already published in working directory...)"`), listing entries that remained in
    /// the working directory after a mid-commit failure.
    pub fn has_partial_publish_detail(&self) -> bool {
        let Self::Remote(msg) = self else {
            return false;
        };
        is_partial_publish_message(msg)
    }
}

fn is_partial_publish_message(msg: &str) -> bool {
    const MARKER: &str = " already published in working directory";
    let Some(rest) = msg.strip_suffix(')') else {
        return false;
    };
    // Scan every occurrence of the marker so a published filename containing the marker phrase
    // inside the display list cannot shadow the daemon's count-prefixed header:
    // `"<error> (<n> already published in working directory[: <names>])"`.
    rest.match_indices(MARKER).any(|(marker, _)| {
        let after = &rest[marker + MARKER.len()..];
        if !after.is_empty() && !after.starts_with(": ") {
            return false;
        }
        let before = &rest[..marker];
        let Some(open) = before.rfind(" (") else {
            return false;
        };
        let count = &before[open + 2..];
        !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit())
    })
}

impl std::fmt::Display for TransferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransferError::Unsupported => f.write_str(thurm_client::NO_TRANSFER),
            TransferError::Cancelled => f.write_str("cancelled"),
            TransferError::Folder(name) => write!(f, "{name} is a folder; only files are sent"),
            TransferError::TooLarge { size, max } => write!(
                f,
                "the file is {} MiB, more than the {} MiB allowed",
                size.div_ceil(1 << 20),
                max >> 20
            ),
            TransferError::Local(e) | TransferError::Remote(e) | TransferError::NotFound(e) => {
                f.write_str(e)
            }
        }
    }
}

impl std::error::Error for TransferError {}

impl From<ClientError> for TransferError {
    fn from(e: ClientError) -> Self {
        match e {
            ClientError::Daemon(why) if why.ends_with(thurm_proto::DOWNLOAD_NOT_FOUND) => {
                TransferError::NotFound(why)
            }
            e => TransferError::Remote(e.to_string()),
        }
    }
}

/// An [`Upload`] opened to read.
struct Source<'a> {
    name: String,
    size: u64,
    reader: Box<dyn Read + Send + 'a>,
}

/// An [`Upload`] checked before the batch starts: its name and size, with nothing held open,
/// so a batch of many files needs one descriptor at a time.
struct Planned<'a> {
    upload: &'a Upload,
    name: String,
    size: u64,
}

fn shown_and_name(upload: &Upload, path: &Path) -> (String, String) {
    let shown = path.display().to_string();
    let name = match upload {
        Upload::Named { name, .. } => name.clone(),
        _ => path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| shown.clone()),
    };
    (shown, name)
}

/// Checks `upload` without opening it (a FIFO is not waited on): a folder or anything but a
/// regular file is refused.
fn plan(upload: &Upload) -> Result<Planned<'_>, TransferError> {
    match upload {
        Upload::Data { name, data } => Ok(Planned {
            upload,
            name: name.clone(),
            size: data.len() as u64,
        }),
        Upload::Path(path) | Upload::Named { path, .. } => {
            let (shown, name) = shown_and_name(upload, path);
            let meta = std::fs::metadata(path)
                .map_err(|e| TransferError::Local(format!("{shown}: {e}")))?;
            if meta.is_dir() {
                return Err(TransferError::Folder(name));
            }
            if !meta.is_file() {
                return Err(TransferError::Local(format!(
                    "{shown} is not a regular file"
                )));
            }
            Ok(Planned {
                upload,
                name,
                size: meta.len(),
            })
        }
    }
}

/// Opens a planned upload to send it: still a regular file of the size planned.
fn open_planned<'a>(planned: &Planned<'a>) -> Result<Source<'a>, TransferError> {
    open_planned_with_mode(planned).map(|(source, _)| source)
}

/// [`open_planned`], with the permission bits of the file that was opened (none for bytes):
/// read from the open file, so they are the bits of the bytes sent whatever its name leads to
/// later.
fn open_planned_with_mode<'a>(
    planned: &Planned<'a>,
) -> Result<(Source<'a>, Option<u32>), TransferError> {
    let path = match planned.upload {
        // Read where they are, not copied.
        Upload::Data { data, .. } => {
            return Ok((
                Source {
                    name: planned.name.clone(),
                    size: planned.size,
                    reader: Box::new(std::io::Cursor::new(data.as_slice())),
                },
                None,
            ));
        }
        Upload::Path(path) | Upload::Named { path, .. } => path,
    };
    let shown = path.display().to_string();
    // Without blocking: a FIFO put in its place is refused below, not waited on.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| TransferError::Local(format!("{shown}: {e}")))?;
    let meta = file
        .metadata()
        .map_err(|e| TransferError::Local(format!("{shown}: {e}")))?;
    if !meta.is_file() || meta.len() != planned.size {
        return Err(TransferError::Local(format!(
            "{shown} changed since it was chosen"
        )));
    }
    let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777;
    Ok((
        Source {
            name: planned.name.clone(),
            size: planned.size,
            reader: Box::new(file),
        },
        Some(mode),
    ))
}

/// A batch name unlikely to meet another of this client's.
fn batch_id() -> String {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!(
        "{}-{nanos:x}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// An upload item planned for streaming (either a legacy `Drops` file or a direct-to-CWD
/// file/folder entry).
enum PlannedItem<'a> {
    Drops(Planned<'a>),
    CwdFile {
        root_index: u32,
        rel_path: String,
        size: u64,
        mode: Option<u32>,
        source: CwdFileSource<'a>,
    },
    CwdDir {
        root_index: u32,
        rel_path: String,
        mode: u32,
    },
}

enum CwdFileSource<'a> {
    Data(&'a [u8]),
    /// Top-level regular file (opened with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`).
    TopPath {
        path: PathBuf,
        dev: u64,
        ino: u64,
    },
    /// Regular file inside a walked folder: opened by walking `sub_components` from `root_dir`
    /// with `O_NOFOLLOW | O_DIRECTORY` on every step so intermediate symlink swaps fail closed.
    Nested {
        root_dir: PathBuf,
        root_dev: u64,
        root_ino: u64,
        sub_components: Vec<String>,
        dev: u64,
        ino: u64,
    },
}

impl<'a> PlannedItem<'a> {
    fn size(&self) -> u64 {
        match self {
            Self::Drops(p) => p.size,
            Self::CwdFile { size, .. } => *size,
            Self::CwdDir { .. } => 0,
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Drops(p) => &p.name,
            Self::CwdFile { rel_path, .. } | Self::CwdDir { rel_path, .. } => rel_path,
        }
    }

    fn entry_kind(&self) -> UploadEntryKind {
        match self {
            Self::CwdDir { .. } => UploadEntryKind::Directory,
            Self::Drops(_) | Self::CwdFile { .. } => UploadEntryKind::File,
        }
    }

    fn mode(&self) -> Option<u32> {
        match self {
            Self::Drops(_) => None,
            Self::CwdFile { mode, .. } => *mode,
            Self::CwdDir { mode, .. } => Some(*mode),
        }
    }

    fn root_index(&self) -> Option<u32> {
        match self {
            Self::Drops(_) => None,
            Self::CwdFile { root_index, .. } | Self::CwdDir { root_index, .. } => Some(*root_index),
        }
    }

    fn open(&self) -> Result<Source<'a>, TransferError> {
        match self {
            Self::Drops(p) => open_planned(p),
            Self::CwdDir { rel_path, .. } => Ok(Source {
                name: rel_path.clone(),
                size: 0,
                reader: Box::new(std::io::empty()),
            }),
            Self::CwdFile {
                rel_path,
                size,
                source,
                ..
            } => match source {
                CwdFileSource::Data(bytes) => Ok(Source {
                    name: rel_path.clone(),
                    size: *size,
                    reader: Box::new(std::io::Cursor::new(*bytes)),
                }),
                CwdFileSource::TopPath { path, dev, ino } => {
                    let shown = path.display().to_string();
                    let file = std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                        .open(path)
                        .map_err(|e| TransferError::Local(format!("{shown}: {e}")))?;
                    let meta = file
                        .metadata()
                        .map_err(|e| TransferError::Local(format!("{shown}: {e}")))?;
                    if !meta.is_file()
                        || meta.len() != *size
                        || (meta.dev(), meta.ino()) != (*dev, *ino)
                    {
                        return Err(TransferError::Local(format!(
                            "{shown} changed since it was chosen"
                        )));
                    }
                    Ok(Source {
                        name: rel_path.clone(),
                        size: *size,
                        reader: Box::new(file),
                    })
                }
                CwdFileSource::Nested {
                    root_dir,
                    root_dev,
                    root_ino,
                    sub_components,
                    dev,
                    ino,
                } => {
                    let file = open_nested_file_safely(
                        root_dir,
                        *root_dev,
                        *root_ino,
                        sub_components,
                        rel_path,
                    )?;
                    let meta = file
                        .metadata()
                        .map_err(|e| TransferError::Local(format!("{rel_path}: {e}")))?;
                    if !meta.is_file()
                        || meta.len() != *size
                        || (meta.dev(), meta.ino()) != (*dev, *ino)
                    {
                        return Err(TransferError::Local(format!(
                            "{rel_path} changed since it was chosen"
                        )));
                    }
                    Ok(Source {
                        name: rel_path.clone(),
                        size: *size,
                        reader: Box::new(file),
                    })
                }
            },
        }
    }
}

struct OwnedDir(*mut libc::DIR);

impl Drop for OwnedDir {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.0) };
    }
}

fn open_dir_nofollow(path: &Path) -> Result<(OwnedFd, u64, u64, u32), TransferError> {
    let shown = path.display().to_string();
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| TransferError::Local(format!("{shown}: path contains NUL byte")))?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return Err(TransferError::Local(format!("{shown}: {e}")));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        let e = std::io::Error::last_os_error();
        return Err(TransferError::Local(format!("{shown}: {e}")));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(TransferError::Local(format!("{shown} is not a folder")));
    }
    #[allow(clippy::unnecessary_cast)]
    Ok((
        owned,
        st.st_dev as u64,
        st.st_ino as u64,
        (st.st_mode as u32) & 0o777,
    ))
}

fn open_nested_file_safely(
    root_dir: &Path,
    root_dev: u64,
    root_ino: u64,
    sub_components: &[String],
    rel_path: &str,
) -> Result<File, TransferError> {
    let (mut cur_fd, actual_dev, actual_ino, _) = open_dir_nofollow(root_dir)?;
    if (actual_dev, actual_ino) != (root_dev, root_ino) {
        return Err(TransferError::Local(format!(
            "{rel_path} changed since it was chosen"
        )));
    }
    let (file_name, dirs) = sub_components
        .split_last()
        .ok_or_else(|| TransferError::Local(format!("{rel_path}: missing filename")))?;
    for seg in dirs {
        let c_seg = CString::new(seg.as_bytes())
            .map_err(|_| TransferError::Local(format!("{rel_path}: NUL byte in path")))?;
        let next_fd = unsafe {
            libc::openat(
                cur_fd.as_raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            let e = std::io::Error::last_os_error();
            return Err(TransferError::Local(format!("{rel_path}: {e}")));
        }
        cur_fd = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }
    let c_file = CString::new(file_name.as_bytes())
        .map_err(|_| TransferError::Local(format!("{rel_path}: NUL byte in filename")))?;
    let fd = unsafe {
        libc::openat(
            cur_fd.as_raw_fd(),
            c_file.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return Err(TransferError::Local(format!("{rel_path}: {e}")));
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

struct WalkContext<'a> {
    root_index: u32,
    root_dir: PathBuf,
    root_dev: u64,
    root_ino: u64,
    cancel: &'a Cancel,
    total_bytes: u64,
    out: Vec<PlannedItem<'a>>,
    ancestors: HashSet<(u64, u64)>,
}

#[cfg(test)]
type WalkChildHook = Box<dyn FnMut(&str)>;

#[cfg(test)]
std::thread_local! {
    /// Deterministic test hook invoked inside [`WalkContext::walk_dir`] right after each child
    /// entry is processed.
    static TEST_WALK_AFTER_CHILD: std::cell::RefCell<Option<WalkChildHook>> =
        std::cell::RefCell::new(None);
}

fn clear_errno() {
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    unsafe {
        *libc::__error() = 0;
    }
    #[cfg(target_os = "linux")]
    unsafe {
        *libc::__errno_location() = 0;
    }
}

impl<'a> WalkContext<'a> {
    fn push_entry(&mut self, item: PlannedItem<'a>) -> Result<(), TransferError> {
        if self.out.len() >= MAX_UPLOAD_BATCH as usize {
            return Err(TransferError::Local(format!(
                "at most {} files are sent at once",
                MAX_UPLOAD_BATCH
            )));
        }
        let next_total = self.total_bytes.saturating_add(item.size());
        if next_total > MAX_UPLOAD_BATCH_BYTES {
            return Err(TransferError::Local(format!(
                "upload exceeds the maximum batch size ({} GiB)",
                MAX_UPLOAD_BATCH_BYTES >> 30
            )));
        }
        self.total_bytes = next_total;
        self.out.push(item);
        Ok(())
    }

    fn walk_dir(
        &mut self,
        dir_fd: libc::c_int,
        rel_components: &mut Vec<String>,
        dir_mode: u32,
    ) -> Result<(), TransferError> {
        if self.cancel.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        // Emit directory metadata for EVERY directory (not only empty ones) so the daemon
        // preserves source directory modes (e.g. `0700` nonempty folders never widen under umask).
        let dir_rel_path = rel_components.join("/");
        thurm_proto::validate_upload_rel_path(&dir_rel_path).map_err(TransferError::Local)?;
        self.push_entry(PlannedItem::CwdDir {
            root_index: self.root_index,
            rel_path: dir_rel_path.clone(),
            mode: dir_mode,
        })?;
        let dup_fd = unsafe { libc::fcntl(dir_fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            let e = std::io::Error::last_os_error();
            return Err(TransferError::Local(format!("{dir_rel_path}: {e}")));
        }
        let dir_ptr = unsafe { libc::fdopendir(dup_fd) };
        if dir_ptr.is_null() {
            let e = std::io::Error::last_os_error();
            unsafe { libc::close(dup_fd) };
            return Err(TransferError::Local(format!("{dir_rel_path}: {e}")));
        }
        let _dir = OwnedDir(dir_ptr);
        let mut names: Vec<String> = Vec::new();
        loop {
            if self.cancel.is_cancelled() {
                return Err(TransferError::Cancelled);
            }
            clear_errno();
            let ent = unsafe { libc::readdir(dir_ptr) };
            if ent.is_null() {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error().is_some_and(|code| code != 0) {
                    return Err(TransferError::Local(format!("{dir_rel_path}: {err}")));
                }
                break;
            }
            let raw = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let bytes = raw.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            let name = std::str::from_utf8(bytes)
                .map_err(|_| {
                    TransferError::Local(format!("{dir_rel_path}: filename is not valid UTF-8"))
                })?
                .to_owned();
            names.push(name);
            if names.len() > MAX_UPLOAD_BATCH as usize - self.out.len() {
                return Err(TransferError::Local(format!(
                    "at most {MAX_UPLOAD_BATCH} files or folders are sent at once"
                )));
            }
        }
        drop(_dir);
        names.sort();
        for name in names {
            if self.cancel.is_cancelled() {
                return Err(TransferError::Cancelled);
            }
            if rel_components.len() + 1 > MAX_UPLOAD_DEPTH {
                return Err(TransferError::Local(format!(
                    "folder nesting exceeds the maximum depth of {MAX_UPLOAD_DEPTH}"
                )));
            }
            let c_name = CString::new(name.as_bytes())
                .map_err(|_| TransferError::Local("filename contains NUL byte".into()))?;
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstatat(dir_fd, c_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) }
                != 0
            {
                let e = std::io::Error::last_os_error();
                return Err(TransferError::Local(format!(
                    "{}/{name}: {e}",
                    rel_components.join("/")
                )));
            }
            rel_components.push(name);
            let rel_path = rel_components.join("/");
            thurm_proto::validate_upload_rel_path(&rel_path).map_err(TransferError::Local)?;
            let ftype = st.st_mode & libc::S_IFMT;
            #[allow(clippy::unnecessary_cast)]
            let (dev, ino, mode) = (st.st_dev as u64, st.st_ino as u64, (st.st_mode as u32) & 0o777);
            match ftype {
                libc::S_IFLNK => {
                    return Err(TransferError::Local(format!(
                        "{rel_path} is a symbolic link and cannot be uploaded"
                    )));
                }
                libc::S_IFREG => {
                    let size = u64::try_from(st.st_size).unwrap_or(0);
                    let sub_components = rel_components[1..].to_vec();
                    self.push_entry(PlannedItem::CwdFile {
                        root_index: self.root_index,
                        rel_path: rel_path.clone(),
                        size,
                        mode: Some(mode),
                        source: CwdFileSource::Nested {
                            root_dir: self.root_dir.clone(),
                            root_dev: self.root_dev,
                            root_ino: self.root_ino,
                            sub_components,
                            dev,
                            ino,
                        },
                    })?;
                }
                libc::S_IFDIR => {
                    let child_fd = unsafe {
                        libc::openat(
                            dir_fd,
                            c_name.as_ptr(),
                            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                        )
                    };
                    if child_fd < 0 {
                        let e = std::io::Error::last_os_error();
                        return Err(TransferError::Local(format!("{rel_path}: {e}")));
                    }
                    let child = unsafe { OwnedFd::from_raw_fd(child_fd) };
                    let mut child_st: libc::stat = unsafe { std::mem::zeroed() };
                    if unsafe { libc::fstat(child.as_raw_fd(), &mut child_st) } != 0 {
                        let e = std::io::Error::last_os_error();
                        return Err(TransferError::Local(format!("{rel_path}: {e}")));
                    }
                    #[allow(clippy::unnecessary_cast)]
                    let (child_dev, child_ino, child_mode) = (
                        child_st.st_dev as u64,
                        child_st.st_ino as u64,
                        (child_st.st_mode as u32) & 0o777,
                    );
                    if (child_st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                        || (child_dev, child_ino) != (dev, ino)
                    {
                        return Err(TransferError::Local(format!(
                            "{rel_path} changed since it was chosen"
                        )));
                    }
                    if !self.ancestors.insert((child_dev, child_ino)) {
                        return Err(TransferError::Local(format!(
                            "{rel_path} forms a folder cycle and cannot be uploaded"
                        )));
                    }
                    let walk_res = self.walk_dir(child.as_raw_fd(), rel_components, child_mode);
                    self.ancestors.remove(&(child_dev, child_ino));
                    walk_res?;
                }
                _ => {
                    return Err(TransferError::Local(format!(
                        "{rel_path} is not a regular file or folder"
                    )));
                }
            }
            #[cfg(test)]
            TEST_WALK_AFTER_CHILD.with(|cell| {
                if let Some(hook) = cell.borrow_mut().as_mut() {
                    hook(&rel_path);
                }
            });
            rel_components.pop();
        }
        Ok(())
    }
}

fn plan_cwd_uploads<'a>(
    files: &'a [Upload],
    allow_folders: bool,
    cancel: &'a Cancel,
) -> Result<Vec<PlannedItem<'a>>, TransferError> {
    let mut out: Vec<PlannedItem<'a>> = Vec::new();
    let mut total_bytes: u64 = 0;
    for (root_idx, upload) in files.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        let root_index = root_idx as u32;
        match upload {
            Upload::Data { name, data } => {
                if name.contains('/') {
                    return Err(TransferError::Local(format!(
                        "invalid file name: {name:?}"
                    )));
                }
                thurm_proto::validate_upload_rel_path(name).map_err(TransferError::Local)?;
                if out.len() >= MAX_UPLOAD_BATCH as usize {
                    return Err(TransferError::Local(format!(
                        "at most {} files are sent at once",
                        MAX_UPLOAD_BATCH
                    )));
                }
                let size = data.len() as u64;
                total_bytes = total_bytes.saturating_add(size);
                if total_bytes > MAX_UPLOAD_BATCH_BYTES {
                    return Err(TransferError::Local(format!(
                        "upload exceeds the maximum batch size ({} GiB)",
                        MAX_UPLOAD_BATCH_BYTES >> 30
                    )));
                }
                out.push(PlannedItem::CwdFile {
                    root_index,
                    rel_path: name.clone(),
                    size,
                    mode: None,
                    source: CwdFileSource::Data(data.as_slice()),
                });
            }
            Upload::Path(path) | Upload::Named { path, .. } => {
                let (shown, root_name) = shown_and_name(upload, path);
                let meta = std::fs::symlink_metadata(path)
                    .map_err(|e| TransferError::Local(format!("{shown}: {e}")))?;
                if meta.file_type().is_symlink() {
                    return Err(TransferError::Local(format!(
                        "{shown} is a symbolic link and cannot be uploaded"
                    )));
                }
                if meta.is_dir() {
                    if !allow_folders {
                        return Err(TransferError::Folder(root_name));
                    }
                    if root_name.contains('/') {
                        return Err(TransferError::Local(format!(
                            "invalid folder name: {root_name:?}"
                        )));
                    }
                    thurm_proto::validate_upload_rel_path(&root_name)
                        .map_err(TransferError::Local)?;
                    let (dir_fd, dev, ino, mode) = open_dir_nofollow(path)?;
                    if (dev, ino) != (meta.dev(), meta.ino()) {
                        return Err(TransferError::Local(format!(
                            "{shown} changed since it was chosen"
                        )));
                    }
                    let mut ctx = WalkContext {
                        root_index,
                        root_dir: path.clone(),
                        root_dev: dev,
                        root_ino: ino,
                        cancel,
                        total_bytes,
                        out,
                        ancestors: HashSet::from([(dev, ino)]),
                    };
                    let mut rel_components = vec![root_name];
                    ctx.walk_dir(dir_fd.as_raw_fd(), &mut rel_components, mode)?;
                    out = ctx.out;
                    total_bytes = ctx.total_bytes;
                } else if meta.is_file() {
                    if root_name.contains('/') {
                        return Err(TransferError::Local(format!(
                            "invalid file name: {root_name:?}"
                        )));
                    }
                    thurm_proto::validate_upload_rel_path(&root_name)
                        .map_err(TransferError::Local)?;
                    if out.len() >= MAX_UPLOAD_BATCH as usize {
                        return Err(TransferError::Local(format!(
                            "at most {} files are sent at once",
                            MAX_UPLOAD_BATCH
                        )));
                    }
                    let size = meta.len();
                    total_bytes = total_bytes.saturating_add(size);
                    if total_bytes > MAX_UPLOAD_BATCH_BYTES {
                        return Err(TransferError::Local(format!(
                            "upload exceeds the maximum batch size ({} GiB)",
                            MAX_UPLOAD_BATCH_BYTES >> 30
                        )));
                    }
                    out.push(PlannedItem::CwdFile {
                        root_index,
                        rel_path: root_name,
                        size,
                        mode: Some(meta.permissions().mode() & 0o777),
                        source: CwdFileSource::TopPath {
                            path: path.clone(),
                            dev: meta.dev(),
                            ino: meta.ino(),
                        },
                    });
                } else {
                    return Err(TransferError::Local(format!(
                        "{shown} is not a regular file or folder"
                    )));
                }
            }
        }
    }
    Ok(out)
}

/// Sends `files` to `pane`'s host as one batch. Once all have landed, the daemon types their
/// paths into the pane; if one fails or this is cancelled, nothing is typed and nothing kept.
/// `progress` hears the bytes sent of the batch's total.
pub fn upload(
    host: Host,
    pane: PaneId,
    files: &[Upload],
    cancel: &Cancel,
    progress: impl FnMut(Progress),
) -> Result<(), TransferError> {
    let opener = UnixSocketOpener(host.socket.to_path_buf());
    upload_on(host.client, &opener, pane, files, cancel, progress)
}

/// Like [`upload`], with explicit destination and folder-upload options.
///
/// Cancellation stops a batch only until the daemon starts committing it: commit can begin before
/// any top-level entry is visible in the destination directory, and once commit has started,
/// cancelling no longer stops publication or paste and does not undo the commit. For
/// [`UploadDestination::Drops`], if an entry fails or cancellation arrives before commit starts,
/// nothing is typed and nothing is kept. For [`UploadDestination::PaneCwd`], entries are staged in
/// a private directory inside the pane's working directory and removed on any failure before
/// publication or cancellation before commit starts; once top-level entries are published into the
/// working directory, a subsequent verification or paste failure (for example if the pane closes
/// mid-commit) leaves those already-published entries in place rather than unlinking by name in
/// the working directory, and returns an error naming the entries that remain.
pub fn upload_with_options(
    host: Host,
    pane: PaneId,
    files: &[Upload],
    options: UploadOptions,
    cancel: &Cancel,
    progress: impl FnMut(Progress),
) -> Result<(), TransferError> {
    let opener = UnixSocketOpener(host.socket.to_path_buf());
    upload_on_with_options(host.client, &opener, pane, files, options, cancel, progress)
}

/// Like [`upload`], opening secondary streams via `opener`.
pub fn upload_on(
    client: &Client,
    opener: &dyn StreamOpener,
    pane: PaneId,
    files: &[Upload],
    cancel: &Cancel,
    progress: impl FnMut(Progress),
) -> Result<(), TransferError> {
    upload_on_with_options(
        client,
        opener,
        pane,
        files,
        UploadOptions::default(),
        cancel,
        progress,
    )
}

/// Like [`upload_on`], with explicit destination and folder-upload options.
///
/// Failure and cancellation semantics: cancellation stops a batch only until the daemon starts
/// committing it; commit can begin before any top-level entry is visible, and once commit has
/// started, cancelling no longer stops publication or paste and does not undo the commit. For
/// [`UploadDestination::Drops`], a failed batch or one cancelled before commit starts leaves
/// nothing behind. For [`UploadDestination::PaneCwd`], failures before publication or
/// cancellations before commit starts remove the daemon's private staging directory cleanly,
/// whereas a verification or paste failure after roots have already been published into the
/// working directory leaves those published entries in place and reports them in the returned
/// error.
///
/// Backwards compatibility: if the remote daemon lacks [`CAP_TRANSFER_CWD`], file-only uploads
/// fall back gracefully to the legacy `Drops` destination, while folder uploads fail cleanly with
/// [`TransferError::Folder`] before sending any bytes.
pub fn upload_on_with_options(
    client: &Client,
    opener: &dyn StreamOpener,
    pane: PaneId,
    files: &[Upload],
    options: UploadOptions,
    cancel: &Cancel,
    mut progress: impl FnMut(Progress),
) -> Result<(), TransferError> {
    if !client.has_capability(CAP_TRANSFER) {
        return Err(TransferError::Unsupported);
    }
    if files.is_empty() {
        return Ok(());
    }
    let supports_cwd = client.has_capability(CAP_TRANSFER_CWD);
    let effective_destination = if options.destination == UploadDestination::PaneCwd && supports_cwd
    {
        UploadDestination::PaneCwd
    } else {
        UploadDestination::Drops
    };
    let effective_allow_folders = options.allow_folders && supports_cwd;

    let planned: Vec<PlannedItem<'_>> = if effective_destination == UploadDestination::PaneCwd {
        plan_cwd_uploads(files, effective_allow_folders, cancel)?
    } else {
        // Legacy Drops path (or older daemon fallback): check every file up front; a folder
        // refuses the batch with TransferError::Folder before any bytes go.
        if files.len() > MAX_UPLOAD_BATCH as usize {
            return Err(TransferError::Local(format!(
                "at most {} files are sent at once",
                MAX_UPLOAD_BATCH
            )));
        }
        files
            .iter()
            .map(plan)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(PlannedItem::Drops)
            .collect()
    };
    if planned.is_empty() {
        return Ok(());
    }
    let count = planned.len() as u32;
    let id = batch_id();
    let mut p = Progress {
        done: 0,
        total: planned.iter().map(PlannedItem::size).sum(),
    };
    progress(p);

    let begin_item = |index: usize, item: &PlannedItem<'_>, batch_id: String| {
        client
            .upload_begin_with(
                pane,
                item.name(),
                item.size(),
                Some(UploadBatch {
                    id: batch_id,
                    index: index as u32,
                    count,
                }),
                effective_destination,
                item.entry_kind(),
                item.mode(),
                item.root_index(),
            )
            .map_err(TransferError::from)
    };

    if planned.len() == 1 {
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        let item = &planned[0];
        let mut source = item.open()?;
        let ticket = begin_item(0, item, id)?;
        if cancel.is_cancelled() {
            abort_ticket(opener, &ticket.ticket);
            return Err(TransferError::Cancelled);
        }
        let (reader, writer, watch, handle) = match open_watched_pair_outcome(
            opener,
            &ticket.ticket,
            &CancelPair::from_external(cancel),
        ) {
            Ok(opened) => opened,
            Err(e) => {
                if e.abort_ticket {
                    abort_ticket(opener, &ticket.ticket);
                }
                return Err(e.err);
            }
        };
        let writer = send_one(&mut source, writer, watch, &handle, cancel, |n| {
            p.done += n;
            progress(p);
        })?;
        return wait_cancellable(reader, writer, handle, cancel);
    }

    let batch_abort = Cancel::default();
    let open_failed = AtomicBool::new(false);
    let pair = CancelPair {
        external: cancel.clone(),
        internal: batch_abort.clone(),
    };
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let first_err: std::sync::Mutex<Option<TransferError>> = std::sync::Mutex::new(None);
    // The last file's stream, sent and finished: kept until a newer one finishes (dropping an
    // earlier finished stream without aborting leaves the batch alive), or aborted if a failure
    // or cancellation stops the batch.
    let last: std::sync::Mutex<Option<(StreamReader, StreamWriter, UnixStream)>> =
        std::sync::Mutex::new(None);
    let (prog_tx, prog_rx) = std::sync::mpsc::channel::<u64>();
    let record_error = |err: TransferError| {
        if matches!(err, TransferError::Cancelled) && !pair.external.is_cancelled() {
            return;
        }
        let mut guard = first_err.lock().unwrap();
        if guard.is_none() {
            *guard = Some(err);
        }
    };
    let run_worker = |tx: std::sync::mpsc::Sender<u64>| {
        loop {
            if pair.is_cancelled() {
                break;
            }
            let index = next_idx.fetch_add(1, Ordering::Relaxed);
            if index >= planned.len() {
                break;
            }
            let item = &planned[index];
            let opened = item.open().and_then(|source| {
                if pair.is_cancelled() {
                    return Err(TransferError::Cancelled);
                }
                begin_item(index, item, id.clone()).and_then(|ticket| {
                    if pair.is_cancelled() {
                        if !open_failed.load(Ordering::Acquire) {
                            abort_ticket(opener, &ticket.ticket);
                        }
                        return Err(TransferError::Cancelled);
                    }
                    match open_watched_pair_outcome(opener, &ticket.ticket, &pair) {
                        Ok(opened) => Ok((source, opened)),
                        Err(e) => {
                            if e.open_raw_failed {
                                open_failed.store(true, Ordering::Release);
                            }
                            if e.abort_ticket && !open_failed.load(Ordering::Acquire) {
                                abort_ticket(opener, &ticket.ticket);
                            }
                            Err(e.err)
                        }
                    }
                })
            });
            let (mut source, (reader, writer, watch, handle)) = match opened {
                Ok(v) => v,
                Err(e) => {
                    record_error(e);
                    batch_abort.cancel();
                    if let Some((_, w, h)) = last.lock().unwrap().take() {
                        abort(w, &h);
                    }
                    break;
                }
            };
            let sent = send_one_pair(&mut source, writer, watch, &handle, &pair, |n| {
                let _ = tx.send(n);
            });
            let writer = match sent {
                Ok(w) => w,
                Err(e) => {
                    record_error(e);
                    batch_abort.cancel();
                    if let Some((_, w, h)) = last.lock().unwrap().take() {
                        abort(w, &h);
                    }
                    break;
                }
            };
            let prev = {
                let mut guard = last.lock().unwrap();
                if pair.is_cancelled() {
                    let prev = guard.take();
                    drop(guard);
                    abort(writer, &handle);
                    if let Some((_, pw, ph)) = prev {
                        abort(pw, &ph);
                    }
                    break;
                }
                guard.replace((reader, writer, handle))
            };
            drop(prev);
        }
    };
    std::thread::scope(|s| {
        let worker_count = planned.len().min(MAX_CONCURRENT_UPLOADS);
        let mut spawned = 0usize;
        for w in 0..worker_count {
            let tx = prog_tx.clone();
            if std::thread::Builder::new()
                .name(format!("upload-worker-{w}"))
                .spawn_scoped(s, || run_worker(tx))
                .is_ok()
            {
                spawned += 1;
            }
        }
        if spawned == 0 {
            run_worker(prog_tx);
        } else {
            drop(prog_tx);
        }
        for n in prog_rx {
            p.done += n;
            progress(p);
        }
    });
    let err = first_err.into_inner().unwrap();
    let last_stream = last.into_inner().unwrap();
    if let Some(e) = err {
        if let Some((_, w, h)) = last_stream {
            abort(w, &h);
        }
        return Err(if cancel.is_cancelled() {
            TransferError::Cancelled
        } else {
            e
        });
    }
    if cancel.is_cancelled() {
        if let Some((_, w, h)) = last_stream {
            abort(w, &h);
        }
        return Err(TransferError::Cancelled);
    }
    let (reader, writer, handle) = last_stream.expect("at least one file");
    wait_cancellable(reader, writer, handle, cancel)
}

struct OpenError {
    err: TransferError,
    open_raw_failed: bool,
    abort_ticket: bool,
}

/// Opens the stream `ticket` reserved, with a watch that cuts its connection once `cancel` is
/// set: a read or write blocked on a host that stopped then returns.
fn open_watched(
    opener: &dyn StreamOpener,
    ticket: &str,
    cancel: &Cancel,
) -> Result<(StreamReader, StreamWriter, CancelWatch, UnixStream), TransferError> {
    open_watched_pair(opener, ticket, &CancelPair::from_external(cancel))
}

#[cfg_attr(not(test), allow(dead_code))]
fn open_watched_pair(
    opener: &dyn StreamOpener,
    ticket: &str,
    cancel: &CancelPair,
) -> Result<(StreamReader, StreamWriter, CancelWatch, UnixStream), TransferError> {
    open_watched_pair_outcome(opener, ticket, cancel).map_err(|e| e.err)
}

fn open_watched_pair_outcome(
    opener: &dyn StreamOpener,
    ticket: &str,
    cancel: &CancelPair,
) -> Result<(StreamReader, StreamWriter, CancelWatch, UnixStream), OpenError> {
    if cancel.is_cancelled() {
        return Err(OpenError {
            err: TransferError::Cancelled,
            open_raw_failed: false,
            abort_ticket: true,
        });
    }
    let conn = match opener.open_raw(stream::OPEN_TIMEOUT) {
        Ok(conn) => conn,
        Err(_) if cancel.is_cancelled() => {
            return Err(OpenError {
                err: TransferError::Cancelled,
                open_raw_failed: true,
                abort_ticket: false,
            });
        }
        Err(e) => {
            return Err(OpenError {
                err: e.into(),
                open_raw_failed: true,
                abort_ticket: false,
            });
        }
    };
    if cancel.is_cancelled() {
        let _ = conn.shutdown(std::net::Shutdown::Both);
        return Err(OpenError {
            err: TransferError::Cancelled,
            open_raw_failed: false,
            abort_ticket: true,
        });
    }
    let clone = || {
        conn.try_clone().map_err(|e| {
            let _ = conn.shutdown(std::net::Shutdown::Both);
            OpenError {
                err: TransferError::Local(format!("cannot watch the transfer: {e}")),
                open_raw_failed: false,
                abort_ticket: true,
            }
        })
    };
    let (shutdown, handle) = (clone()?, clone()?);
    open_watched_on_pair(conn, shutdown, handle, ticket, cancel)
}

/// [`open_watched`] on a connection made: watched from before the handshake, so Cancel stops a
/// daemon slow to open the stream too.
#[cfg_attr(not(test), allow(dead_code))]
fn open_watched_on(
    conn: UnixStream,
    shutdown: UnixStream,
    handle: UnixStream,
    ticket: &str,
    cancel: &Cancel,
) -> Result<(StreamReader, StreamWriter, CancelWatch, UnixStream), TransferError> {
    open_watched_on_pair(
        conn,
        shutdown,
        handle,
        ticket,
        &CancelPair::from_external(cancel),
    )
    .map_err(|e| e.err)
}

fn open_watched_on_pair(
    conn: UnixStream,
    shutdown: UnixStream,
    handle: UnixStream,
    ticket: &str,
    cancel: &CancelPair,
) -> Result<(StreamReader, StreamWriter, CancelWatch, UnixStream), OpenError> {
    let watch = CancelWatch::start_pair(cancel.clone(), shutdown).map_err(|e| {
        let _ = conn.shutdown(std::net::Shutdown::Both);
        OpenError {
            err: TransferError::Local(format!("cannot watch the transfer for Cancel: {e}")),
            open_raw_failed: false,
            abort_ticket: true,
        }
    })?;
    let stream_open_sent = AtomicBool::new(false);
    match stream::open_on_timeout_with_phase(conn, ticket, stream::OPEN_TIMEOUT, |phase| {
        if matches!(phase, stream::OpenPhase::StreamOpenSent) {
            stream_open_sent.store(true, Ordering::Release);
        }
    }) {
        Ok((reader, writer)) => Ok((reader, writer, watch, handle)),
        Err(_) if cancel.is_cancelled() => Err(OpenError {
            err: TransferError::Cancelled,
            open_raw_failed: false,
            abort_ticket: !stream_open_sent.load(Ordering::Acquire)
                || !cancel.external.is_cancelled(),
        }),
        Err(e) => Err(OpenError {
            err: e.into(),
            open_raw_failed: false,
            abort_ticket: true,
        }),
    }
}

/// How long an abort may wait for a host that stopped reading before the connection is cut.
const ABORT_WRITE: std::time::Duration = std::time::Duration::from_secs(1);
/// How long, once aborted, the daemon's answer is waited for.
const ABORT_ANSWER: std::time::Duration = std::time::Duration::from_secs(5);

/// Aborts a stream (`Close(Aborted)`, which ends its batch on the daemon), without waiting on a
/// host that stopped reading: if the frame cannot go out soon, the connection (`handle`, the
/// stream's socket) is cut, which ends the batch all the same.
fn abort(writer: StreamWriter, handle: &UnixStream) {
    let _ = handle.set_write_timeout(Some(ABORT_WRITE));
    if writer.close(StreamClose::Aborted).is_err() {
        let _ = handle.shutdown(std::net::Shutdown::Both);
    }
}

/// Opens a reserved upload ticket on a fresh stream and immediately aborts it so a batch whose
/// sibling failed does not linger on the daemon waiting for `ticket_ttl`.
/// Uses `stream::OPEN_TIMEOUT` for dialing (SSH/tailnet openers may take >1s) while bounding
/// post-connect stream I/O with `ABORT_WRITE`.
fn abort_ticket(opener: &dyn StreamOpener, ticket: &str) {
    if let Ok(conn) = opener.open_raw(stream::OPEN_TIMEOUT) {
        let _ = conn.set_read_timeout(Some(ABORT_WRITE));
        let _ = conn.set_write_timeout(Some(ABORT_WRITE));
        if let Ok(handle) = conn.try_clone()
            && let Ok((_, writer)) = stream::open_on_timeout(conn, ticket, ABORT_WRITE)
        {
            abort(writer, &handle);
        }
    }
}

/// Waits for the batch's outcome on its last stream, everything sent. A cancel meanwhile
/// aborts the stream, which ends the batch on the daemon unless it is typing the paths
/// already; the daemon's answer then says which.
fn wait_cancellable(
    reader: StreamReader,
    writer: StreamWriter,
    handle: UnixStream,
    cancel: &Cancel,
) -> Result<(), TransferError> {
    wait_cancellable_with(reader, writer, handle, cancel, |wait| {
        std::thread::Builder::new()
            .name("upload-wait".into())
            .spawn(wait)
    })
}

/// [`wait_cancellable`], its waiting thread started by `spawn` (tests).
fn wait_cancellable_with(
    reader: StreamReader,
    writer: StreamWriter,
    handle: UnixStream,
    cancel: &Cancel,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>>,
) -> Result<(), TransferError> {
    struct WaitState {
        result: Option<std::io::Result<()>>,
        finished: bool,
    }
    struct FinishGuard(Arc<parking_lot::Mutex<WaitState>>, WakeSlot);
    impl Drop for FinishGuard {
        fn drop(&mut self) {
            self.0.lock().finished = true;
            wake_slot(&self.1);
        }
    }

    let slot = new_wake_slot();
    cancel.subscribe(&slot);
    let state = Arc::new(parking_lot::Mutex::new(WaitState {
        result: None,
        finished: false,
    }));
    let state_w = Arc::clone(&state);
    let slot_w = Arc::clone(&slot);
    let started = spawn(Box::new(move || {
        let _guard = FinishGuard(Arc::clone(&state_w), slot_w);
        let res = reader.wait_closed();
        state_w.lock().result = Some(res);
    }));
    // Without a way to hear its outcome the upload is reported failed: it must be, on the host
    // too, or its paths would be typed all the same.
    if let Err(e) = started {
        abort(writer, &handle);
        return Err(TransferError::Local(format!(
            "cannot wait for the upload: {e}"
        )));
    }
    let mut writer = Some(writer);
    let mut aborted: Option<std::time::Instant> = None;
    let mut guard = slot.0.lock();
    loop {
        if let Some(res) = state.lock().result.take() {
            drop(guard);
            return match res {
                Ok(()) => Ok(()),
                Err(e) => Err(if writer.is_none() || cancel.is_cancelled() {
                    TransferError::Cancelled
                } else {
                    remote_error(&e)
                }),
            };
        }
        if state.lock().finished {
            drop(guard);
            return Err(TransferError::Remote("the upload's stream ended".into()));
        }
        if cancel.is_cancelled()
            && let Some(w) = writer.take()
        {
            drop(guard);
            abort(w, &handle);
            aborted = Some(std::time::Instant::now());
            guard = slot.0.lock();
            continue;
        }
        if let Some(at) = aborted {
            let left = ABORT_ANSWER.saturating_sub(at.elapsed());
            if left.is_zero() {
                drop(guard);
                let _ = handle.shutdown(std::net::Shutdown::Both);
                return Err(TransferError::Cancelled);
            }
            *guard = false;
            if state.lock().result.is_some() || state.lock().finished {
                continue;
            }
            slot.1.wait_for(&mut guard, left);
        } else {
            *guard = false;
            if state.lock().result.is_some()
                || state.lock().finished
                || cancel.is_cancelled()
            {
                continue;
            }
            slot.1.wait(&mut guard);
        }
    }
}

/// Copies `source` to `writer`, checking `cancel` between frames; drops (aborts) nothing
/// itself: on an error the caller's writer goes unfinished.
#[cfg_attr(not(test), allow(dead_code))]
fn send(
    source: &mut Source<'_>,
    writer: &mut StreamWriter,
    cancel: &Cancel,
    sent: impl FnMut(u64),
) -> Result<(), TransferError> {
    send_pair(source, writer, &CancelPair::from_external(cancel), sent)
}

fn send_pair(
    source: &mut Source<'_>,
    writer: &mut StreamWriter,
    cancel: &CancelPair,
    mut sent: impl FnMut(u64),
) -> Result<(), TransferError> {
    let mut buf = vec![0u8; MAX_DATA];
    let mut done = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        let n = match source.reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(TransferError::Local(format!("{}: {e}", source.name))),
        };
        if done + n as u64 > source.size {
            return Err(TransferError::Local(format!(
                "{} grew while it was sent",
                source.name
            )));
        }
        // A host that stopped taking bytes blocks this write; Cancel cuts the connection under
        // it (see `open_watched`).
        writer.write_all(&buf[..n]).map_err(|e| {
            if cancel.is_cancelled() {
                TransferError::Cancelled
            } else {
                TransferError::Remote(e.to_string())
            }
        })?;
        done += n as u64;
        sent(n as u64);
    }
    if done != source.size {
        return Err(TransferError::Local(format!(
            "{} got shorter while it was sent",
            source.name
        )));
    }
    Ok(())
}

/// Sends `source` on its stream ([`send_and_finish`]); if that fails, aborts the stream within
/// bounds ([`abort`]) rather than leaving it to a writer's drop, which would wait on a host
/// that stopped reading.
fn send_one(
    source: &mut Source<'_>,
    writer: StreamWriter,
    watch: CancelWatch,
    handle: &UnixStream,
    cancel: &Cancel,
    sent: impl FnMut(u64),
) -> Result<StreamWriter, TransferError> {
    send_one_pair(
        source,
        writer,
        watch,
        handle,
        &CancelPair::from_external(cancel),
        sent,
    )
}

fn send_one_pair(
    source: &mut Source<'_>,
    mut writer: StreamWriter,
    watch: CancelWatch,
    handle: &UnixStream,
    cancel: &CancelPair,
    sent: impl FnMut(u64),
) -> Result<StreamWriter, TransferError> {
    match send_and_finish_pair(source, &mut writer, watch, cancel, sent) {
        Ok(()) => Ok(writer),
        Err(e) => {
            abort(writer, handle);
            Err(e)
        }
    }
}

/// Sends `source` and its `End` with `watch` cutting the connection on Cancel, the `End` too
/// (a host that stopped reading blocks it as well); then lets the watch go, so a Cancel while
/// the batch waits aborts the stream rather than cutting it.
#[cfg_attr(not(test), allow(dead_code))]
fn send_and_finish(
    source: &mut Source<'_>,
    writer: &mut StreamWriter,
    watch: CancelWatch,
    cancel: &Cancel,
    sent: impl FnMut(u64),
) -> Result<(), TransferError> {
    send_and_finish_pair(
        source,
        writer,
        watch,
        &CancelPair::from_external(cancel),
        sent,
    )
}

fn send_and_finish_pair(
    source: &mut Source<'_>,
    writer: &mut StreamWriter,
    watch: CancelWatch,
    cancel: &CancelPair,
    sent: impl FnMut(u64),
) -> Result<(), TransferError> {
    send_pair(source, writer, cancel, sent)?;
    writer.finish().map_err(|e| {
        if cancel.is_cancelled() {
            TransferError::Cancelled
        } else {
            TransferError::Remote(e.to_string())
        }
    })?;
    drop(watch);
    Ok(())
}

/// Waits for the stream's close: `Ok` once the daemon has the batch and typed it.
fn wait(reader: StreamReader, cancel: &Cancel) -> Result<(), TransferError> {
    reader.wait_closed().map_err(|e| {
        if cancel.is_cancelled() {
            TransferError::Cancelled
        } else {
            remote_error(&e)
        }
    })
}

/// A stream's error as the daemon put it.
fn remote_error(e: &std::io::Error) -> TransferError {
    let e = e.to_string();
    let why = ["stream failed: ", "stream refused: "]
        .iter()
        .find_map(|p| e.strip_prefix(p))
        .unwrap_or(&e);
    TransferError::Remote(why.to_owned())
}

/// What [`download`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Downloaded {
    /// The file is still `if_version`: nothing was written.
    NotModified(DownloadInfo),
    /// The file is at `dest`.
    Saved(DownloadInfo),
}

/// Fetches the file at `path`, as `pane` sees it, into the folder `dir` (one others write to,
/// like Downloads) as `name`, or `name 2`, `name 3`… when that is taken. The file is written in
/// a new private folder of its own inside `dir`, then moved into `dir` by a rename that never
/// replaces anything: no file already in `dir` is written into, moved or deleted, whatever
/// else writes there meanwhile. Returns the file's details and where it was saved.
pub fn download_to_folder(
    host: Host,
    pane: PaneId,
    path: &str,
    dir: &Path,
    name: &str,
    cancel: &Cancel,
    progress: impl FnMut(Progress),
) -> Result<(DownloadInfo, PathBuf), TransferError> {
    let opener = UnixSocketOpener(host.socket.to_path_buf());
    download_to_folder_on(host.client, &opener, pane, path, dir, name, cancel, progress)
}

/// Like [`download_to_folder`], opening secondary streams via `opener`.
#[allow(clippy::too_many_arguments)]
pub fn download_to_folder_on(
    client: &Client,
    opener: &dyn StreamOpener,
    pane: PaneId,
    path: &str,
    dir: &Path,
    name: &str,
    cancel: &Cancel,
    mut progress: impl FnMut(Progress),
) -> Result<(DownloadInfo, PathBuf), TransferError> {
    if !client.has_capability(CAP_TRANSFER) {
        return Err(TransferError::Unsupported);
    }
    let name = if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        "file"
    } else {
        name
    };
    let shown = dir.join(name);
    let local = |e: std::io::Error| TransferError::Local(format!("{}: {e}", shown.display()));
    // `dir`, and the private folder made in it, held open: everything after is done through
    // them, not their names, which another writer could point elsewhere meanwhile.
    let folder =
        Dir::open(dir).map_err(|e| TransferError::Local(format!("{}: {e}", dir.display())))?;
    let (private_name, private) = loop {
        let private_name = format!(".thurm-{}", batch_id());
        match folder.make_private(&private_name) {
            Ok(private) => break (private_name, private),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(TransferError::Local(format!("{}: {e}", dir.display()))),
        }
    };
    let got = (|| {
        let file = private.create_new("part").map_err(local)?;
        let made = file_id(&file.metadata().map_err(local)?);
        let info = client.download_begin(pane, path, None)?;
        let ticket = info
            .ticket
            .as_deref()
            .ok_or_else(|| TransferError::Remote("the daemon sent no ticket".into()))?;
        fetch_into(opener, ticket, file, &shown, info.size, cancel, &mut progress)?;
        if !private
            .stat("part")
            .is_ok_and(|(id, kind, len)| id == made && kind == libc::S_IFREG && len == info.size)
        {
            return Err(TransferError::Local(format!(
                "{} changed while it came; nothing was saved",
                shown.display()
            )));
        }
        // Into `dir` under the first of its names that is free, taken in the same step.
        for n in 1..=10_000 {
            let dest = numbered(name, n);
            match private.rename_noreplace("part", &folder, &dest) {
                Ok(()) => return Ok((info, dir.join(dest))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(TransferError::Local(format!(
                        "{}: {e}",
                        dir.join(dest).display()
                    )));
                }
            }
        }
        Err(TransferError::Local(format!(
            "no free name for {name} in {}",
            dir.display()
        )))
    })();
    // The file, if it was not saved, and then the private folder, while its name is still the
    // folder made (empty, it is all that goes).
    private.unlink("part");
    if let Ok(ours) = private.id() {
        folder.remove_dir_if(&private_name, ours);
    }
    got
}

fn file_id(m: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}

/// A folder held open, so what is done in it is done there whatever its name comes to name.
struct Dir(std::os::fd::OwnedFd);

impl Dir {
    fn c(name: &str) -> std::io::Result<std::ffi::CString> {
        Ok(std::ffi::CString::new(name)?)
    }

    fn check(r: libc::c_int) -> std::io::Result<libc::c_int> {
        if r < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(r)
        }
    }

    fn open(path: &Path) -> std::io::Result<Dir> {
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        let p = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        let fd = Self::check(unsafe {
            libc::open(
                p.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        Ok(Dir(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }))
    }

    fn raw(&self) -> libc::c_int {
        use std::os::fd::AsRawFd;
        self.0.as_raw_fd()
    }

    /// Makes the folder `name` here, readable by this user only, and holds it open: the one
    /// made, as long as it is a folder of this user's, private, when opened.
    fn make_private(&self, name: &str) -> std::io::Result<Dir> {
        use std::os::fd::FromRawFd;
        let n = Self::c(name)?;
        Self::check(unsafe { libc::mkdirat(self.raw(), n.as_ptr(), 0o700) })?;
        let fd = Self::check(unsafe {
            libc::openat(
                self.raw(),
                n.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })?;
        let dir = Dir(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        Self::check(unsafe { libc::fstat(dir.raw(), &mut st) })?;
        if st.st_uid != unsafe { libc::getuid() } || st.st_mode & 0o777 != 0o700 {
            return Err(std::io::Error::other(
                "the folder made for the download was replaced",
            ));
        }
        Ok(dir)
    }

    fn id(&self) -> std::io::Result<(u64, u64)> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        Self::check(unsafe { libc::fstat(self.raw(), &mut st) })?;
        #[allow(clippy::unnecessary_cast)]
        Ok((st.st_dev as u64, st.st_ino as u64))
    }

    /// A new file `name` here for this user only, never through a link.
    fn create_new(&self, name: &str) -> std::io::Result<File> {
        use std::os::fd::FromRawFd;
        let n = Self::c(name)?;
        let fd = Self::check(unsafe {
            libc::openat(
                self.raw(),
                n.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        })?;
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// What `name` here is, not following a link: its device and inode, kind, and length.
    fn stat(&self, name: &str) -> std::io::Result<((u64, u64), libc::mode_t, u64)> {
        let n = Self::c(name)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        Self::check(unsafe {
            libc::fstatat(self.raw(), n.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW)
        })?;
        #[allow(clippy::unnecessary_cast)]
        Ok((
            (st.st_dev as u64, st.st_ino as u64),
            st.st_mode & libc::S_IFMT,
            st.st_size as u64,
        ))
    }

    fn unlink(&self, name: &str) {
        if let Ok(n) = Self::c(name) {
            unsafe { libc::unlinkat(self.raw(), n.as_ptr(), 0) };
        }
    }

    /// Removes the empty folder `name` here only while the name is the folder `ours`.
    fn remove_dir_if(&self, name: &str, ours: (u64, u64)) {
        if self
            .stat(name)
            .is_ok_and(|(id, kind, _)| id == ours && kind == libc::S_IFDIR)
            && let Ok(n) = Self::c(name)
        {
            unsafe { libc::unlinkat(self.raw(), n.as_ptr(), libc::AT_REMOVEDIR) };
        }
    }

    /// Gives `name` here the name `to` in `dest` only if nothing has that name, in one step.
    fn rename_noreplace(&self, name: &str, dest: &Dir, to: &str) -> std::io::Result<()> {
        let (a, b) = (Self::c(name)?, Self::c(to)?);
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let r = unsafe {
            libc::renameatx_np(
                self.raw(),
                a.as_ptr(),
                dest.raw(),
                b.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        // The system call itself: not every C library has a wrapper for it (musl's older ones).
        #[cfg(target_os = "linux")]
        let r = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                self.raw(),
                a.as_ptr(),
                dest.raw(),
                b.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
        let r = {
            let _ = (&a, &b, dest);
            return Err(std::io::ErrorKind::Unsupported.into());
        };
        if r == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

/// `name`, numbered `n` past the first (`a 2.txt`, as Finder names copies), within the 255
/// bytes a name may take: the part before the extension is cut, by whole characters, to make
/// room, and an extension too long by itself is cut too, keeping a character before it.
fn numbered(name: &str, n: u32) -> String {
    let (base, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    };
    let number = if n == 1 {
        String::new()
    } else {
        format!(" {n}")
    };
    let mut ext = ext.to_owned();
    while !ext.is_empty() && 1 + number.len() + 1 + ext.len() > 255 {
        ext.pop();
    }
    let tail = if ext.is_empty() {
        number
    } else {
        format!("{number}.{ext}")
    };
    let mut stem = if base.is_empty() { "file" } else { base }.to_owned();
    while stem.len() + tail.len() > 255 && !stem.is_empty() {
        stem.pop();
    }
    stem + &tail
}

/// Fetches the file at `path`, as `pane` sees it, into `dest` (written beside it first, then
/// moved into place, replacing whatever `dest` is: for a destination this caller owns, like a
/// cache's; [`download_to_folder`] saves into a folder others write to). With `if_version` still the file's version, writes nothing. A file over
/// `max_bytes` is refused before anything is sent.
#[allow(clippy::too_many_arguments)]
pub fn download(
    host: Host,
    pane: PaneId,
    path: &str,
    dest: &Path,
    if_version: Option<&str>,
    max_bytes: Option<u64>,
    cancel: &Cancel,
    progress: impl FnMut(Progress),
) -> Result<Downloaded, TransferError> {
    let opener = UnixSocketOpener(host.socket.to_path_buf());
    download_on(
        host.client,
        &opener,
        pane,
        path,
        dest,
        if_version,
        max_bytes,
        cancel,
        progress,
    )
}

/// Like [`download`], opening secondary streams via `opener`.
#[allow(clippy::too_many_arguments)]
pub fn download_on(
    client: &Client,
    opener: &dyn StreamOpener,
    pane: PaneId,
    path: &str,
    dest: &Path,
    if_version: Option<&str>,
    max_bytes: Option<u64>,
    cancel: &Cancel,
    mut progress: impl FnMut(Progress),
) -> Result<Downloaded, TransferError> {
    if !client.has_capability(CAP_TRANSFER) {
        return Err(TransferError::Unsupported);
    }
    let info = client.download_begin(pane, path, if_version)?;
    if info.not_modified {
        return Ok(Downloaded::NotModified(info));
    }
    if let Some(max) = max_bytes.filter(|max| info.size > *max) {
        // Its ticket is used up (opened and dropped at once) rather than left to lapse, where
        // it would count against this client's tickets for a minute.
        if let Some(ticket) = info.ticket.as_deref()
            && let Ok(conn) = opener.open_raw(stream::OPEN_TIMEOUT)
            && let Ok(opened) = stream::open_on_timeout(conn, ticket, stream::OPEN_TIMEOUT)
        {
            drop(opened);
        }
        return Err(TransferError::TooLarge {
            size: info.size,
            max,
        });
    }
    let ticket = info
        .ticket
        .as_deref()
        .ok_or_else(|| TransferError::Remote("the daemon sent no ticket".into()))?;
    // A read blocks until the host sends; Cancel ends the connection under it.
    // Where it goes first: a destination that cannot be written fails before any stream.
    let (part, file) = create_part(dest)?;
    if let Err(e) = fetch_into(opener, ticket, file, &part, info.size, cancel, &mut progress) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    std::fs::rename(&part, dest).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        TransferError::Local(format!("{}: {e}", dest.display()))
    })?;
    Ok(Downloaded::Saved(info))
}

/// What a copy says of a file it would have to replace, and was not told to.
pub const COPY_EXISTS: &str = "is there already (--force replaces it)";

/// Copies the file `src` to `dest` on the host ([`thurm_proto::CAP_COPY`]): a path of the
/// host's user, `~` and relative ones under its home, the file's own name inside it when it is
/// a folder. A file already there is replaced only with `replace`. The file is whole there or
/// not there at all. Returns where it is on the host, and its size.
pub fn copy_to(
    host: Host,
    src: &Path,
    dest: &str,
    replace: bool,
    cancel: &Cancel,
    progress: impl FnMut(Progress),
) -> Result<(String, u64), TransferError> {
    let opener = UnixSocketOpener(host.socket.to_path_buf());
    copy_to_on(host.client, &opener, src, dest, replace, cancel, progress)
}

/// Like [`copy_to`], opening secondary streams via `opener`.
pub fn copy_to_on(
    client: &Client,
    opener: &dyn StreamOpener,
    src: &Path,
    dest: &str,
    replace: bool,
    cancel: &Cancel,
    mut progress: impl FnMut(Progress),
) -> Result<(String, u64), TransferError> {
    if !client.has_capability(CAP_COPY) {
        return Err(TransferError::Unsupported);
    }
    let upload = Upload::Path(src.to_owned());
    let planned = plan(&upload)?;
    let (mut source, mode) = open_planned_with_mode(&planned)?;
    let (ticket, landed) = client.copy_to_begin(
        dest,
        &source.name,
        source.size,
        mode.unwrap_or(0o644),
        replace,
    )?;
    let (reader, writer, watch, handle) = open_watched(opener, &ticket.ticket, cancel)?;
    let mut p = Progress {
        done: 0,
        total: source.size,
    };
    progress(p);
    let writer = send_one(&mut source, writer, watch, &handle, cancel, |n| {
        p.done += n;
        progress(p);
    })?;
    wait_cancellable(reader, writer, handle, cancel)?;
    Ok((landed, p.total))
}

/// Copies the file at `path` on the host ([`thurm_proto::CAP_COPY`], read as [`copy_to`] reads
/// its destination) to `dest` here, under its own name inside `dest` when that is a folder. A
/// file already there is replaced only with `replace`, and only a regular file is. Written
/// beside its place first, then moved there. Returns where it is and its size.
pub fn copy_from(
    host: Host,
    path: &str,
    dest: &Path,
    replace: bool,
    cancel: &Cancel,
    progress: impl FnMut(Progress),
) -> Result<(PathBuf, u64), TransferError> {
    let opener = UnixSocketOpener(host.socket.to_path_buf());
    copy_from_on(host.client, &opener, path, dest, replace, cancel, progress)
}

/// Like [`copy_from`], opening secondary streams via `opener`.
pub fn copy_from_on(
    client: &Client,
    opener: &dyn StreamOpener,
    path: &str,
    dest: &Path,
    replace: bool,
    cancel: &Cancel,
    mut progress: impl FnMut(Progress),
) -> Result<(PathBuf, u64), TransferError> {
    if !client.has_capability(CAP_COPY) {
        return Err(TransferError::Unsupported);
    }
    let info = client.copy_from_begin(path)?;
    let ticket = info
        .ticket
        .as_deref()
        .ok_or_else(|| TransferError::Remote("the daemon sent no ticket".into()))?;
    // A copy refused here uses its ticket up (opened and dropped at once) rather than leave it
    // to lapse, counted against this client's tickets for a minute.
    let refuse = |e: TransferError| {
        if let Ok(conn) = opener.open_raw(stream::OPEN_TIMEOUT)
            && let Ok(opened) = stream::open_on_timeout(conn, ticket, stream::OPEN_TIMEOUT)
        {
            drop(opened);
        }
        e
    };
    let dest = if dest.is_dir() {
        let name = Path::new(&info.name)
            .file_name()
            .ok_or_else(|| refuse(TransferError::Remote("the host's file has no name".into())))?;
        dest.join(name)
    } else {
        dest.to_owned()
    };
    // Its mode once in place: the one of the file it replaces, else what a new file gets.
    let mode = match std::fs::symlink_metadata(&dest) {
        Ok(m) if !m.is_file() => {
            return Err(refuse(TransferError::Local(format!(
                "{} is not a regular file; it is not replaced",
                dest.display()
            ))));
        }
        Ok(_) if !replace => {
            return Err(refuse(TransferError::Local(format!(
                "{} {COPY_EXISTS}",
                dest.display()
            ))));
        }
        Ok(m) => std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0o644,
        Err(e) => {
            return Err(refuse(TransferError::Local(format!(
                "{}: {e}",
                dest.display()
            ))));
        }
    };
    let (part, file) = create_part(&dest).map_err(refuse)?;
    // The part itself, kept beside the handle that writes it: its bits are set through it, and
    // it tells whether the part's name is still this file.
    let ours = match file.try_clone() {
        Ok(ours) => ours,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            return Err(refuse(TransferError::Local(format!(
                "{}: {e}",
                part.display()
            ))));
        }
    };
    let placed = fetch_into(opener, ticket, file, &part, info.size, cancel, &mut progress)
        .and_then(|()| land_copy(&part, &ours, &dest, mode, replace));
    // Moved into place, the part's name is gone; linked there, or failed, it is not. Only
    // while the name is still this copy's file: what someone put in its place is theirs.
    if names(&part, &ours) {
        let _ = std::fs::remove_file(&part);
    }
    placed.map(|()| (dest, info.size))
}

/// Whether `path` is still the name of `file` (not a link, nor another file, put in its place).
fn names(path: &Path, file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::symlink_metadata(path), file.metadata()) {
        (Ok(at), Ok(ours)) => at.is_file() && (at.dev(), at.ino()) == (ours.dev(), ours.ino()),
        _ => false,
    }
}

/// Gives the whole file `ours`, written as `part`, the permission bits `mode` and puts it at
/// `dest` ([`place_copy`]). The bits are set through the open file, not its name: in a folder
/// others can change, the name may lead elsewhere by now, and a file of the user's must not get
/// these bits in its place. A part whose name is no longer this file is not placed.
fn land_copy(
    part: &Path,
    ours: &File,
    dest: &Path,
    mode: u32,
    replace: bool,
) -> Result<(), TransferError> {
    ours.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(mode))
        .map_err(|e| TransferError::Local(format!("{}: {e}", dest.display())))?;
    if !names(part, ours) {
        return Err(TransferError::Local(format!(
            "{} was changed while the file was written; nothing was copied",
            part.display()
        )));
    }
    place_copy(part, dest, replace)
}

/// Puts the whole file `part` at `dest`. With `replace`, over a regular file there, and only
/// one: what is there is looked at again now, as a link or a folder may have come since the
/// copy was asked for. Without, only where nothing is.
fn place_copy(part: &Path, dest: &Path, replace: bool) -> Result<(), TransferError> {
    let local = |e: std::io::Error| TransferError::Local(format!("{}: {e}", dest.display()));
    if !replace {
        // Into its place without replacing a file that came there meanwhile.
        return std::fs::hard_link(part, dest).map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => {
                TransferError::Local(format!("{} {COPY_EXISTS}", dest.display()))
            }
            _ => local(e),
        });
    }
    match std::fs::symlink_metadata(dest) {
        Ok(m) if !m.is_file() => {
            return Err(TransferError::Local(format!(
                "{} is not a regular file; it is not replaced",
                dest.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(local(e)),
    }
    std::fs::rename(part, dest).map_err(local)
}

/// Opens the stream `ticket` reserved and writes the `size` bytes it sends into `file` (`shown`
/// in errors), Cancel cutting it short; a failed receive aborts the stream within bounds.
/// Leaves cleaning up `file` to the caller, who alone knows what it is.
fn fetch_into(
    opener: &dyn StreamOpener,
    ticket: &str,
    file: File,
    shown: &Path,
    size: u64,
    cancel: &Cancel,
    progress: &mut impl FnMut(Progress),
) -> Result<(), TransferError> {
    let (mut reader, mut writer, _watch, handle) = open_watched(opener, ticket, cancel)?;
    if let Err(e) = receive(&mut reader, file, shown, size, cancel, progress) {
        abort(writer, &handle);
        return Err(e);
    }
    writer
        .finish()
        .map_err(|e| TransferError::Remote(e.to_string()))
        .and_then(|()| wait(reader, cancel))
}

/// Shuts a stream's connection down once `cancel` is set, until dropped: a read blocked on a
/// host that stopped sending then returns.
struct CancelWatch {
    /// Set + woken to stop the watch at once.
    stop: Option<(Arc<AtomicBool>, WakeSlot)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CancelWatch {
    /// Starts watching; an error when no thread can watch, as Cancel could not stop a read.
    #[cfg_attr(not(test), allow(dead_code))]
    fn start(
        cancel: Cancel,
        socket: std::os::unix::net::UnixStream,
    ) -> std::io::Result<CancelWatch> {
        Self::start_with(cancel, socket, |watch| {
            std::thread::Builder::new()
                .name("transfer-cancel".into())
                .spawn(watch)
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn start_with(
        cancel: Cancel,
        socket: std::os::unix::net::UnixStream,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>>,
    ) -> std::io::Result<CancelWatch> {
        Self::start_pair_with(CancelPair::from_external(&cancel), socket, spawn)
    }

    fn start_pair(
        cancel: CancelPair,
        socket: std::os::unix::net::UnixStream,
    ) -> std::io::Result<CancelWatch> {
        Self::start_pair_with(cancel, socket, |watch| {
            std::thread::Builder::new()
                .name("transfer-cancel".into())
                .spawn(watch)
        })
    }

    fn start_pair_with(
        cancel: CancelPair,
        socket: std::os::unix::net::UnixStream,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>>,
    ) -> std::io::Result<CancelWatch> {
        let slot = new_wake_slot();
        let stopped = Arc::new(AtomicBool::new(false));
        cancel.subscribe(&slot);
        let stopped_w = Arc::clone(&stopped);
        let slot_w = Arc::clone(&slot);
        let thread = spawn(Box::new(move || {
            let mut guard = slot_w.0.lock();
            loop {
                if cancel.is_cancelled() {
                    drop(guard);
                    let _ = socket.shutdown(std::net::Shutdown::Both);
                    return;
                }
                if stopped_w.load(Ordering::Acquire) {
                    return;
                }
                *guard = false;
                if cancel.is_cancelled() || stopped_w.load(Ordering::Acquire) {
                    continue;
                }
                slot_w.1.wait(&mut guard);
            }
        }))?;
        Ok(CancelWatch {
            stop: Some((stopped, slot)),
            thread: Some(thread),
        })
    }
}

impl Drop for CancelWatch {
    fn drop(&mut self) {
        if let Some((stopped, slot)) = self.stop.take() {
            stopped.store(true, Ordering::Release);
            wake_slot(&slot);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A new file beside `dest` that this download alone writes until whole: two downloads to
/// the same place never share one.
fn create_part(dest: &Path) -> Result<(PathBuf, File), TransferError> {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    // A short name of its own: `dest`'s may already be as long as names go.
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let part = dest.with_file_name(format!(".thurm-{}-{n}.part", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&part)
        {
            Ok(file) => return Ok((part, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(TransferError::Local(format!("{}: {e}", part.display())));
            }
        }
    }
}

fn receive(
    reader: &mut StreamReader,
    mut file: File,
    part: &Path,
    size: u64,
    cancel: &Cancel,
    progress: &mut impl FnMut(Progress),
) -> Result<(), TransferError> {
    let local = |e: std::io::Error| TransferError::Local(format!("{}: {e}", part.display()));
    let mut buf = vec![0u8; MAX_DATA];
    let mut p = Progress {
        done: 0,
        total: size,
    };
    progress(p);
    loop {
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) if cancel.is_cancelled() => return Err(TransferError::Cancelled),
            Err(e) => return Err(remote_error(&e)),
        };
        p.done += n as u64;
        if p.done > size {
            return Err(TransferError::Remote(
                "the host sent more than the file's size".into(),
            ));
        }
        file.write_all(&buf[..n]).map_err(local)?;
        progress(p);
    }
    if p.done != size {
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        return Err(TransferError::Remote(format!(
            "{} of {size} bytes arrived",
            p.done
        )));
    }
    file.sync_all().map_err(local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    use thurm_proto::stream::StreamFrame;
    use thurm_proto::{
        CAP_ACTIVE_SIZE, CAP_STREAMS, Envelope, PROTOCOL_VERSION, Request, Response, ServerMessage,
        codec,
    };

    fn temp_dir(_name: &str) -> PathBuf {
        // Keep the directory name short and independent of `name` so Unix socket paths
        // (`<dir>/mock.sock`, `<dir>/daemon.sock`) stay well under macOS's 104-byte
        // `SUN_LEN` even when `std::env::temp_dir()` is a ~50-byte `/var/folders/.../T/` path.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tt-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A daemon's end of a stream: answers the Hello and the StreamOpen, then the frames it
    /// gets until a `Close`, which it answers with `answer`.
    fn fake_daemon(answer: StreamClose) -> (UnixStream, std::thread::JoinHandle<Vec<StreamFrame>>) {
        fake_daemon_then(move |r, w| {
            let mut seen = Vec::new();
            while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                let done = matches!(frame, StreamFrame::Close(_));
                seen.push(frame);
                if done {
                    thurm_proto::stream::write_frame(w, &StreamFrame::Close(answer)).unwrap();
                    break;
                }
            }
            seen
        })
    }

    /// A daemon's end that answers the Hello and the StreamOpen, then runs `then`.
    fn fake_daemon_then(
        then: impl FnOnce(&mut std::io::BufReader<UnixStream>, &mut UnixStream) -> Vec<StreamFrame>
        + Send
        + 'static,
    ) -> (UnixStream, std::thread::JoinHandle<Vec<StreamFrame>>) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let daemon = std::thread::spawn(move || {
            let mut r = std::io::BufReader::new(theirs.try_clone().unwrap());
            let mut w = theirs;
            for _ in 0..2 {
                let frame = codec::read_frame(&mut r).unwrap().unwrap();
                let env: Envelope = codec::decode(&frame).unwrap();
                let result = match env.request {
                    Request::Hello { .. } => Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "fixture".into(),
                        capabilities: vec![
                            CAP_ACTIVE_SIZE.into(),
                            CAP_STREAMS.into(),
                            CAP_TRANSFER.into(),
                        ],
                    },
                    _ => Response::Ok,
                };
                let msg = ServerMessage::Response {
                    id: env.id,
                    result: Ok(result),
                };
                codec::write_message(&mut w, &msg).unwrap();
            }
            then(&mut r, &mut w)
        });
        (ours, daemon)
    }

    #[test]
    fn cancel_ends_a_download_the_host_stopped_sending() {
        // Some bytes, then nothing, the connection held open.
        let (socket, daemon) = fake_daemon_then(|r, w| {
            thurm_proto::stream::write_frame(w, &StreamFrame::Data(b"part".to_vec())).unwrap();
            let mut seen = Vec::new();
            while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                seen.push(frame);
            }
            seen
        });
        let shutdown = socket.try_clone().unwrap();
        let (mut reader, _writer) = stream::open_on(socket, "ticket").unwrap();
        let dir = temp_dir("stalled");
        let (part, file) = create_part(&dir.join("big.bin")).unwrap();
        let cancel = Cancel::default();
        let watch = CancelWatch::start(cancel.clone(), shutdown).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let theirs = cancel.clone();
        let reading = std::thread::spawn(move || {
            let mut seen = Progress::default();
            let got = receive(&mut reader, file, &part, 1000, &theirs, &mut |p| seen = p);
            let _ = tx.send((got, seen));
        });
        std::thread::sleep(Duration::from_millis(150));
        cancel.cancel();
        let (got, seen) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the read stayed blocked after Cancel");
        assert!(matches!(got, Err(TransferError::Cancelled)), "{got:?}");
        assert_eq!(seen.done, 4);
        reading.join().unwrap();
        drop(watch);
        daemon.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nothing_at_the_path_is_told_from_other_failures() {
        let missing = ClientError::Daemon(format!("notes.md: {}", thurm_proto::DOWNLOAD_NOT_FOUND));
        assert!(matches!(
            TransferError::from(missing),
            TransferError::NotFound(_)
        ));
        let denied = ClientError::Daemon("cannot open notes.md: Permission denied".into());
        assert!(matches!(
            TransferError::from(denied),
            TransferError::Remote(_)
        ));
        assert!(matches!(
            TransferError::from(ClientError::Disconnected),
            TransferError::Remote(_)
        ));
    }

    #[test]
    fn cancelling_while_the_batch_waits_aborts_its_stream() {
        let (socket, daemon) =
            fake_daemon(StreamClose::Internal("the upload was cancelled".into()));
        let handle = socket.try_clone().unwrap();
        let (reader, mut writer) = stream::open_on(socket, "ticket").unwrap();
        writer.write_all(b"all of it").unwrap();
        writer.finish().unwrap();
        let cancel = Cancel::default();
        let later = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            later.cancel();
        });
        let got = wait_cancellable(reader, writer, handle, &cancel);
        assert!(matches!(got, Err(TransferError::Cancelled)), "{got:?}");
        assert_eq!(
            daemon.join().unwrap(),
            [
                StreamFrame::Data(b"all of it".to_vec()),
                StreamFrame::End,
                StreamFrame::Close(StreamClose::Aborted)
            ]
        );
    }

    #[test]
    fn a_copy_sends_the_bits_of_the_file_it_opened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("copy-mode");
        let path = dir.join("secret.txt");
        std::fs::write(&path, b"private").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let upload = Upload::Path(path.clone());
        let planned = plan(&upload).unwrap();
        let (mut source, mode) = open_planned_with_mode(&planned).unwrap();
        // Another file takes the name once this one is open: the bytes and the bits sent are
        // still the first one's.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"public!").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(mode, Some(0o600));
        let mut sent = Vec::new();
        source.reader.read_to_end(&mut sent).unwrap();
        assert_eq!(sent, b"private");
        // Bytes have no bits of their own.
        let data = Upload::Data {
            name: "a".into(),
            data: vec![1],
        };
        let (_, mode) = open_planned_with_mode(&plan(&data).unwrap()).unwrap();
        assert_eq!(mode, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_link_in_a_parts_place_gets_neither_the_copys_bits_nor_removed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("copy-swap");
        let dest = dir.join("dest.txt");
        let private = dir.join("private.key");
        std::fs::write(&private, b"secret").unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        // The part's name leads to a private file of the user's by the time the copy is whole.
        let (part, mut file) = create_part(&dest).unwrap();
        file.write_all(b"new").unwrap();
        std::fs::remove_file(&part).unwrap();
        std::os::unix::fs::symlink(&private, &part).unwrap();
        let e = land_copy(&part, &file, &dest, 0o644, true).unwrap_err();
        assert!(e.to_string().contains("was changed while"), "{e}");
        assert_eq!(
            mode(&private),
            0o600,
            "the link's target got the copy's bits"
        );
        assert_eq!(std::fs::read(&private).unwrap(), b"secret");
        assert!(!dest.exists());
        // Not this copy's to remove.
        assert!(!names(&part, &file));
        std::fs::remove_file(&part).unwrap();

        // Another file under the part's name is no more this copy's than a link.
        let (part, file) = create_part(&dest).unwrap();
        std::fs::remove_file(&part).unwrap();
        std::fs::write(&part, b"theirs").unwrap();
        assert!(land_copy(&part, &file, &dest, 0o644, false).is_err());
        assert!(!dest.exists() && !names(&part, &file));
        std::fs::remove_file(&part).unwrap();

        // Left alone, the part lands with the bits asked for.
        let (part, mut file) = create_part(&dest).unwrap();
        file.write_all(b"new").unwrap();
        assert!(names(&part, &file));
        land_copy(&part, &file, &dest, 0o640, false).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        assert_eq!(mode(&dest), 0o640);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_copy_replaces_only_a_regular_file_that_is_there_when_it_lands() {
        let dir = temp_dir("copy-place");
        let part = dir.join(".part");
        let dest = dir.join("dest.txt");
        let target = dir.join("target.txt");
        std::fs::write(&target, b"kept").unwrap();
        let fresh = || std::fs::write(&part, b"new").unwrap();

        // A link that took the destination's place while the file came: kept, with its target.
        fresh();
        std::os::unix::fs::symlink(&target, &dest).unwrap();
        let e = place_copy(&part, &dest, true).unwrap_err();
        assert!(e.to_string().contains("not a regular file"), "{e}");
        assert!(std::fs::symlink_metadata(&dest).unwrap().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"kept");
        // A dangling link is a link all the same.
        std::fs::remove_file(&dest).unwrap();
        std::os::unix::fs::symlink(dir.join("nothing"), &dest).unwrap();
        assert!(place_copy(&part, &dest, true).is_err());
        assert!(!dir.join("nothing").exists());
        // So is a folder.
        std::fs::remove_file(&dest).unwrap();
        std::fs::create_dir(&dest).unwrap();
        assert!(place_copy(&part, &dest, true).is_err());
        std::fs::remove_dir(&dest).unwrap();

        // A regular file gives way, and nothing there is fine too.
        std::fs::write(&dest, b"old").unwrap();
        place_copy(&part, &dest, true).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        std::fs::remove_file(&dest).unwrap();
        fresh();
        place_copy(&part, &dest, true).unwrap();
        // Not to be replaced: a file that came meanwhile is kept.
        fresh();
        std::fs::write(&dest, b"theirs").unwrap();
        let e = place_copy(&part, &dest, false).unwrap_err();
        assert!(e.to_string().contains(COPY_EXISTS), "{e}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"theirs");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_taken_name_is_numbered_within_what_names_take() {
        assert_eq!(numbered("a.txt", 1), "a.txt");
        assert_eq!(numbered("a.txt", 2), "a 2.txt");
        assert_eq!(numbered("Makefile", 2), "Makefile 2");
        assert_eq!(numbered(".bashrc", 3), ".bashrc 3");
        assert_eq!(numbered("a.tar.gz", 2), "a.tar 2.gz");
        // A name as long as names go is cut to make room for its number.
        let long = "l".repeat(251) + ".txt";
        assert_eq!(numbered(&long, 1), long);
        let second = numbered(&long, 2);
        assert_eq!(second.len(), 255);
        assert!(second.ends_with(" 2.txt"), "{second}");
        // By whole characters.
        let wide = "é".repeat(125) + ".txt";
        let second = numbered(&wide, 2);
        assert!(
            second.len() <= 255 && second.ends_with(" 2.txt"),
            "{second}"
        );
        // So is an extension as long as names go, a character kept before it.
        let long_ext = "a.".to_owned() + &"e".repeat(253);
        assert_eq!(numbered(&long_ext, 1), long_ext);
        let second = numbered(&long_ext, 2);
        assert!(
            second.len() <= 255 && second.starts_with("a 2."),
            "{second}"
        );
    }

    #[test]
    fn no_thread_to_wait_for_the_outcome_aborts_the_batch() {
        // What reaches the daemon; the app does not stay for an answer.
        let (socket, daemon) = fake_daemon_then(|r, _| {
            let mut seen = Vec::new();
            while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                seen.push(frame);
            }
            seen
        });
        let handle = socket.try_clone().unwrap();
        let (reader, mut writer) = stream::open_on(socket, "ticket").unwrap();
        writer.write_all(b"all of it").unwrap();
        writer.finish().unwrap();
        let got = wait_cancellable_with(reader, writer, handle, &Cancel::default(), |_| {
            Err(std::io::Error::other("no threads left"))
        });
        assert!(
            matches!(&got, Err(TransferError::Local(why)) if why.contains("no threads left")),
            "{got:?}"
        );
        assert_eq!(
            daemon.join().unwrap(),
            [
                StreamFrame::Data(b"all of it".to_vec()),
                StreamFrame::End,
                StreamFrame::Close(StreamClose::Aborted)
            ]
        );
    }

    #[test]
    fn a_cancel_too_late_reports_what_the_daemon_did() {
        // The daemon was typing the paths already: it closes Ok, and the upload went.
        let (socket, daemon) = fake_daemon(StreamClose::Ok);
        let handle = socket.try_clone().unwrap();
        let (reader, mut writer) = stream::open_on(socket, "ticket").unwrap();
        writer.finish().unwrap();
        let cancel = Cancel::default();
        cancel.cancel();
        assert!(wait_cancellable(reader, writer, handle, &cancel).is_ok());
        daemon.join().unwrap();
    }

    #[test]
    fn a_fifo_is_refused_without_waiting_for_a_writer() {
        let dir = temp_dir("fifo");
        let fifo = dir.join("pipe");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let link = dir.join("link");
        std::os::unix::fs::symlink(&fifo, &link).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let results = [fifo, link].map(|p| plan(&Upload::Path(p)).err().map(|e| e.to_string()));
            let _ = tx.send(results);
        });
        let results = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("opening a FIFO blocked");
        for e in results {
            assert!(
                e.as_deref()
                    .is_some_and(|e| e.contains("not a regular file")),
                "{e:?}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn each_download_writes_a_part_of_its_own() {
        let dir = temp_dir("parts");
        let dest = dir.join("same.txt");
        let (a, mut fa) = create_part(&dest).unwrap();
        let (b, mut fb) = create_part(&dest).unwrap();
        assert_ne!(a, b);
        fa.write_all(b"first").unwrap();
        fb.write_all(b"second").unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), b"first");
        assert_eq!(std::fs::read(&b).unwrap(), b"second");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Descriptors this process has open.
    fn open_fds() -> usize {
        std::fs::read_dir("/dev/fd").map_or(0, |d| d.count())
    }

    #[test]
    fn a_large_batch_is_checked_without_holding_its_files_open() {
        let dir = temp_dir("many");
        let uploads: Vec<Upload> = (0..300)
            .map(|i| {
                let path = dir.join(format!("f{i}"));
                std::fs::write(&path, b"x").unwrap();
                Upload::Path(path)
            })
            .collect();
        let before = open_fds();
        let planned = uploads
            .iter()
            .map(plan)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        // Other tests open some meanwhile; a file each would be 300.
        assert!(open_fds() < before + 50, "{before} -> {}", open_fds());
        assert_eq!(planned.len(), 300);
        assert_eq!(planned.iter().map(|p| p.size).sum::<u64>(), 300);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_changed_after_it_was_checked_is_not_sent() {
        let dir = temp_dir("changed");
        let path = dir.join("a.txt");
        std::fs::write(&path, b"short").unwrap();
        let upload = Upload::Path(path.clone());
        let planned = plan(&upload).unwrap();
        std::fs::write(&path, b"longer now").unwrap();
        let e = open_planned(&planned).err().unwrap();
        assert!(e.to_string().contains("changed since it was chosen"), "{e}");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(open_planned(&planned).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn no_thread_to_watch_for_cancel_is_an_error() {
        let (a, _b) = UnixStream::pair().unwrap();
        let started = CancelWatch::start_with(Cancel::default(), a, |_| {
            Err(std::io::Error::other("no threads left"))
        });
        assert!(started.is_err());
    }

    #[test]
    fn cancel_ends_an_upload_the_host_stopped_taking() {
        // The host takes nothing after the handshake, the connection held open.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (socket, daemon) = fake_daemon_then(move |_, _| {
            let _ = held.recv();
            Vec::new()
        });
        let shutdown = socket.try_clone().unwrap();
        let (_reader, mut writer) = stream::open_on(socket, "ticket").unwrap();
        let cancel = Cancel::default();
        let watch = CancelWatch::start(cancel.clone(), shutdown).unwrap();
        let theirs = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let data = vec![1u8; 16 << 20];
            let mut source = Source {
                name: "big".into(),
                size: data.len() as u64,
                reader: Box::new(std::io::Cursor::new(data)),
            };
            let _ = tx.send(send(&mut source, &mut writer, &theirs, |_| {}));
        });
        std::thread::sleep(Duration::from_millis(150));
        cancel.cancel();
        let got = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the write stayed blocked after Cancel");
        assert!(matches!(got, Err(TransferError::Cancelled)), "{got:?}");
        drop(watch);
        let _ = release.send(());
        daemon.join().unwrap();
    }

    #[test]
    fn a_name_as_long_as_names_go_downloads() {
        let dir = temp_dir("long-name");
        let dest = dir.join(format!("{}.txt", "n".repeat(251)));
        std::fs::write(&dest, b"").unwrap();
        let (part, mut file) = create_part(&dest).unwrap();
        file.write_all(b"data").unwrap();
        std::fs::rename(&part, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"data");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancel_ends_an_end_the_host_stopped_taking() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (socket, daemon) = fake_daemon_then(move |_, _| {
            let _ = held.recv();
            Vec::new()
        });
        let shutdown = socket.try_clone().unwrap();
        let (_reader, mut writer) = stream::open_on(socket, "ticket").unwrap();
        // The host reads nothing: fill the connection until it takes no more.
        shutdown.set_nonblocking(true).unwrap();
        let junk = vec![0u8; 64 * 1024];
        while (&shutdown).write(&junk).is_ok() {}
        shutdown.set_nonblocking(false).unwrap();
        let cancel = Cancel::default();
        let watch = CancelWatch::start(cancel.clone(), shutdown).unwrap();
        let theirs = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut empty = Source {
                name: "empty".into(),
                size: 0,
                reader: Box::new(std::io::empty()),
            };
            let _ = tx.send(send_and_finish(
                &mut empty,
                &mut writer,
                watch,
                &theirs,
                |_| {},
            ));
        });
        std::thread::sleep(Duration::from_millis(150));
        cancel.cancel();
        let got = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("writing the End stayed blocked after Cancel");
        assert!(matches!(got, Err(TransferError::Cancelled)), "{got:?}");
        let _ = release.send(());
        daemon.join().unwrap();
    }

    #[test]
    fn cancel_while_waiting_ends_even_if_the_host_stopped_reading() {
        // The host took everything up to the End, then reads and answers nothing.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (socket, daemon) = fake_daemon_then(move |r, _| {
            while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                if frame == StreamFrame::End {
                    break;
                }
            }
            let _ = held.recv();
            Vec::new()
        });
        let handle = socket.try_clone().unwrap();
        let fill = socket.try_clone().unwrap();
        let (reader, mut writer) = stream::open_on(socket, "ticket").unwrap();
        writer.write_all(b"all of it").unwrap();
        writer.finish().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        // Its side of the connection full: no abort frame can go out.
        fill.set_nonblocking(true).unwrap();
        let junk = vec![0u8; 64 * 1024];
        while (&fill).write(&junk).is_ok() {}
        fill.set_nonblocking(false).unwrap();
        let cancel = Cancel::default();
        let theirs = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(wait_cancellable(reader, writer, handle, &theirs));
        });
        std::thread::sleep(Duration::from_millis(100));
        cancel.cancel();
        let got = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("Cancel stayed stuck on the abort");
        assert!(matches!(got, Err(TransferError::Cancelled)), "{got:?}");
        let _ = release.send(());
        daemon.join().unwrap();
    }

    #[test]
    fn a_file_failing_to_read_ends_its_stream_even_if_the_host_stopped_reading() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (socket, daemon) = fake_daemon_then(move |_, _| {
            let _ = held.recv();
            Vec::new()
        });
        let shutdown = socket.try_clone().unwrap();
        let handle = socket.try_clone().unwrap();
        let fill = socket.try_clone().unwrap();
        let (_reader, writer) = stream::open_on(socket, "ticket").unwrap();
        fill.set_nonblocking(true).unwrap();
        let junk = vec![0u8; 64 * 1024];
        while (&fill).write(&junk).is_ok() {}
        fill.set_nonblocking(false).unwrap();
        let cancel = Cancel::default();
        let watch = CancelWatch::start(cancel.clone(), shutdown).unwrap();
        struct Unreadable;
        impl Read for Unreadable {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("the disk went away"))
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut source = Source {
                name: "gone.txt".into(),
                size: 10,
                reader: Box::new(Unreadable),
            };
            let got = send_one(&mut source, writer, watch, &handle, &cancel, |_| {});
            let _ = tx.send(got.err().map(|e| e.to_string()));
        });
        let got = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("aborting the stream stayed blocked");
        assert!(got.is_some_and(|e| e.contains("the disk went away")));
        let _ = release.send(());
        daemon.join().unwrap();
    }

    #[test]
    fn a_watch_stops_at_once() {
        let (a, _b) = UnixStream::pair().unwrap();
        let watch = CancelWatch::start(Cancel::default(), a).unwrap();
        // Let its thread settle into its wait.
        std::thread::sleep(Duration::from_millis(20));
        let started = std::time::Instant::now();
        drop(watch);
        assert!(
            started.elapsed() < Duration::from_millis(25),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn cancel_stops_a_stream_the_daemon_is_slow_to_open() {
        // The daemon end reads the handshake and answers nothing.
        let (ours, theirs) = UnixStream::pair().unwrap();
        let shutdown = ours.try_clone().unwrap();
        let handle = ours.try_clone().unwrap();
        let cancel = Cancel::default();
        let theirs_cancel = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let got = open_watched_on(ours, shutdown, handle, "ticket", &theirs_cancel);
            let _ = tx.send(got.err().map(|e| matches!(e, TransferError::Cancelled)));
        });
        std::thread::sleep(Duration::from_millis(150));
        cancel.cancel();
        let got = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Cancel did not stop the handshake");
        assert_eq!(got, Some(true));
        drop(theirs);
    }

    fn start_mock_transfer_server(
        dir: &Path,
        on_begin: impl Fn(&str, u64, Option<&UploadBatch>) -> Result<String, String> + Send + Sync + 'static,
        on_stream: impl Fn(String, &mut std::io::BufReader<UnixStream>, &mut UnixStream)
        + Send
        + Sync
        + 'static,
    ) -> (PathBuf, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        start_mock_transfer_server_with_caps(dir, &[], on_begin, on_stream)
    }

    fn start_mock_transfer_server_with_caps(
        dir: &Path,
        extra_caps: &[&str],
        on_begin: impl Fn(&str, u64, Option<&UploadBatch>) -> Result<String, String> + Send + Sync + 'static,
        on_stream: impl Fn(String, &mut std::io::BufReader<UnixStream>, &mut UnixStream)
        + Send
        + Sync
        + 'static,
    ) -> (PathBuf, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        use std::os::unix::net::UnixListener;
        let sock = dir.join("mock.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let on_begin = Arc::new(on_begin);
        let on_stream = Arc::new(on_stream);
        let extra_caps: Vec<String> = extra_caps.iter().map(|s| (*s).to_owned()).collect();
        let handle = std::thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_srv.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let on_begin = Arc::clone(&on_begin);
                        let on_stream = Arc::clone(&on_stream);
                        let extra_caps = extra_caps.clone();
                        conns.push(std::thread::spawn(move || {
                            let mut r = std::io::BufReader::new(stream.try_clone().unwrap());
                            let mut w = stream;
                            while let Ok(Some(frame)) = codec::read_frame(&mut r) {
                                let env: Envelope = codec::decode(&frame).unwrap();
                                match env.request {
                                    Request::Hello { .. } => {
                                        let mut capabilities = vec![
                                            CAP_ACTIVE_SIZE.into(),
                                            CAP_STREAMS.into(),
                                            CAP_TRANSFER.into(),
                                        ];
                                        capabilities.extend(extra_caps.iter().cloned());
                                        let msg = ServerMessage::Response {
                                            id: env.id,
                                            result: Ok(Response::Hello {
                                                version: PROTOCOL_VERSION,
                                                daemon_pid: 1,
                                                restored: false,
                                                build: "fixture".into(),
                                                capabilities,
                                            }),
                                        };
                                        let _ = codec::write_message(&mut w, &msg);
                                    }
                                    Request::UploadBegin {
                                        name, size, batch, ..
                                    }
                                    | Request::UploadBeginCwd {
                                        name, size, batch, ..
                                    } => {
                                        let res = on_begin(&name, size, batch.as_ref()).map(
                                            |ticket| Response::Ticket {
                                                ticket,
                                                expires_ms: 5000,
                                            },
                                        );
                                        let msg = ServerMessage::Response {
                                            id: env.id,
                                            result: res,
                                        };
                                        let _ = codec::write_message(&mut w, &msg);
                                    }
                                    Request::StreamOpen { ticket } => {
                                        let msg = ServerMessage::Response {
                                            id: env.id,
                                            result: Ok(Response::Ok),
                                        };
                                        if codec::write_message(&mut w, &msg).is_ok() {
                                            on_stream(ticket, &mut r, &mut w);
                                        }
                                        break;
                                    }
                                    _ => {
                                        let msg = ServerMessage::Response {
                                            id: env.id,
                                            result: Ok(Response::Ok),
                                        };
                                        let _ = codec::write_message(&mut w, &msg);
                                    }
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for c in conns {
                let _ = c.join();
            }
        });
        (sock, stop, handle)
    }

    #[test]
    fn pipelined_upload_runs_multiple_streams_concurrently() {
        use std::sync::atomic::AtomicUsize;

        let dir = temp_dir("pipelined-concurrent");
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let concurrent_peak = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let seen_indices = Arc::new(std::sync::Mutex::new(Vec::new()));

        let active_s = Arc::clone(&active);
        let peak_s = Arc::clone(&concurrent_peak);
        let barrier_s = Arc::clone(&barrier);
        let indices_s = Arc::clone(&seen_indices);
        let (sock, stop, srv) = start_mock_transfer_server(
            &dir,
            move |name, _, batch| {
                if let Some(b) = batch {
                    indices_s.lock().unwrap().push(b.index);
                }
                Ok(format!("ticket-{name}"))
            },
            move |_ticket, r, w| {
                let cur = active_s.fetch_add(1, Ordering::SeqCst) + 1;
                peak_s.fetch_max(cur, Ordering::SeqCst);
                // All 4 streams must open concurrently before any sends StreamFrame::End.
                barrier_s.wait();
                while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                    if matches!(frame, StreamFrame::End) {
                        let _ = thurm_proto::stream::write_frame(
                            w,
                            &StreamFrame::Close(StreamClose::Ok),
                        );
                        break;
                    }
                }
                active_s.fetch_sub(1, Ordering::SeqCst);
            },
        );

        let stream = thurm_client::connect_daemon(&sock).unwrap();
        let client = Client::from_stream(stream, "test", true, &[], |_| {}, || {}).unwrap();
        let files: Vec<Upload> = (0..4)
            .map(|i| Upload::Data {
                name: format!("f{i}.bin"),
                data: vec![i as u8; 1024],
            })
            .collect();
        let mut progress_events = Vec::new();
        upload(
            Host {
                client: &client,
                socket: &sock,
            },
            1,
            &files,
            &Cancel::default(),
            |p| progress_events.push(p),
        )
        .unwrap();

        assert_eq!(concurrent_peak.load(Ordering::SeqCst), 4);
        let mut indices = seen_indices.lock().unwrap().clone();
        indices.sort_unstable();
        assert_eq!(indices, vec![0, 1, 2, 3]);
        assert_eq!(progress_events.last().map(|p| (p.done, p.total)), Some((4096, 4096)));

        drop(client);
        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pipelined_upload_aborts_parked_and_inflight_streams_on_worker_error() {
        let dir = temp_dir("pipelined-error");
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let aborted_tickets = Arc::new(std::sync::Mutex::new(Vec::new()));
        let aborted_s = Arc::clone(&aborted_tickets);
        let (fast_abort_tx, fast_abort_rx) = std::sync::mpsc::channel();
        let fast_abort_tx = std::sync::Mutex::new(fast_abort_tx);
        let inflight_entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inflight_s = Arc::clone(&inflight_entered);

        let (sock, stop, srv) = start_mock_transfer_server(
            &dir,
            move |name, _, _| {
                if name == "fail.bin" {
                    return Err("rejected by daemon".into());
                }
                Ok(format!("ticket-{name}"))
            },
            move |ticket, r, w| {
                if ticket == "ticket-fast.bin" {
                    while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                        if matches!(frame, StreamFrame::End) {
                            break;
                        }
                    }
                    if let Ok(Some(StreamFrame::Close(StreamClose::Aborted))) =
                        thurm_proto::stream::read_frame(r)
                    {
                        aborted_s.lock().unwrap().push(ticket.clone());
                        let _ = fast_abort_tx.lock().unwrap().send(ticket);
                        let _ = thurm_proto::stream::write_frame(
                            w,
                            &StreamFrame::Close(StreamClose::Internal("aborted".into())),
                        );
                    }
                } else {
                    inflight_s.fetch_add(1, Ordering::SeqCst);
                    // Stop reading so the client stays blocked in `send_pair` until CancelWatch
                    // shuts down its socket.
                    let _ = release_rx.lock().unwrap().recv();
                }
            },
        );

        let stream = thurm_client::connect_daemon(&sock).unwrap();
        let client = Client::from_stream(stream, "test", true, &[], |_| {}, || {}).unwrap();
        // 5 files across MAX_CONCURRENT_UPLOADS = 4: indices 0..4 start concurrently (`fast.bin`
        // + 3 stalled `slow-*.bin` streams); whichever worker finishes `fast.bin` parks it in
        // `last` and then picks index 4 (`fail.bin`), triggering immediate error abort of both
        // parked `fast.bin` and all in-flight `slow-*.bin` workers.
        let files = vec![
            Upload::Data {
                name: "fast.bin".into(),
                data: vec![1u8; 64],
            },
            Upload::Data {
                name: "slow-1.bin".into(),
                data: vec![2u8; 16 << 20],
            },
            Upload::Data {
                name: "slow-2.bin".into(),
                data: vec![3u8; 16 << 20],
            },
            Upload::Data {
                name: "slow-3.bin".into(),
                data: vec![4u8; 16 << 20],
            },
            Upload::Data {
                name: "fail.bin".into(),
                data: vec![5u8; 64],
            },
        ];

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let err = upload(
                Host {
                    client: &client,
                    socket: &sock,
                },
                1,
                &files,
                &Cancel::default(),
                |_| {},
            )
            .unwrap_err();
            let _ = tx.send((err, client));
        });

        let (err, client) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("pipelined upload must abort promptly on worker error");
        assert!(
            matches!(&err, TransferError::Remote(msg) if msg.contains("rejected by daemon")),
            "expected worker Remote error, got {err:?}"
        );
        fast_abort_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("parked last stream must send Close(Aborted)");

        drop(release_tx);
        drop(client);
        stop.store(true, Ordering::Release);
        srv.join().unwrap();

        assert!(
            aborted_tickets
                .lock()
                .unwrap()
                .iter()
                .any(|t| t == "ticket-fast.bin"),
            "parked last stream must be aborted: {:?}",
            *aborted_tickets.lock().unwrap()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pipelined_upload_cancel_stops_all_active_workers() {
        let dir = temp_dir("pipelined-cancel");
        let barrier = Arc::new(std::sync::Barrier::new(4)); // 3 streams + test thread
        let barrier_s = Arc::clone(&barrier);
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let (sock, stop, srv) = start_mock_transfer_server(
            &dir,
            move |name, _, _| Ok(format!("ticket-{name}")),
            move |_ticket, _r, _w| {
                barrier_s.wait();
                // Stop reading so all 3 active streams block mid-send until CancelWatch cuts
                // their sockets.
                let _ = release_rx.lock().unwrap().recv();
            },
        );

        let stream = thurm_client::connect_daemon(&sock).unwrap();
        let client = Client::from_stream(stream, "test", true, &[], |_| {}, || {}).unwrap();
        let cancel = Cancel::default();
        let cancel_trigger = cancel.clone();

        std::thread::spawn(move || {
            barrier.wait();
            std::thread::sleep(Duration::from_millis(30));
            cancel_trigger.cancel();
        });

        let files: Vec<Upload> = (0..3)
            .map(|i| Upload::Data {
                name: format!("slow-{i}.bin"),
                data: vec![i as u8; 16 << 20],
            })
            .collect();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let res = upload(
                Host {
                    client: &client,
                    socket: &sock,
                },
                1,
                &files,
                &cancel,
                |_| {},
            );
            let _ = tx.send((res, client));
        });

        let (res, client) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("pipelined upload must stop promptly on cancel");
        assert!(matches!(res, Err(TransferError::Cancelled)), "{res:?}");

        drop(release_tx);
        drop(client);
        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn abort_ticket_times_out_promptly_on_stalled_socket() {
        use std::os::unix::net::UnixListener;

        let dir = temp_dir("abort-to");

        // Case 1: listener accepts and reads Hello, then stalls without replying.
        let hello_sock = dir.join("h.sock");
        let listener = UnixListener::bind(&hello_sock).unwrap();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel::<()>();
        let srv1 = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let _ = codec::read_frame(&mut conn);
            let _ = seen_tx.send(());
            let _ = rel_rx.recv();
            drop(conn);
        });
        let started = std::time::Instant::now();
        abort_ticket(&UnixSocketOpener(hello_sock), "t-hello-stall");
        let elapsed = started.elapsed();
        seen_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("abort_ticket must connect and send Hello");
        assert!(
            elapsed < Duration::from_millis(2500),
            "abort_ticket stalled on Hello took {elapsed:?} (expected ~ABORT_WRITE 1s, << 10s OPEN_TIMEOUT)"
        );
        let _ = rel_tx.send(());
        srv1.join().unwrap();

        // Case 2: listener answers Hello, reads StreamOpen, then stalls without replying.
        let open_sock = dir.join("o.sock");
        let listener2 = UnixListener::bind(&open_sock).unwrap();
        let (seen_tx2, seen_rx2) = std::sync::mpsc::channel();
        let (rel_tx2, rel_rx2) = std::sync::mpsc::channel::<()>();
        let srv2 = std::thread::spawn(move || {
            let (conn, _) = listener2.accept().unwrap();
            let mut r = std::io::BufReader::new(conn.try_clone().unwrap());
            let mut w = conn;
            let hello_frame = codec::read_frame(&mut r).unwrap().unwrap();
            let hello: Envelope = codec::decode(&hello_frame).unwrap();
            codec::write_message(
                &mut w,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "fixture".into(),
                        capabilities: vec![
                            CAP_ACTIVE_SIZE.into(),
                            CAP_STREAMS.into(),
                            CAP_TRANSFER.into(),
                        ],
                    }),
                },
            )
            .unwrap();
            let _ = codec::read_frame(&mut r);
            let _ = seen_tx2.send(());
            let _ = rel_rx2.recv();
            drop((r, w));
        });
        let started2 = std::time::Instant::now();
        abort_ticket(&UnixSocketOpener(open_sock), "t-open-stall");
        let elapsed2 = started2.elapsed();
        seen_rx2
            .recv_timeout(Duration::from_secs(1))
            .expect("abort_ticket must reach StreamOpen");
        assert!(
            elapsed2 < Duration::from_millis(2500),
            "abort_ticket stalled on StreamOpen took {elapsed2:?} (expected ~ABORT_WRITE 1s, << 10s OPEN_TIMEOUT)"
        );
        let _ = rel_tx2.send(());
        srv2.join().unwrap();

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn external_cancel_after_upload_begin_aborts_reserved_tickets() {
        for (label, count) in [("single", 1usize), ("multi", 3usize)] {
            let dir = temp_dir(&format!("ext-c-{label}"));
            let cancel = Cancel::default();
            let cancel_on_begin = cancel.clone();
            let reserved = Arc::new(std::sync::Mutex::new(Vec::new()));
            let reserved_s = Arc::clone(&reserved);
            let aborted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let aborted_s = Arc::clone(&aborted);
            let (aborted_tx, aborted_rx) = std::sync::mpsc::channel();
            let aborted_tx = std::sync::Mutex::new(aborted_tx);

            let (sock, stop, srv) = start_mock_transfer_server(
                &dir,
                move |name, _, _| {
                    // Cancel immediately once upload_begin reserves a ticket, before the client
                    // opens the stream.
                    let ticket = format!("ticket-{name}");
                    reserved_s.lock().unwrap().push(ticket.clone());
                    cancel_on_begin.cancel();
                    Ok(ticket)
                },
                move |ticket, r, w| {
                    while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                        if matches!(frame, StreamFrame::Close(StreamClose::Aborted)) {
                            aborted_s.lock().unwrap().push(ticket.clone());
                            let _ = aborted_tx.lock().unwrap().send(ticket);
                            let _ = thurm_proto::stream::write_frame(
                                w,
                                &StreamFrame::Close(StreamClose::Internal("aborted".into())),
                            );
                            break;
                        }
                    }
                },
            );

            let stream = thurm_client::connect_daemon(&sock).unwrap();
            let client = Client::from_stream(stream, "test", true, &[], |_| {}, || {}).unwrap();
            let files: Vec<Upload> = (0..count)
                .map(|i| Upload::Data {
                    name: format!("f{i}.bin"),
                    data: vec![i as u8; 1024],
                })
                .collect();

            let res = upload(
                Host {
                    client: &client,
                    socket: &sock,
                },
                1,
                &files,
                &cancel,
                |_| {},
            );
            assert!(
                matches!(res, Err(TransferError::Cancelled)),
                "{label}: expected Cancelled, got {res:?}"
            );

            let mut expected = reserved.lock().unwrap().clone();
            assert!(
                !expected.is_empty(),
                "{label}: expected at least one reserved ticket before cancel"
            );
            for _ in 0..expected.len() {
                aborted_rx
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap_or_else(|e| {
                        panic!(
                            "{label}: timed out waiting for Close(Aborted) on {expected:?}: {e}"
                        )
                    });
            }

            drop(client);
            stop.store(true, Ordering::Release);
            srv.join().unwrap();

            let mut got_aborted = aborted.lock().unwrap().clone();
            expected.sort();
            got_aborted.sort();
            assert_eq!(
                got_aborted, expected,
                "{label}: expected abort_ticket to send Close(Aborted) for every reserved ticket"
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn wait_cancellable_wakes_immediately_on_cancel() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (socket, daemon) = fake_daemon_then(move |r, w| {
            while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                if matches!(frame, StreamFrame::Close(StreamClose::Aborted)) {
                    let _ = thurm_proto::stream::write_frame(
                        w,
                        &StreamFrame::Close(StreamClose::Internal("aborted".into())),
                    );
                    break;
                }
            }
            let _ = held.recv();
            Vec::new()
        });
        let handle = socket.try_clone().unwrap();
        let (reader, mut writer) = stream::open_on(socket, "ticket").unwrap();
        writer.write_all(b"payload").unwrap();
        writer.finish().unwrap();

        let cancel = Cancel::default();
        let trigger = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let res = wait_cancellable(reader, writer, handle, &cancel);
            let _ = tx.send((res, started.elapsed()));
        });

        std::thread::sleep(Duration::from_millis(20));
        let cancel_at = std::time::Instant::now();
        trigger.cancel();
        let (res, _) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("wait_cancellable did not wake promptly");
        let wake_elapsed = cancel_at.elapsed();
        assert!(matches!(res, Err(TransferError::Cancelled)), "{res:?}");
        assert!(
            wake_elapsed < Duration::from_secs(1),
            "expected event-driven wake < 1s, took {wake_elapsed:?}"
        );

        let _ = release.send(());
        waiter.join().unwrap();
        daemon.join().unwrap();
    }

    #[test]
    fn cancel_watch_pair_wakes_immediately_on_external_or_internal_cancel() {
        for use_internal in [false, true] {
            let (ours, theirs) = UnixStream::pair().unwrap();
            theirs
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let pair = CancelPair::from_external(&Cancel::default());
            let watch = CancelWatch::start_pair(pair.clone(), ours).unwrap();
            // Let the watch thread enter its condition wait before triggering.
            std::thread::sleep(Duration::from_millis(15));
            let triggered = std::time::Instant::now();
            if use_internal {
                pair.internal.cancel();
            } else {
                pair.external.cancel();
            }
            let mut buf = [0u8; 1];
            let read_res = theirs.try_clone().unwrap().read(&mut buf);
            let elapsed = triggered.elapsed();
            assert!(
                matches!(read_res, Ok(0))
                    || read_res.as_ref().is_err_and(|e| !matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    )),
                "peer should observe EOF/shutdown: {read_res:?}"
            );
            assert!(
                elapsed < Duration::from_secs(1),
                "use_internal={use_internal}: expected wake < 1s, took {elapsed:?}"
            );
            drop(watch);
        }
    }

    #[test]
    fn transfer_error_kind_classifies_all_four_structured_kinds() {
        assert_eq!(
            TransferError::Local("a.txt changed since it was chosen".into()).kind(),
            Some(TransferErrorKind::FileChanged)
        );
        assert_eq!(
            TransferError::Local("a.txt grew while it was sent".into()).kind(),
            Some(TransferErrorKind::FileChanged)
        );
        assert_eq!(
            TransferError::Local("a.txt got shorter while it was sent".into()).kind(),
            Some(TransferErrorKind::FileChanged)
        );
        assert_eq!(
            TransferError::Remote("5 of the 10 bytes announced arrived".into()).kind(),
            Some(TransferErrorKind::FileChanged)
        );

        assert_eq!(
            TransferError::Remote("not enough free space for a.txt: 1 MiB free".into()).kind(),
            Some(TransferErrorKind::NoSpace)
        );
        assert_eq!(
            TransferError::Remote("this host's disk can take too few more files (3 left)".into())
                .kind(),
            Some(TransferErrorKind::NoSpace)
        );
        assert_eq!(
            TransferError::Remote("cannot write part: No space left on device".into()).kind(),
            Some(TransferErrorKind::NoSpace)
        );
        assert_eq!(
            TransferError::Remote("cannot write part: Disk quota exceeded".into()).kind(),
            Some(TransferErrorKind::NoSpace)
        );

        let disconnected = TransferError::from(ClientError::Disconnected);
        assert!(matches!(&disconnected, TransferError::Remote(_)));
        assert_eq!(disconnected.kind(), Some(TransferErrorKind::Disconnected));
        assert_eq!(
            TransferError::Remote("the upload stalled".into()).kind(),
            Some(TransferErrorKind::Disconnected)
        );
        assert_eq!(
            TransferError::Remote("Broken pipe (os error 32)".into()).kind(),
            Some(TransferErrorKind::Disconnected)
        );

        assert_eq!(
            TransferError::Remote("This terminal has closed.".into()).kind(),
            Some(TransferErrorKind::TerminalClosed)
        );
        assert_eq!(
            TransferError::Remote("no such pane: 42".into()).kind(),
            Some(TransferErrorKind::TerminalClosed)
        );

        let partial_closed = TransferError::Remote(
            "This terminal has closed. (2 already published in working directory: a.txt, folder)"
                .into(),
        );
        assert_eq!(
            partial_closed.kind(),
            Some(TransferErrorKind::TerminalClosed)
        );
        assert!(partial_closed.has_partial_publish_detail());
        assert!(
            TransferError::Remote(
                "This terminal has closed. (256 already published in working directory)".into()
            )
            .has_partial_publish_detail()
        );
        // A published filename that itself contains the marker phrase must not shadow the
        // count-prefixed partial-publication header.
        assert!(
            TransferError::Remote(
                "This terminal has closed. (1 already published in working directory: notes already published in working directory.txt)".into()
            )
            .has_partial_publish_detail()
        );
        assert!(
            !TransferError::Remote("This terminal has closed.".into()).has_partial_publish_detail()
        );
        assert!(
            !TransferError::Remote(
                "cannot open a already published in working directory.txt: no space left on device"
                    .into()
            )
            .has_partial_publish_detail()
        );

        assert_eq!(TransferError::Cancelled.kind(), None);
        assert_eq!(TransferError::Unsupported.kind(), None);
        assert_eq!(TransferError::Folder("dir".into()).kind(), None);
        assert_eq!(TransferError::Remote("something else".into()).kind(), None);
    }

    #[test]
    fn upload_on_and_download_on_use_custom_stream_opener() {
        use std::sync::atomic::AtomicUsize;

        struct CountingOpener {
            sock: PathBuf,
            opens: Arc<AtomicUsize>,
        }
        impl StreamOpener for CountingOpener {
            fn open_raw(&self, timeout: std::time::Duration) -> Result<UnixStream, ClientError> {
                self.opens.fetch_add(1, Ordering::SeqCst);
                UnixSocketOpener(self.sock.clone()).open_raw(timeout)
            }
        }

        let dir = temp_dir("custom-opener");
        let received = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let received_s = Arc::clone(&received);
        let (sock, stop, srv) = start_mock_transfer_server(
            &dir,
            move |name, _, _| Ok(format!("ticket-{name}")),
            move |_ticket, r, w| {
                while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                    match frame {
                        StreamFrame::Data(d) => received_s.lock().unwrap().extend_from_slice(&d),
                        StreamFrame::End => {
                            let _ = thurm_proto::stream::write_frame(
                                w,
                                &StreamFrame::Close(StreamClose::Ok),
                            );
                            break;
                        }
                        StreamFrame::Close(_) => break,
                    }
                }
            },
        );

        let stream = thurm_client::connect_daemon(&sock).unwrap();
        let client = Client::from_stream(stream, "test", true, &[], |_| {}, || {}).unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let opener = CountingOpener {
            sock: sock.clone(),
            opens: Arc::clone(&opens),
        };
        let files = [Upload::Data {
            name: "a.bin".into(),
            data: b"via-custom-opener".to_vec(),
        }];
        upload_on(&client, &opener, 1, &files, &Cancel::default(), |_| {}).unwrap();
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert_eq!(*received.lock().unwrap(), b"via-custom-opener");

        drop(client);
        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn open_watched_pair_checks_cancel_before_and_after_open_raw() {
        use std::sync::atomic::AtomicUsize;

        struct CancelDuringOpen {
            calls: Arc<AtomicUsize>,
            cancel: Cancel,
            peer: std::sync::Mutex<Option<UnixStream>>,
        }
        impl StreamOpener for CancelDuringOpen {
            fn open_raw(&self, _timeout: std::time::Duration) -> Result<UnixStream, ClientError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.cancel.cancel();
                let (ours, theirs) = UnixStream::pair().unwrap();
                *self.peer.lock().unwrap() = Some(theirs);
                Ok(ours)
            }
        }

        // 1. Pre-cancelled: `open_raw` is not invoked at all.
        let calls_pre = Arc::new(AtomicUsize::new(0));
        let pre_cancel = Cancel::default();
        pre_cancel.cancel();
        let pre_opener = CancelDuringOpen {
            calls: Arc::clone(&calls_pre),
            cancel: pre_cancel.clone(),
            peer: std::sync::Mutex::new(None),
        };
        let res = open_watched_pair(&pre_opener, "t", &CancelPair::from_external(&pre_cancel));
        assert!(matches!(res, Err(TransferError::Cancelled)));
        assert_eq!(calls_pre.load(Ordering::SeqCst), 0);

        // 2. Cancelled during `open_raw`: returns Cancelled immediately and shuts down socket.
        let calls_mid = Arc::new(AtomicUsize::new(0));
        let mid_cancel = Cancel::default();
        let mid_opener = CancelDuringOpen {
            calls: Arc::clone(&calls_mid),
            cancel: mid_cancel.clone(),
            peer: std::sync::Mutex::new(None),
        };
        let res = open_watched_pair(&mid_opener, "t", &CancelPair::from_external(&mid_cancel));
        assert!(matches!(res, Err(TransferError::Cancelled)));
        assert_eq!(calls_mid.load(Ordering::SeqCst), 1);
        let mut peer = mid_opener.peer.lock().unwrap().take().unwrap();
        let mut buf = [0u8; 1];
        assert_eq!(peer.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn upload_on_failing_opener_does_not_redial_abort_ticket() {
        use std::sync::atomic::AtomicUsize;

        struct FailingOpener {
            calls: Arc<AtomicUsize>,
        }
        impl StreamOpener for FailingOpener {
            fn open_raw(&self, _timeout: std::time::Duration) -> Result<UnixStream, ClientError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(30));
                Err(ClientError::Connect("dial failed".into()))
            }
        }

        for (label, count) in [("single", 1usize), ("multi", 4usize)] {
            let dir = temp_dir(&format!("fail-opener-{label}"));
            let (sock, stop, srv) =
                start_mock_transfer_server(&dir, |name, _, _| Ok(format!("ticket-{name}")), |_, _, _| {});

            let stream = thurm_client::connect_daemon(&sock).unwrap();
            let client = Client::from_stream(stream, "test", true, &[], |_| {}, || {}).unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let opener = FailingOpener {
                calls: Arc::clone(&calls),
            };
            let files: Vec<Upload> = (0..count)
                .map(|i| Upload::Data {
                    name: format!("f{i}.bin"),
                    data: vec![i as u8; 16],
                })
                .collect();

            let err = upload_on(&client, &opener, 1, &files, &Cancel::default(), |_| {}).unwrap_err();
            assert!(
                matches!(err, TransferError::Remote(ref m) if m.contains("dial failed")),
                "{label}: expected Connect error, got {err:?}"
            );
            let n_calls = calls.load(Ordering::SeqCst);
            assert!(
                n_calls >= 1 && n_calls <= count,
                "{label}: expected at most {count} open_raw calls (no abort_ticket redial), got {n_calls}"
            );

            drop(client);
            stop.store(true, Ordering::Release);
            srv.join().unwrap();
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn upload_on_cancel_during_stalled_stream_open_returns_promptly_without_redial() {
        use std::sync::atomic::AtomicUsize;

        struct StalledOpenOpener {
            calls: Arc<AtomicUsize>,
            seen_open_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            srv_threads: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
        }
        impl StreamOpener for StalledOpenOpener {
            fn open_raw(&self, _timeout: std::time::Duration) -> Result<UnixStream, ClientError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let (ours, theirs) = UnixStream::pair().unwrap();
                let seen_tx = self.seen_open_tx.lock().unwrap().take();
                let rel_rx = self.release_rx.lock().unwrap().take();
                let jh = std::thread::spawn(move || {
                    let mut r = std::io::BufReader::new(theirs.try_clone().unwrap());
                    let mut w = theirs;
                    let Ok(Some(hello_frame)) = codec::read_frame(&mut r) else {
                        return;
                    };
                    let hello: Envelope = codec::decode(&hello_frame).unwrap();
                    let _ = codec::write_message(
                        &mut w,
                        &ServerMessage::Response {
                            id: hello.id,
                            result: Ok(Response::Hello {
                                version: PROTOCOL_VERSION,
                                daemon_pid: 1,
                                restored: false,
                                build: "fixture".into(),
                                capabilities: vec![
                                    CAP_ACTIVE_SIZE.into(),
                                    CAP_STREAMS.into(),
                                    CAP_TRANSFER.into(),
                                ],
                            }),
                        },
                    );
                    // Read StreamOpen, then stall without replying.
                    let _ = codec::read_frame(&mut r);
                    if let Some(tx) = seen_tx {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = rel_rx {
                        let _ = rx.recv();
                    }
                });
                self.srv_threads.lock().unwrap().push(jh);
                Ok(ours)
            }
        }

        let dir = temp_dir("stalled-open-cancel");
        let (sock, stop, srv) =
            start_mock_transfer_server(&dir, |name, _, _| Ok(format!("ticket-{name}")), |_, _, _| {});
        let stream = thurm_client::connect_daemon(&sock).unwrap();
        let client = Client::from_stream(stream, "test", true, &[], |_| {}, || {}).unwrap();

        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let opener = Arc::new(StalledOpenOpener {
            calls: Arc::clone(&calls),
            seen_open_tx: std::sync::Mutex::new(Some(seen_tx)),
            release_rx: std::sync::Mutex::new(Some(rel_rx)),
            srv_threads: std::sync::Mutex::new(Vec::new()),
        });
        let cancel = Cancel::default();
        let cancel_trigger = cancel.clone();
        let opener_w = Arc::clone(&opener);

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let uploader = std::thread::spawn(move || {
            let files = [Upload::Data {
                name: "stalled.bin".into(),
                data: vec![1u8; 32],
            }];
            let res = upload_on(&client, opener_w.as_ref(), 1, &files, &cancel, |_| {});
            let _ = done_tx.send((res, client));
        });

        seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("StreamOpen did not reach server");
        let cancel_at = std::time::Instant::now();
        cancel_trigger.cancel();

        let (res, client) = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("upload_on did not return after cancel during StreamOpen");
        let cancel_elapsed = cancel_at.elapsed();
        assert!(matches!(res, Err(TransferError::Cancelled)), "{res:?}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "must not redial abort_ticket on cancelled StreamOpen"
        );
        assert!(
            cancel_elapsed < Duration::from_millis(500),
            "expected prompt cancel without 1s ABORT_WRITE hang, took {cancel_elapsed:?}"
        );

        let _ = rel_tx.send(());
        uploader.join().unwrap();
        for jh in opener.srv_threads.lock().unwrap().drain(..) {
            jh.join().unwrap();
        }
        drop(client);
        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upload_on_aborts_ticket_when_stream_open_fails_without_cancel() {
        use std::sync::atomic::AtomicUsize;

        struct DropFirstThenPassOpener {
            sock: PathBuf,
            calls: Arc<AtomicUsize>,
        }
        impl StreamOpener for DropFirstThenPassOpener {
            fn open_raw(&self, timeout: std::time::Duration) -> Result<UnixStream, ClientError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // First connection drops immediately before answering Hello (not cancelled).
                    let (ours, theirs) = UnixStream::pair().unwrap();
                    drop(theirs);
                    Ok(ours)
                } else {
                    UnixSocketOpener(self.sock.clone()).open_raw(timeout)
                }
            }
        }

        let dir = temp_dir("open-fail-abort");
        let (aborted_tx, aborted_rx) = std::sync::mpsc::channel();
        let aborted_tx = std::sync::Mutex::new(aborted_tx);
        let (sock, stop, srv) = start_mock_transfer_server(
            &dir,
            |name, _, _| Ok(format!("ticket-{name}")),
            move |ticket, r, w| {
                while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                    if matches!(frame, StreamFrame::Close(StreamClose::Aborted)) {
                        let _ = aborted_tx.lock().unwrap().send(ticket.clone());
                        let _ = thurm_proto::stream::write_frame(
                            w,
                            &StreamFrame::Close(StreamClose::Internal("aborted".into())),
                        );
                        break;
                    }
                }
            },
        );
        let stream = thurm_client::connect_daemon(&sock).unwrap();
        let client = Client::from_stream(stream, "test", true, &[], |_| {}, || {}).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let opener = DropFirstThenPassOpener {
            sock: sock.clone(),
            calls: Arc::clone(&calls),
        };
        let files = [Upload::Data {
            name: "x.bin".into(),
            data: vec![7u8; 16],
        }];
        let res = upload_on(&client, &opener, 1, &files, &Cancel::default(), |_| {});
        assert!(res.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let aborted = aborted_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected abort_ticket when open_on failed without cancel");
        assert_eq!(aborted, "ticket-x.bin");

        drop(client);
        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upload_on_sibling_upload_begin_error_aborts_tickets_in_open_raw_and_open_on() {
        use std::sync::atomic::AtomicUsize;

        struct BarrierOpener {
            sock: PathBuf,
            calls: AtomicUsize,
            entered_open_on_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
            entered_open_raw_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_open_raw_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_open_raw_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            srv_threads: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
        }
        impl StreamOpener for BarrierOpener {
            fn open_raw(&self, timeout: Duration) -> Result<UnixStream, ClientError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Worker A: enters `stream::open_on`, signals `entered_open_on_tx`, and waits
                    // until `CancelWatch` cuts its socket on `batch_abort`, then releases Worker B.
                    let (ours, theirs) = UnixStream::pair().unwrap();
                    let entered_tx = self.entered_open_on_tx.lock().unwrap().take().unwrap();
                    let release_tx = self.release_open_raw_tx.lock().unwrap().take().unwrap();
                    let jh = std::thread::spawn(move || {
                        let mut r = std::io::BufReader::new(theirs.try_clone().unwrap());
                        let mut w = theirs;
                        let Ok(Some(hello_frame)) = codec::read_frame(&mut r) else {
                            return;
                        };
                        let hello: Envelope = codec::decode(&hello_frame).unwrap();
                        let _ = codec::write_message(
                            &mut w,
                            &ServerMessage::Response {
                                id: hello.id,
                                result: Ok(Response::Hello {
                                    version: PROTOCOL_VERSION,
                                    daemon_pid: 1,
                                    restored: false,
                                    build: "fixture".into(),
                                    capabilities: vec![
                                        CAP_ACTIVE_SIZE.into(),
                                        CAP_STREAMS.into(),
                                        CAP_TRANSFER.into(),
                                    ],
                                }),
                            },
                        );
                        let _ = codec::read_frame(&mut r);
                        let _ = entered_tx.send(());
                        let mut buf = [0u8; 1];
                        loop {
                            match r.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                        }
                        let _ = release_tx.send(());
                    });
                    self.srv_threads.lock().unwrap().push(jh);
                    Ok(ours)
                } else if n == 1 {
                    // Worker B: signals `entered_open_raw_tx`, waits until `batch_abort` has
                    // already fired (proven by `CancelWatch` cutting Worker A), then returns `Ok`
                    // so Worker B hits post-`open_raw` cancel check.
                    let entered_tx = self.entered_open_raw_tx.lock().unwrap().take().unwrap();
                    let release_rx = self.release_open_raw_rx.lock().unwrap().take().unwrap();
                    let _ = entered_tx.send(());
                    release_rx
                        .recv_timeout(Duration::from_secs(2))
                        .expect("batch_abort did not wake worker A");
                    UnixSocketOpener(self.sock.clone()).open_raw(timeout)
                } else {
                    UnixSocketOpener(self.sock.clone()).open_raw(timeout)
                }
            }
        }

        let dir = temp_dir("sibling-begin-abort");
        let expected_aborted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let expected_s = Arc::clone(&expected_aborted);
        let aborted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let aborted_s = Arc::clone(&aborted);
        let (aborted_tx, aborted_rx) = std::sync::mpsc::channel();
        let aborted_tx = std::sync::Mutex::new(aborted_tx);

        let (entered_open_on_tx, entered_open_on_rx) = std::sync::mpsc::channel();
        let (entered_open_raw_tx, entered_open_raw_rx) = std::sync::mpsc::channel();
        let (release_open_raw_tx, release_open_raw_rx) = std::sync::mpsc::channel();
        let entered_open_on_rx = std::sync::Mutex::new(entered_open_on_rx);
        let entered_open_raw_rx = std::sync::Mutex::new(entered_open_raw_rx);
        let begin_calls = AtomicUsize::new(0);

        let (sock, stop, srv) = start_mock_transfer_server(
            &dir,
            move |name, _, _| {
                let n = begin_calls.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    let ticket = format!("ticket-{name}");
                    expected_s.lock().unwrap().push(ticket.clone());
                    Ok(ticket)
                } else {
                    entered_open_on_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(2))
                        .expect("worker A did not enter stream::open_on");
                    entered_open_raw_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(2))
                        .expect("worker B did not enter open_raw");
                    Err("rejected by daemon".into())
                }
            },
            move |ticket, r, w| {
                while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                    if matches!(frame, StreamFrame::Close(StreamClose::Aborted)) {
                        aborted_s.lock().unwrap().push(ticket.clone());
                        let _ = aborted_tx.lock().unwrap().send(ticket);
                        let _ = thurm_proto::stream::write_frame(
                            w,
                            &StreamFrame::Close(StreamClose::Internal("aborted".into())),
                        );
                        break;
                    }
                }
            },
        );

        let stream = thurm_client::connect_daemon(&sock).unwrap();
        let client = Client::from_stream(stream, "test", true, &[], |_| {}, || {}).unwrap();
        let opener = BarrierOpener {
            sock: sock.clone(),
            calls: AtomicUsize::new(0),
            entered_open_on_tx: std::sync::Mutex::new(Some(entered_open_on_tx)),
            entered_open_raw_tx: std::sync::Mutex::new(Some(entered_open_raw_tx)),
            release_open_raw_tx: std::sync::Mutex::new(Some(release_open_raw_tx)),
            release_open_raw_rx: std::sync::Mutex::new(Some(release_open_raw_rx)),
            srv_threads: std::sync::Mutex::new(Vec::new()),
        };
        let files = [
            Upload::Data {
                name: "a.bin".into(),
                data: vec![1u8; 32],
            },
            Upload::Data {
                name: "b.bin".into(),
                data: vec![2u8; 32],
            },
            Upload::Data {
                name: "c.bin".into(),
                data: vec![3u8; 32],
            },
        ];

        let res = upload_on(&client, &opener, 1, &files, &Cancel::default(), |_| {});
        assert!(
            matches!(res, Err(TransferError::Remote(ref m)) if m.contains("rejected by daemon")),
            "expected rejected by daemon error, got {res:?}"
        );

        let mut expected = expected_aborted.lock().unwrap().clone();
        assert_eq!(expected.len(), 2, "expected 2 reserved sibling tickets");
        for _ in 0..expected.len() {
            aborted_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("timed out waiting for sibling Close(Aborted)");
        }
        let mut got_aborted = aborted.lock().unwrap().clone();
        expected.sort();
        got_aborted.sort();
        assert_eq!(
            got_aborted, expected,
            "both sibling tickets (open_raw and stream::open_on) must be aborted"
        );

        for jh in opener.srv_threads.lock().unwrap().drain(..) {
            jh.join().unwrap();
        }
        drop(client);
        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn open_watched_pair_outcome_distinguishes_external_and_internal_cancel() {
        use std::sync::atomic::AtomicUsize;

        enum OpenBehavior {
            Fail,
            CancelThenOk(Cancel),
            CancelDuringHello(Cancel),
            CancelDuringStreamOpen(Cancel),
            DropPeerImmediately,
        }
        struct OutcomeOpener {
            behavior: OpenBehavior,
            calls: AtomicUsize,
            threads: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
        }
        impl StreamOpener for OutcomeOpener {
            fn open_raw(&self, _timeout: Duration) -> Result<UnixStream, ClientError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                match &self.behavior {
                    OpenBehavior::Fail => Err(ClientError::Connect("dial failed".into())),
                    OpenBehavior::CancelThenOk(c) => {
                        c.cancel();
                        let (ours, _theirs) = UnixStream::pair().unwrap();
                        Ok(ours)
                    }
                    OpenBehavior::CancelDuringHello(c) => {
                        let (ours, theirs) = UnixStream::pair().unwrap();
                        let cancel_trigger = c.clone();
                        let jh = std::thread::spawn(move || {
                            let mut r = std::io::BufReader::new(theirs);
                            let Ok(Some(_hello_frame)) = codec::read_frame(&mut r) else {
                                return;
                            };
                            cancel_trigger.cancel();
                            let mut buf = [0u8; 1];
                            loop {
                                match r.read(&mut buf) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {}
                                }
                            }
                        });
                        self.threads.lock().unwrap().push(jh);
                        Ok(ours)
                    }
                    OpenBehavior::CancelDuringStreamOpen(c) => {
                        let (ours, theirs) = UnixStream::pair().unwrap();
                        let cancel_trigger = c.clone();
                        let jh = std::thread::spawn(move || {
                            let mut r = std::io::BufReader::new(theirs.try_clone().unwrap());
                            let mut w = theirs;
                            let Ok(Some(hello_frame)) = codec::read_frame(&mut r) else {
                                return;
                            };
                            let hello: Envelope = codec::decode(&hello_frame).unwrap();
                            let _ = codec::write_message(
                                &mut w,
                                &ServerMessage::Response {
                                    id: hello.id,
                                    result: Ok(Response::Hello {
                                        version: PROTOCOL_VERSION,
                                        daemon_pid: 1,
                                        restored: false,
                                        build: "fixture".into(),
                                        capabilities: vec![
                                            CAP_ACTIVE_SIZE.into(),
                                            CAP_STREAMS.into(),
                                            CAP_TRANSFER.into(),
                                        ],
                                    }),
                                },
                            );
                            let _ = codec::read_frame(&mut r);
                            cancel_trigger.cancel();
                            let mut buf = [0u8; 1];
                            loop {
                                match r.read(&mut buf) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {}
                                }
                            }
                        });
                        self.threads.lock().unwrap().push(jh);
                        Ok(ours)
                    }
                    OpenBehavior::DropPeerImmediately => {
                        let (ours, theirs) = UnixStream::pair().unwrap();
                        drop(theirs);
                        Ok(ours)
                    }
                }
            }
        }

        let outcome = |opener: &OutcomeOpener, pair: &CancelPair| -> (bool, bool) {
            let err = open_watched_pair_outcome(opener, "t", pair)
                .err()
                .expect("expected OpenError");
            (err.open_raw_failed, err.abort_ticket)
        };

        // 1. Pre-cancelled external & internal -> (false, true) without dialing.
        for is_external in [true, false] {
            let pair = CancelPair::from_external(&Cancel::default());
            if is_external {
                pair.external.cancel();
            } else {
                pair.internal.cancel();
            }
            let opener = OutcomeOpener {
                behavior: OpenBehavior::Fail,
                calls: AtomicUsize::new(0),
                threads: std::sync::Mutex::new(Vec::new()),
            };
            assert_eq!(outcome(&opener, &pair), (false, true));
            assert_eq!(opener.calls.load(Ordering::SeqCst), 0);
        }

        // 2. open_raw Err (uncancelled, external, internal) -> (true, false).
        {
            let pair = CancelPair::from_external(&Cancel::default());
            let opener = OutcomeOpener {
                behavior: OpenBehavior::Fail,
                calls: AtomicUsize::new(0),
                threads: std::sync::Mutex::new(Vec::new()),
            };
            assert_eq!(outcome(&opener, &pair), (true, false));
        }
        for is_external in [true, false] {
            struct CancelAndFail(Cancel);
            impl StreamOpener for CancelAndFail {
                fn open_raw(&self, _timeout: Duration) -> Result<UnixStream, ClientError> {
                    self.0.cancel();
                    Err(ClientError::Connect("dial failed".into()))
                }
            }
            let pair = CancelPair::from_external(&Cancel::default());
            let trigger = if is_external {
                pair.external.clone()
            } else {
                pair.internal.clone()
            };
            let err = open_watched_pair_outcome(&CancelAndFail(trigger), "t", &pair)
                .err()
                .expect("expected OpenError");
            assert_eq!((err.open_raw_failed, err.abort_ticket), (true, false));
        }

        // 3. Cancelled during open_raw (before StreamOpenSent): external & internal -> (false, true).
        for is_external in [true, false] {
            let pair = CancelPair::from_external(&Cancel::default());
            let trigger = if is_external {
                pair.external.clone()
            } else {
                pair.internal.clone()
            };
            let opener = OutcomeOpener {
                behavior: OpenBehavior::CancelThenOk(trigger),
                calls: AtomicUsize::new(0),
                threads: std::sync::Mutex::new(Vec::new()),
            };
            assert_eq!(outcome(&opener, &pair), (false, true));
        }

        // 4. Cancelled during Hello (before StreamOpenSent): external & internal -> (false, true).
        for is_external in [true, false] {
            let pair = CancelPair::from_external(&Cancel::default());
            let trigger = if is_external {
                pair.external.clone()
            } else {
                pair.internal.clone()
            };
            let opener = OutcomeOpener {
                behavior: OpenBehavior::CancelDuringHello(trigger),
                calls: AtomicUsize::new(0),
                threads: std::sync::Mutex::new(Vec::new()),
            };
            assert_eq!(outcome(&opener, &pair), (false, true));
            for jh in opener.threads.lock().unwrap().drain(..) {
                jh.join().unwrap();
            }
        }

        // 5. Cancelled during stream::open_on after StreamOpenSent:
        // external -> (false, false), internal -> (false, true).
        for is_external in [true, false] {
            let pair = CancelPair::from_external(&Cancel::default());
            let trigger = if is_external {
                pair.external.clone()
            } else {
                pair.internal.clone()
            };
            let opener = OutcomeOpener {
                behavior: OpenBehavior::CancelDuringStreamOpen(trigger),
                calls: AtomicUsize::new(0),
                threads: std::sync::Mutex::new(Vec::new()),
            };
            assert_eq!(outcome(&opener, &pair), (false, !is_external));
            for jh in opener.threads.lock().unwrap().drain(..) {
                jh.join().unwrap();
            }
        }

        // 6. stream::open_on Err uncancelled -> (false, true).
        let pair = CancelPair::from_external(&Cancel::default());
        let opener = OutcomeOpener {
            behavior: OpenBehavior::DropPeerImmediately,
            calls: AtomicUsize::new(0),
            threads: std::sync::Mutex::new(Vec::new()),
        };
        assert_eq!(outcome(&opener, &pair), (false, true));
    }

    #[test]
    fn upload_on_external_cancel_after_open_raw_and_during_hello_abort_reserved_tickets() {
        use std::sync::atomic::AtomicUsize;

        #[derive(Clone, Copy)]
        enum CancelStage {
            AfterOpenRaw,
            DuringHello,
        }

        struct AfterOpenRawOpener {
            sock: PathBuf,
            expected_workers: usize,
            cancel: Cancel,
            calls: AtomicUsize,
            arrived: (std::sync::Mutex<usize>, std::sync::Condvar),
            peers: std::sync::Mutex<Vec<UnixStream>>,
        }

        impl StreamOpener for AfterOpenRawOpener {
            fn open_raw(&self, timeout: Duration) -> Result<UnixStream, ClientError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n >= self.expected_workers {
                    // `abort_ticket` redial goes directly to the mock daemon socket.
                    return UnixSocketOpener(self.sock.clone()).open_raw(timeout);
                }
                let (ours, theirs) = UnixStream::pair().unwrap();
                self.peers.lock().unwrap().push(theirs);
                let (lock, cvar) = &self.arrived;
                let mut guard = lock.lock().unwrap();
                *guard += 1;
                if *guard >= self.expected_workers {
                    self.cancel.cancel();
                    cvar.notify_all();
                } else {
                    while !self.cancel.is_cancelled() {
                        guard = cvar.wait(guard).unwrap();
                    }
                }
                Ok(ours)
            }
        }

        struct HelloStageOpener {
            sock: PathBuf,
            expected_workers: usize,
            cancel: Cancel,
            calls: AtomicUsize,
            arrived: Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>,
            threads: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
        }

        impl StreamOpener for HelloStageOpener {
            fn open_raw(&self, timeout: Duration) -> Result<UnixStream, ClientError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n >= self.expected_workers {
                    return UnixSocketOpener(self.sock.clone()).open_raw(timeout);
                }
                let (ours, theirs) = UnixStream::pair().unwrap();
                let cancel = self.cancel.clone();
                let expected = self.expected_workers;
                let arrived = Arc::clone(&self.arrived);
                let jh = std::thread::spawn(move || {
                    let mut r = std::io::BufReader::new(theirs);
                    let Ok(Some(_hello_frame)) = codec::read_frame(&mut r) else {
                        return;
                    };
                    let (lock, cvar) = &*arrived;
                    let mut guard = lock.lock().unwrap();
                    *guard += 1;
                    if *guard >= expected {
                        cancel.cancel();
                        cvar.notify_all();
                    } else {
                        while !cancel.is_cancelled() {
                            guard = cvar.wait(guard).unwrap();
                        }
                    }
                    let mut buf = [0u8; 1];
                    loop {
                        match r.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                });
                self.threads.lock().unwrap().push(jh);
                Ok(ours)
            }
        }

        for (stage_name, stage) in [
            ("after-open-raw", CancelStage::AfterOpenRaw),
            ("during-hello", CancelStage::DuringHello),
        ] {
            for (label, count) in [("single", 1usize), ("multi", 3usize)] {
                let dir = temp_dir(&format!("pre-open-{stage_name}-{label}"));
                let reserved = Arc::new(std::sync::Mutex::new(Vec::new()));
                let reserved_s = Arc::clone(&reserved);
                let aborted = Arc::new(std::sync::Mutex::new(Vec::new()));
                let aborted_s = Arc::clone(&aborted);
                let (aborted_tx, aborted_rx) = std::sync::mpsc::channel();
                let aborted_tx = std::sync::Mutex::new(aborted_tx);

                let (sock, stop, srv) = start_mock_transfer_server(
                    &dir,
                    move |name, _, _| {
                        let ticket = format!("ticket-{name}");
                        reserved_s.lock().unwrap().push(ticket.clone());
                        Ok(ticket)
                    },
                    move |ticket, r, w| {
                        while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                            if matches!(frame, StreamFrame::Close(StreamClose::Aborted)) {
                                aborted_s.lock().unwrap().push(ticket.clone());
                                let _ = aborted_tx.lock().unwrap().send(ticket);
                                let _ = thurm_proto::stream::write_frame(
                                    w,
                                    &StreamFrame::Close(StreamClose::Internal("aborted".into())),
                                );
                                break;
                            }
                        }
                    },
                );

                let stream = thurm_client::connect_daemon(&sock).unwrap();
                let client = Client::from_stream(stream, "test", true, &[], |_| {}, || {}).unwrap();
                let cancel = Cancel::default();
                let files: Vec<Upload> = (0..count)
                    .map(|i| Upload::Data {
                        name: format!("f{i}.bin"),
                        data: vec![i as u8; 64],
                    })
                    .collect();

                let res = match stage {
                    CancelStage::AfterOpenRaw => {
                        let opener = AfterOpenRawOpener {
                            sock: sock.clone(),
                            expected_workers: count,
                            cancel: cancel.clone(),
                            calls: AtomicUsize::new(0),
                            arrived: (std::sync::Mutex::new(0), std::sync::Condvar::new()),
                            peers: std::sync::Mutex::new(Vec::new()),
                        };
                        upload_on(&client, &opener, 1, &files, &cancel, |_| {})
                    }
                    CancelStage::DuringHello => {
                        let opener = HelloStageOpener {
                            sock: sock.clone(),
                            expected_workers: count,
                            cancel: cancel.clone(),
                            calls: AtomicUsize::new(0),
                            arrived: Arc::new((
                                std::sync::Mutex::new(0),
                                std::sync::Condvar::new(),
                            )),
                            threads: std::sync::Mutex::new(Vec::new()),
                        };
                        let r = upload_on(&client, &opener, 1, &files, &cancel, |_| {});
                        for jh in opener.threads.lock().unwrap().drain(..) {
                            jh.join().unwrap();
                        }
                        r
                    }
                };

                assert!(
                    matches!(res, Err(TransferError::Cancelled)),
                    "{stage_name}/{label}: expected Cancelled, got {res:?}"
                );

                let mut expected = reserved.lock().unwrap().clone();
                assert_eq!(
                    expected.len(),
                    count,
                    "{stage_name}/{label}: expected {count} reserved tickets"
                );
                for _ in 0..count {
                    aborted_rx
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap_or_else(|e| {
                            panic!(
                                "{stage_name}/{label}: timed out waiting for Close(Aborted): {e}"
                            )
                        });
                }

                drop(client);
                stop.store(true, Ordering::Release);
                srv.join().unwrap();

                let mut got_aborted = aborted.lock().unwrap().clone();
                expected.sort();
                got_aborted.sort();
                assert_eq!(
                    got_aborted, expected,
                    "{stage_name}/{label}: every reserved ticket must be aborted"
                );
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn abort_ticket_uses_open_timeout_for_dial_and_writes_aborted() {
        use std::os::unix::net::UnixListener;

        struct TimeoutCapturingOpener {
            sock: std::path::PathBuf,
            seen_timeout: std::sync::Mutex<Option<Duration>>,
        }
        impl StreamOpener for TimeoutCapturingOpener {
            fn open_raw(
                &self,
                timeout: Duration,
            ) -> Result<UnixStream, thurm_client::ClientError> {
                *self.seen_timeout.lock().unwrap() = Some(timeout);
                UnixStream::connect(&self.sock).map_err(thurm_client::ClientError::Io)
            }
        }

        let dir = temp_dir("abort-open-to");
        let sock = dir.join("daemon.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let srv = std::thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            let mut r = std::io::BufReader::new(conn.try_clone().unwrap());
            let mut w = conn;
            let hello_frame = codec::read_frame(&mut r).unwrap().unwrap();
            let hello: Envelope = codec::decode(&hello_frame).unwrap();
            codec::write_message(
                &mut w,
                &ServerMessage::Response {
                    id: hello.id,
                    result: Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "fixture".into(),
                        capabilities: vec![
                            CAP_ACTIVE_SIZE.into(),
                            CAP_STREAMS.into(),
                            CAP_TRANSFER.into(),
                        ],
                    }),
                },
            )
            .unwrap();
            let open_frame = codec::read_frame(&mut r).unwrap().unwrap();
            let open_env: Envelope = codec::decode(&open_frame).unwrap();
            let ticket = match open_env.request {
                Request::StreamOpen { ticket } => ticket,
                other => panic!("expected StreamOpen, got {other:?}"),
            };
            codec::write_message(
                &mut w,
                &ServerMessage::Response {
                    id: open_env.id,
                    result: Ok(Response::Ok),
                },
            )
            .unwrap();
            let close_frame = thurm_proto::stream::read_frame(&mut r).unwrap().unwrap();
            let _ = closed_tx.send((ticket, close_frame));
        });

        let opener = TimeoutCapturingOpener {
            sock,
            seen_timeout: std::sync::Mutex::new(None),
        };
        abort_ticket(&opener, "t-slow-dial");
        assert_eq!(
            *opener.seen_timeout.lock().unwrap(),
            Some(stream::OPEN_TIMEOUT)
        );
        let (ticket, close_frame) = closed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected Close(Aborted)");
        assert_eq!(ticket, "t-slow-dial");
        assert!(matches!(
            close_frame,
            thurm_proto::stream::StreamFrame::Close(StreamClose::Aborted)
        ));
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn temp_dir_keeps_socket_paths_under_sun_len_for_long_labels() {
        use std::os::unix::net::UnixListener;

        let dir = temp_dir("pre-open-after-open-raw-and-during-hello-multi-file-very-long-label");
        let sock = dir.join("daemon.sock");
        let listener = UnixListener::bind(&sock).expect("socket path must stay under SUN_LEN");
        drop(listener);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn older_daemon_without_transfer_cwd_falls_back_for_files_and_refuses_folders() {
        let dir = temp_dir("older-daemon-fallback");
        let seen_begins = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = seen_begins.clone();
        // `start_mock_transfer_server` advertises `CAP_TRANSFER` only (no `CAP_TRANSFER_CWD`).
        let (sock, stop, srv) = start_mock_transfer_server(
            &dir,
            move |name, _size, _batch| {
                seen_clone.lock().unwrap().push(name.to_owned());
                Ok(format!("t-{name}"))
            },
            |_ticket, r, w| {
                while let Ok(Some(frame)) = thurm_proto::stream::read_frame(r) {
                    if matches!(frame, thurm_proto::stream::StreamFrame::End) {
                        break;
                    }
                }
                let _ = thurm_proto::stream::write_frame(
                    w,
                    &thurm_proto::stream::StreamFrame::Close(StreamClose::Ok),
                );
            },
        );
        let stream = thurm_client::connect_daemon(&sock).unwrap();
        let client = Client::from_stream(stream, "test-older", true, &[], |_| {}, || {}).unwrap();

        let file_path = dir.join("note.txt");
        std::fs::write(&file_path, b"hello").unwrap();
        let sub_dir = dir.join("my-folder");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(sub_dir.join("a.txt"), b"a").unwrap();

        let opts = UploadOptions {
            destination: UploadDestination::PaneCwd,
            allow_folders: true,
        };
        let host = Host {
            client: &client,
            socket: &sock,
        };

        // 1. Folder upload against older daemon fails cleanly with TransferError::Folder before any RPC.
        let err = upload_with_options(
            host,
            1,
            &[Upload::Path(sub_dir)],
            opts,
            &Cancel::default(),
            |_| {},
        )
        .unwrap_err();
        assert!(
            matches!(err, TransferError::Folder(ref n) if n == "my-folder"),
            "{err}"
        );
        assert!(seen_begins.lock().unwrap().is_empty());

        // 2. Regular file upload against older daemon falls back gracefully to legacy Drops.
        upload_with_options(
            host,
            1,
            &[Upload::Path(file_path)],
            opts,
            &Cancel::default(),
            |_| {},
        )
        .unwrap();
        assert_eq!(seen_begins.lock().unwrap().as_slice(), ["note.txt"]);

        drop(client);
        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cwd_upload_cancelled_during_walk_sends_nothing() {
        let dir = temp_dir("walk-cancel");
        let sub = dir.join("folder");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.txt"), b"first").unwrap();
        std::fs::write(sub.join("b.txt"), b"second").unwrap();

        let seen_begins = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = seen_begins.clone();
        let (sock, stop, srv) = start_mock_transfer_server_with_caps(
            &dir,
            &[thurm_proto::CAP_TRANSFER_CWD],
            move |name, _size, _batch| {
                seen_clone.lock().unwrap().push(name.to_owned());
                Ok(format!("t-{name}"))
            },
            |_ticket, _r, _w| {},
        );
        let stream = thurm_client::connect_daemon(&sock).unwrap();
        let client = Client::from_stream(stream, "test-walk-cancel", true, &[], |_| {}, || {})
            .unwrap();
        let host = Host {
            client: &client,
            socket: &sock,
        };

        let cancel = Arc::new(Cancel::default());
        let cancel_in_hook = Arc::clone(&cancel);
        let processed = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let processed_in_hook = Arc::clone(&processed);
        struct ResetHook;
        impl Drop for ResetHook {
            fn drop(&mut self) {
                TEST_WALK_AFTER_CHILD.with(|c| *c.borrow_mut() = None);
            }
        }
        let _reset = ResetHook;
        TEST_WALK_AFTER_CHILD.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |rel_path: &str| {
                processed_in_hook.lock().unwrap().push(rel_path.to_owned());
                cancel_in_hook.cancel();
            }));
        });

        let err = upload_with_options(
            host,
            1,
            &[Upload::Path(sub)],
            UploadOptions {
                destination: UploadDestination::PaneCwd,
                allow_folders: true,
            },
            &cancel,
            |_| {},
        )
        .unwrap_err();

        assert!(matches!(err, TransferError::Cancelled), "{err:?}");
        assert_eq!(
            processed.lock().unwrap().as_slice(),
            ["folder/a.txt"],
            "cancellation must trigger deterministically after processing the first child inside walk_dir"
        );
        assert!(
            seen_begins.lock().unwrap().is_empty(),
            "no UploadBegin/UploadBeginCwd RPC may be sent after mid-walk cancellation"
        );

        drop(client);
        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
