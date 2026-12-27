//! Signed iOS builds this daemon keeps, and the loopback pages a phone installs them from
//! ([`thurm_proto::CAP_IOS_BUILDS`]).
//!
//! A phone opens the page through a Thurm port forward. Its Install button hands iOS a manifest
//! from `[ios] manifest_url`, which points iOS back at the phone's own end of the forward for the
//! IPA. The page takes the port from its own address, because the phone's end may use another one.
//!
//! Any local user or web page can reach a loopback port, so every path carries a random token and
//! every request must name a loopback `Host` (a rebound DNS name does not).

use std::collections::HashMap;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use thurm_config::IosConfig;
use thurm_proto::{IosApp, IosBuild, IosBuildList};

/// The largest IPA kept.
const MAX_IPA_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// The most apps kept; the oldest build goes first.
const MAX_APPS: usize = 16;
/// The most bytes kept over all apps; the oldest build goes first.
const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_NAME_CHARS: usize = 64;
const MAX_NOTE_CHARS: usize = 500;
const MAX_CONNECTIONS: usize = 16;
const MAX_HEAD_BYTES: usize = 16 * 1024;
const HEAD_DEADLINE: Duration = Duration::from_secs(10);
/// A slow phone link can hold one write for a long time.
const WRITE_TIMEOUT: Duration = Duration::from_secs(120);
const CHUNK: usize = 64 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Stored {
    token: String,
    app: IosApp,
    size: u64,
    published_ms: u64,
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct Index {
    /// The token of the page that lists every build.
    list_token: String,
    /// The port the links were made with.
    #[serde(default)]
    port: Option<LinkPort>,
    /// Oldest first.
    builds: Vec<Stored>,
}

/// The configured port, and the one that was free then. Links keep working across a restart only
/// on the same port.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
struct LinkPort {
    wanted: u16,
    bound: u16,
}

/// What the phone has been sent of a build's IPA since the last request for its first byte.
#[derive(Clone, Copy, Default)]
struct Sent {
    /// Counts those first requests, so a page can tell a new download from one before it.
    transfer: u64,
    /// The bytes sent without a gap from the start.
    bytes: u64,
}

struct Shared {
    dir: PathBuf,
    index: Mutex<Index>,
    sent: Mutex<HashMap<String, Sent>>,
    /// The valid `[ios] manifest_url`, or why there is none. Nothing is served without it.
    manifest_url: Mutex<Result<String, String>>,
    connections: Mutex<Connections>,
}

/// The open connections, by number, to close them from outside their threads.
#[derive(Default)]
struct Connections {
    next: u64,
    open: HashMap<u64, TcpStream>,
}

/// The running HTTP server. When this is dropped it stops, and its connections close.
struct Server {
    shared: Arc<Shared>,
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Wakes `accept`. If even that fails, the thread ends with the next connection.
        let woken = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).is_ok();
        if let Some(thread) = self.thread.take().filter(|_| woken) {
            let _ = thread.join();
        }
        // Also ends a write that waits for a slow phone. No connection joins them any more.
        for stream in self.shared.connections.lock().open.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

pub struct IosBuilds {
    shared: Arc<Shared>,
    /// Held while the index changes. Taken before `server`, and that before `index`.
    changing: Mutex<()>,
    wanted_port: Mutex<u16>,
    server: Mutex<Option<Server>>,
    store: Mutex<Store>,
}

/// Whether this daemon has the builds on disk to itself.
enum Store {
    /// The lock on the folder, held as long as the daemon runs.
    Owned { _lock: File },
    /// Nothing was ever published, as far as this daemon knows.
    Unused,
    /// Why the builds are left as they are. The next request tries again.
    Unusable(String),
}

impl IosBuilds {
    /// Reads the builds kept under `state_dir`, and serves them if installs are on.
    pub fn open(state_dir: &Path, cfg: &IosConfig) -> IosBuilds {
        let builds = IosBuilds {
            shared: Arc::new(Shared {
                dir: state_dir.join("ios-builds"),
                index: Mutex::default(),
                sent: Mutex::default(),
                manifest_url: Mutex::new(manifest_url(cfg)),
                connections: Mutex::default(),
            }),
            changing: Mutex::new(()),
            wanted_port: Mutex::new(cfg.port),
            server: Mutex::new(None),
            store: Mutex::new(Store::Unused),
        };
        if builds.shared.dir.symlink_metadata().is_ok()
            && let Err(e) = builds.own()
        {
            log::warn!("{e}");
        }
        builds
    }

    /// Locks and reads the store unless that is done, and serves what it holds. Two daemons with
    /// one state folder would otherwise delete each other's builds. Callers hold `changing`, or
    /// have the only reference.
    fn own(&self) -> Result<(), String> {
        if matches!(*self.store.lock(), Store::Owned { .. }) {
            return Ok(());
        }
        let (store, result) = match self.shared.load() {
            Ok((lock, index)) => {
                *self.shared.index.lock() = index;
                self.shared.remove_strays(true);
                (Store::Owned { _lock: lock }, Ok(()))
            }
            Err(e) => (Store::Unusable(e.clone()), Err(e)),
        };
        *self.store.lock() = store;
        self.serve_if_wanted();
        result
    }

    /// Takes a changed `[ios]` section.
    pub fn configure(&self, cfg: &IosConfig) {
        let _changing = self.changing.lock();
        *self.shared.manifest_url.lock() = manifest_url(cfg);
        let moved = std::mem::replace(&mut *self.wanted_port.lock(), cfg.port) != cfg.port;
        if moved || self.shared.manifest_url.lock().is_err() {
            let server = self.server.lock().take();
            drop(server);
        }
        self.serve_if_wanted();
    }

    fn serve_if_wanted(&self) {
        let wanted =
            self.shared.manifest_url.lock().is_ok() && !self.shared.index.lock().builds.is_empty();
        if wanted && let Err(e) = self.serve() {
            log::warn!("ios builds: {e}");
        }
    }

    /// Keeps a copy of `ipa` as the latest build of `app`.
    pub fn publish(&self, ipa: &Path, app: IosApp) -> Result<IosBuildList, String> {
        {
            let _changing = self.changing.lock();
            self.installs_on()?;
            make_private_dir(&self.shared.dir)
                .map_err(|e| format!("cannot create {}: {e}", self.shared.dir.display()))?;
            self.own()?;
        }
        let app = clean_app(app)?;
        let token = random_token()?;
        let partial = self.shared.dir.join(format!("{token}.partial"));
        let size = copy_ipa(ipa, &partial)?;

        let _changing = self.changing.lock();
        let result = (|| {
            // They may have been turned off during the copy.
            self.installs_on()?;
            std::fs::rename(&partial, self.shared.ipa(&token))
                .map_err(|e| format!("cannot keep the build: {e}"))?;
            self.serve()?;
            self.change(|index| {
                index.builds.retain(|b| b.app.bundle_id != app.bundle_id);
                index.builds.push(Stored {
                    token: token.clone(),
                    app,
                    size,
                    published_ms: now_ms(),
                });
                while index.builds.len() > 1
                    && (index.builds.len() > MAX_APPS
                        || index.builds.iter().map(|b| b.size).sum::<u64>() > MAX_TOTAL_BYTES)
                {
                    index.builds.remove(0);
                }
            })
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        // Whatever the index does not name goes: the replaced build, or this one if that failed.
        self.shared.remove_strays(false);
        result?;
        Ok(self.listed())
    }

    pub fn remove(&self, bundle_id: &str) -> Result<IosBuildList, String> {
        let _changing = self.changing.lock();
        if !matches!(*self.store.lock(), Store::Unused) {
            self.own()?;
        }
        let kept = |b: &Stored| b.app.bundle_id == bundle_id;
        if !self.shared.index.lock().builds.iter().any(kept) {
            return Err(format!("no build of {bundle_id} is kept"));
        }
        self.change(|index| index.builds.retain(|b| !kept(b)))?;
        self.shared.remove_strays(false);
        Ok(self.listed())
    }

    fn installs_on(&self) -> Result<(), String> {
        self.shared.manifest_url.lock().clone().map(|_| ())
    }

    pub fn list(&self) -> IosBuildList {
        let _changing = self.changing.lock();
        if matches!(*self.store.lock(), Store::Unusable(_)) {
            // It says so in the list if that still fails.
            let _ = self.own();
        }
        self.listed()
    }

    fn listed(&self) -> IosBuildList {
        let problem = match &*self.store.lock() {
            Store::Unusable(why) => Some(why.clone()),
            _ => self.installs_on().err(),
        };
        let port = self.server.lock().as_ref().map(|s| s.port);
        let index = self.shared.index.lock();
        let link = |path: String| port.map(|port| format!("http://localhost:{port}/{path}/"));
        IosBuildList {
            problem,
            url: link(format!("l/{}", index.list_token)).filter(|_| !index.builds.is_empty()),
            builds: index
                .builds
                .iter()
                .rev()
                .map(|b| IosBuild {
                    app: b.app.clone(),
                    size: b.size,
                    published_ms: b.published_ms,
                    url: link(format!("b/{}", b.token)),
                })
                .collect(),
        }
    }

    /// Applies `edit` to the index, on disk first: memory never names a build a restart forgets.
    /// Callers hold `changing`.
    fn change(&self, edit: impl FnOnce(&mut Index)) -> Result<(), String> {
        let mut next = self.shared.index.lock().clone();
        if !is_token(&next.list_token) {
            next.list_token = random_token()?;
        }
        edit(&mut next);
        let data = serde_json::to_vec(&next).map_err(|e| e.to_string())?;
        let path = self.shared.dir.join("index.json");
        if let Err(e) = crate::persist::write_atomic(&path, &data) {
            // It can fail after the new file is in place, and then that is the index.
            if std::fs::read(&path).ok().as_deref() != Some(data.as_slice()) {
                return Err(format!("cannot save the list of builds: {e}"));
            }
            log::warn!("ios builds: {}: {e}", path.display());
        }
        self.shared
            .sent
            .lock()
            .retain(|t, _| next.builds.iter().any(|b| b.token == *t));
        *self.shared.index.lock() = next;
        Ok(())
    }

    /// Starts the server unless it runs, on the port of the links made before if it can. Callers
    /// hold `changing`, or have the only reference.
    fn serve(&self) -> Result<(), String> {
        let mut server = self.server.lock();
        if server.is_some() {
            return Ok(());
        }
        let wanted = *self.wanted_port.lock();
        let before = self.shared.index.lock().port;
        let listener = before
            .filter(|p| p.wanted == wanted)
            .map(|p| p.bound)
            .into_iter()
            .chain([wanted, 0])
            .find_map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok())
            .ok_or("cannot listen for install pages: no free port")?;
        let bound = listener.local_addr().map_err(|e| e.to_string())?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new()
            .name("ios-builds".into())
            .spawn({
                let (shared, stop) = (Arc::clone(&self.shared), Arc::clone(&stop));
                move || accept(&listener, &shared, &stop)
            })
            .map_err(|e| format!("cannot start the install page server: {e}"))?;
        *server = Some(Server {
            port: bound,
            shared: Arc::clone(&self.shared),
            stop,
            thread: Some(thread),
        });
        let port = Some(LinkPort { wanted, bound });
        if before != port
            && let Err(e) = self.change(|index| index.port = port)
        {
            log::warn!("ios builds: {e}");
        }
        Ok(())
    }
}

impl Shared {
    /// Takes the lock on the folder and reads the index.
    fn load(&self) -> Result<(File, Index), String> {
        let dir = &self.dir;
        // Strays are deleted here, so it must be the folder itself and not a link to another.
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(format!("{} is not a folder; move it away", dir.display()));
        }
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(dir.join("lock"))
            .map_err(|e| format!("cannot lock {}: {e}", dir.display()))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(match std::io::Error::last_os_error() {
                e if e.kind() == ErrorKind::WouldBlock => {
                    format!(
                        "another Thurm daemon uses the iOS builds in {}",
                        dir.display()
                    )
                }
                e => format!("cannot lock {}: {e}", dir.display()),
            });
        }
        let path = dir.join("index.json");
        let unreadable = |e: String| {
            format!(
                "cannot read the list of kept iOS builds ({e}); repair or delete {}",
                path.display()
            )
        };
        let mut index = match std::fs::read(&path) {
            Ok(data) => {
                serde_json::from_slice::<Index>(&data).map_err(|e| unreadable(e.to_string()))?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Index::default(),
            Err(e) => return Err(unreadable(e.to_string())),
        };
        // A token becomes a file name. A file can be missing after a power loss.
        index.builds.retain(|b| {
            is_token(&b.token)
                && std::fs::metadata(self.ipa(&b.token))
                    .is_ok_and(|m| m.is_file() && m.len() == b.size)
        });
        Ok((lock, index))
    }

    fn ipa(&self, token: &str) -> PathBuf {
        self.dir.join(format!("{token}.ipa"))
    }

    fn build(&self, token: &str) -> Option<Stored> {
        let index = self.index.lock();
        index.builds.iter().find(|b| b.token == token).cloned()
    }

    /// Deletes the IPAs the index does not name, and at the start of the daemon also `partial`
    /// copies. A phone still downloading one keeps its open file.
    fn remove_strays(&self, partial: bool) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // Only names this store makes.
            let Some(token) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|t| is_token(t))
            else {
                continue;
            };
            let stray = match path.extension().and_then(|e| e.to_str()) {
                Some("ipa") => self.build(token).is_none(),
                Some("partial") => partial,
                _ => false,
            };
            if stray {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("cannot read random bytes: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn is_token(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists && dir.symlink_metadata()?.is_dir() => {
            Ok(())
        }
        other => other,
    }
}

/// Copies the IPA into the store and returns its size.
fn copy_ipa(from: &Path, to: &Path) -> Result<u64, String> {
    if !from.is_absolute() {
        return Err("the path of the IPA must be absolute".into());
    }
    let shown = from.display();
    let mut source = OpenOptions::new()
        .read(true)
        // Nonblocking, so a FIFO cannot hold the request.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(from)
        .map_err(|e| format!("cannot open {shown}: {e}"))?;
    let meta = source
        .metadata()
        .map_err(|e| format!("cannot read {shown}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{shown} is not a file"));
    }
    if meta.len() > MAX_IPA_BYTES {
        return Err(format!("{shown} is larger than 2 GB"));
    }
    let mut magic = [0u8; 4];
    if source.read_exact(&mut magic).is_err() || magic != *b"PK\x03\x04" {
        return Err(format!("{shown} is not an IPA"));
    }
    let copied = (|| {
        source.seek(SeekFrom::Start(0))?;
        let mut target = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(to)?;
        // The file may have grown since, and half of it is no IPA.
        let copied = std::io::copy(&mut (&mut source).take(MAX_IPA_BYTES + 1), &mut target)?;
        if copied > MAX_IPA_BYTES {
            return Err(std::io::Error::other("it is larger than 2 GB"));
        }
        target.sync_all()?;
        Ok::<u64, std::io::Error>(copied)
    })();
    copied.map_err(|e| {
        let _ = std::fs::remove_file(to);
        format!("cannot keep a copy of {shown}: {e}")
    })
}

fn manifest_url(cfg: &IosConfig) -> Result<String, String> {
    if cfg.manifest_url.trim().is_empty() {
        return Err(
            "installing iOS builds is off: set manifest_url under [ios] in config.toml \
                    to an https:// address for the install manifest"
                .into(),
        );
    }
    thurm_config::validate_ios_manifest_url(&cfg.manifest_url)
        .map_err(|e| format!("[ios] in config.toml: {e}"))
}

/// Checks the bundle ID, and cuts the texts to one bounded line.
fn clean_app(app: IosApp) -> Result<IosApp, String> {
    let labels: Vec<&str> = app.bundle_id.split('.').collect();
    let valid = (2..=9).contains(&labels.len())
        && labels.iter().all(|l| {
            (1..=63).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    if !valid {
        return Err(format!("{:?} is not a bundle ID", app.bundle_id));
    }
    let line = |s: &str, max: usize| -> String {
        let one: String = s
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(max)
            .collect();
        one.trim().to_owned()
    };
    let some = |s: Option<String>, max| s.map(|s| line(&s, max)).filter(|s| !s.is_empty());
    let name = line(&app.name, MAX_NAME_CHARS);
    Ok(IosApp {
        name: if name.is_empty() {
            line(&app.bundle_id, MAX_NAME_CHARS)
        } else {
            name
        },
        version: line(&app.version, MAX_NAME_CHARS),
        build: line(&app.build, MAX_NAME_CHARS),
        note: some(app.note, MAX_NOTE_CHARS),
        source: some(app.source, 200),
        bundle_id: app.bundle_id,
    })
}

/// The version for the manifest, where only numbers and dots are sure to be taken.
fn manifest_version(version: &str) -> &str {
    let parts: Vec<&str> = version.split('.').collect();
    let plain = parts.len() <= 4
        && parts
            .iter()
            .all(|p| (1..=9).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()));
    if plain { version } else { "1.0" }
}

// The HTTP server.

/// A connection's place among the open ones, until its thread ends.
struct Connection {
    shared: Arc<Shared>,
    id: u64,
}

impl Connection {
    /// `None` when there are too many, or the server has stopped: under this lock it either finds
    /// the connection here to close it, or has already said so.
    fn admit(shared: &Arc<Shared>, stream: &TcpStream, stop: &AtomicBool) -> Option<Connection> {
        let mut connections = shared.connections.lock();
        if stop.load(Ordering::Acquire) || connections.open.len() >= MAX_CONNECTIONS {
            return None;
        }
        let stream = stream.try_clone().ok()?;
        let id = connections.next;
        connections.next += 1;
        connections.open.insert(id, stream);
        Some(Connection {
            shared: Arc::clone(shared),
            id,
        })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.shared.connections.lock().open.remove(&self.id);
    }
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>, stop: &AtomicBool) {
    loop {
        let accepted = listener.accept();
        if stop.load(Ordering::Acquire) {
            return;
        }
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                // Out of file descriptors, most likely: that passes.
                log::debug!("ios builds: accept: {e}");
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        let Some(connection) = Connection::admit(shared, &stream, stop) else {
            continue;
        };
        let spawned = std::thread::Builder::new()
            .name("ios-builds-http".into())
            .spawn(move || {
                let mut stream = stream;
                if let Err(e) = handle(&mut stream, &connection.shared) {
                    log::debug!("ios builds: {e}");
                }
            });
        if let Err(e) = spawned {
            log::warn!("ios builds: cannot start a thread: {e}");
        }
    }
}

#[derive(Debug, PartialEq)]
struct Head {
    method: String,
    path: String,
    host: Option<String>,
    range: Option<String>,
}

fn read_head(stream: &mut TcpStream) -> std::io::Result<Option<Head>> {
    let deadline = Instant::now() + HEAD_DEADLINE;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(end) = memchr::memmem::find(&buf, b"\r\n\r\n") {
            return Ok(parse_head(&buf[..end]));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if buf.len() > MAX_HEAD_BYTES || left.is_zero() {
            return Ok(None);
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn parse_head(head: &[u8]) -> Option<Head> {
    let mut lines = std::str::from_utf8(head).ok()?.split("\r\n");
    let mut request = lines.next()?.split(' ');
    let (method, target, version) = (request.next()?, request.next()?, request.next()?);
    if request.next().is_some() || !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return None;
    }
    let mut parsed = Head {
        method: method.to_owned(),
        path: target.split('?').next().unwrap_or(target).to_owned(),
        host: None,
        range: None,
    };
    for line in lines {
        let (name, value) = line.split_once(':')?;
        let slot = if name.eq_ignore_ascii_case("host") {
            &mut parsed.host
        } else if name.eq_ignore_ascii_case("range") {
            &mut parsed.range
        } else {
            continue;
        };
        // Two of them could mean one thing to a proxy and another here.
        if slot.replace(value.trim().to_owned()).is_some() {
            return None;
        }
    }
    Some(parsed)
}

fn is_loopback_host(host: &str) -> bool {
    let port_ok = |p: &str| p.parse::<u16>().is_ok_and(|p| p > 0);
    if let Some(rest) = host.strip_prefix('[') {
        let Some((ip, port)) = rest.split_once(']') else {
            return false;
        };
        return ip.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback())
            && (port.is_empty() || port.strip_prefix(':').is_some_and(port_ok));
    }
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    port.is_none_or(port_ok)
        && (name.eq_ignore_ascii_case("localhost")
            || name.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback()))
}

/// What a request asks for. Only these paths exist, and no part of one becomes a file name
/// before it is known to be a token.
#[derive(Debug, PartialEq)]
enum Route<'a> {
    List(&'a str),
    Page(&'a str),
    Ipa(&'a str),
    State(&'a str),
}

fn route(path: &str) -> Option<Route<'_>> {
    let mut parts = path.strip_prefix('/')?.split('/');
    let (kind, token, file) = (parts.next()?, parts.next()?, parts.next().unwrap_or(""));
    if parts.next().is_some() || !is_token(token) {
        return None;
    }
    match (kind, file) {
        ("l", "") => Some(Route::List(token)),
        ("b", "") => Some(Route::Page(token)),
        ("b", "app.ipa") => Some(Route::Ipa(token)),
        ("b", "state") => Some(Route::State(token)),
        _ => None,
    }
}

fn handle(stream: &mut TcpStream, shared: &Shared) -> std::io::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let Some(head) = read_head(stream)? else {
        return respond(stream, "400 Bad Request", TEXT, "", b"bad request\n", true);
    };
    let body = match head.method.as_str() {
        "GET" => true,
        "HEAD" => false,
        _ => {
            let allow = "Allow: GET, HEAD\r\n";
            return respond(stream, "405 Method Not Allowed", TEXT, allow, b"", true);
        }
    };
    if !head.host.as_deref().is_some_and(is_loopback_host) {
        return respond(stream, "403 Forbidden", TEXT, "", b"forbidden\n", body);
    }
    let Ok(manifest) = shared.manifest_url.lock().clone() else {
        return gone(stream, body);
    };
    match route(&head.path) {
        Some(Route::List(token)) if shared.index.lock().list_token == token => {
            let builds = shared.index.lock().builds.clone();
            send_page(stream, "200 OK", "Builds", &list_html(&builds), "", body)
        }
        Some(Route::Page(token)) => match shared.build(token) {
            Some(build) => {
                let html = build_html(&build, &manifest);
                send_page(stream, "200 OK", &build.app.name, &html, PAGE_JS, body)
            }
            None => gone(stream, body),
        },
        Some(Route::Ipa(token)) => match shared.build(token) {
            Some(build) => send_ipa(stream, shared, &build, head.range.as_deref(), body),
            None => gone(stream, body),
        },
        Some(Route::State(token)) => match shared.build(token) {
            Some(build) => {
                let sent = shared.sent.lock().get(token).copied().unwrap_or_default();
                let json = format!(
                    r#"{{"transfer":{},"sent":{},"size":{}}}"#,
                    sent.transfer, sent.bytes, build.size
                );
                respond(
                    stream,
                    "200 OK",
                    "application/json",
                    "",
                    json.as_bytes(),
                    body,
                )
            }
            None => gone(stream, body),
        },
        _ => gone(stream, body),
    }
}

const TEXT: &str = "text/plain; charset=utf-8";

fn respond(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    headers: &str,
    content: &[u8],
    body: bool,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{headers}\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        content.len()
    );
    stream.write_all(head.as_bytes())?;
    if body {
        stream.write_all(content)?;
    }
    Ok(())
}

fn gone(stream: &mut TcpStream, body: bool) -> std::io::Result<()> {
    let html = "<h1>Build not found</h1><p>A newer build replaced it, it was removed, or installs are off. \
                Ask for the new link, or run <code>thurm ios list</code> on the computer.</p>";
    send_page(stream, "404 Not Found", "Build not found", html, "", body)
}

/// The bytes a `Range` header asks for: `Ok(None)` for all of them, `Err` for none that exist.
fn parse_range(range: Option<&str>, size: u64) -> Result<Option<(u64, u64)>, ()> {
    // A server may ignore a range it does not understand, or several at once.
    let Some((from, to)) = range
        .and_then(|r| r.strip_prefix("bytes="))
        .filter(|r| !r.contains(','))
        .and_then(|r| r.split_once('-'))
    else {
        return Ok(None);
    };
    let last = size.saturating_sub(1);
    let (start, end) = match (from.parse::<u64>(), to.parse::<u64>()) {
        (Ok(start), Ok(end)) if start <= end => (start, end.min(last)),
        (Ok(start), _) if to.is_empty() => (start, last),
        (_, Ok(suffix)) if from.is_empty() && suffix > 0 => (size.saturating_sub(suffix), last),
        (_, Ok(0)) if from.is_empty() => return Err(()),
        _ => return Ok(None),
    };
    if start >= size {
        return Err(());
    }
    Ok(Some((start, end)))
}

fn send_ipa(
    stream: &mut TcpStream,
    shared: &Shared,
    build: &Stored,
    range: Option<&str>,
    body: bool,
) -> std::io::Result<()> {
    let Ok(mut file) = File::open(shared.ipa(&build.token)) else {
        return gone(stream, body);
    };
    let size = build.size;
    let Ok(range) = parse_range(range, size) else {
        let headers = format!("Content-Range: bytes */{size}\r\n");
        return respond(
            stream,
            "416 Range Not Satisfiable",
            TEXT,
            &headers,
            b"",
            body,
        );
    };
    let (start, length, status, content_range) = match range {
        Some((start, end)) => (
            start,
            end - start + 1,
            "206 Partial Content",
            format!("Content-Range: bytes {start}-{end}/{size}\r\n"),
        ),
        None => (0, size, "200 OK", String::new()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\n\
         Content-Length: {length}\r\n{content_range}Accept-Ranges: bytes\r\n\
         ETag: \"{}\"\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        build.token
    );
    stream.write_all(head.as_bytes())?;
    if !body {
        return Ok(());
    }
    file.seek(SeekFrom::Start(start))?;
    if start == 0 {
        let mut sent = shared.sent.lock();
        let entry = sent.entry(build.token.clone()).or_default();
        entry.transfer += 1;
        entry.bytes = 0;
    }
    let mut left = file.take(length);
    let mut at = start;
    let mut chunk = vec![0u8; CHUNK];
    loop {
        let n = left.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        stream.write_all(&chunk[..n])?;
        at += n as u64;
        let mut sent = shared.sent.lock();
        let entry = sent.entry(build.token.clone()).or_default();
        // A part from further on does not follow what was sent.
        if start <= entry.bytes {
            entry.bytes = entry.bytes.max(at);
        }
    }
}

// The pages.

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn size_text(bytes: u64) -> String {
    if bytes < 1_000_000 {
        format!("{} KB", bytes.div_ceil(1000))
    } else {
        format!("{:.1} MB", bytes as f64 / 1e6)
    }
}

fn version_text(app: &IosApp) -> String {
    match (app.version.is_empty(), app.build.is_empty()) {
        (_, true) => app.version.clone(),
        (true, false) => format!("({})", app.build),
        (false, false) => format!("{} ({})", app.version, app.build),
    }
}

fn list_html(builds: &[Stored]) -> String {
    let mut html = String::from("<h1>Builds</h1>");
    if builds.is_empty() {
        html.push_str("<p>No builds yet.</p>");
    }
    for b in builds.iter().rev() {
        html.push_str(&format!(
            r#"<a class="row" href="/b/{}/"><strong>{}</strong><span>{} · {}</span></a>"#,
            b.token,
            escape(&b.app.name),
            escape(&version_text(&b.app)),
            size_text(b.size),
        ));
    }
    html
}

fn build_html(build: &Stored, manifest_url: &str) -> String {
    let app = &build.app;
    let mut facts = String::new();
    let mut fact = |name: &str, value: &str| {
        facts.push_str(&format!("<dt>{name}</dt><dd>{}</dd>", escape(value)));
    };
    if let Some(note) = &app.note {
        fact("What changed", note);
    }
    if let Some(source) = &app.source {
        fact("Source", source);
    }
    fact("Size", &size_text(build.size));
    fact("Bundle ID", &app.bundle_id);
    let install = format!(
        r#"<a id="install" class="button" data-manifest="{}" data-bundle="{}" data-version="{}" data-title="{}" data-token="{}">Install</a><p id="status" role="status">Keep Thurm open until the download is done.</p>"#,
        escape(manifest_url),
        escape(&app.bundle_id),
        escape(manifest_version(&app.version)),
        escape(&app.name),
        build.token,
    );
    format!(
        "<h1>{}</h1><p>Version {}</p>{install}<dl>{facts}</dl>",
        escape(&app.name),
        escape(&version_text(app)),
    )
}

const PAGE_JS: &str = r#"
const button = document.getElementById("install");
const status = document.getElementById("status");
const d = button.dataset;
const query = Object.entries({
  bundle: d.bundle, version: d.version, title: d.title, port: location.port, token: d.token,
}).map(([k, v]) => k + "=" + encodeURIComponent(v)).join("&");
button.href = "itms-services://?action=download-manifest&url=" +
  encodeURIComponent(d.manifest + "?" + query);
const mb = bytes => (bytes / 1e6).toFixed(1) + " MB";
let timer, before, taps = 0;
const look = async () => {
  const tap = taps;
  try {
    const reply = await fetch("state", { cache: "no-store" });
    if (reply.status === 404) {
      clearInterval(timer);
      button.remove();
      status.textContent = "This build was replaced or removed. Ask for the new link.";
      return;
    }
    const s = await reply.json();
    // An answer to a tap before this one.
    if (tap !== taps) return;
    // The first answer after a tap says which downloads came before it.
    before ??= s.transfer;
    if (s.transfer === before) return;
    if (s.sent === s.size) {
      clearInterval(timer);
      status.textContent = "Downloaded. iOS is installing it; look on your Home Screen.";
    } else {
      status.textContent = "Downloading " + mb(s.sent) + " of " + mb(s.size) + ". Keep Thurm open.";
    }
  } catch {}
};
button.addEventListener("click", () => {
  status.textContent = "Confirm the install, then keep Thurm open.";
  clearInterval(timer);
  before = undefined;
  taps++;
  look();
  timer = setInterval(look, 1000);
});
"#;

const PAGE_CSS: &str = r#"
:root { color-scheme: light dark; font: 17px/1.45 -apple-system, system-ui, sans-serif; }
body { margin: 0 auto; padding: 48px 20px; max-width: 480px; }
h1 { font-size: 28px; line-height: 1.2; margin: 0 0 4px; }
p { margin: 0 0 24px; opacity: .75; }
.button { display: block; padding: 15px; border-radius: 14px; background: #0a66d8; color: #fff;
  font-weight: 600; text-align: center; text-decoration: none; margin-bottom: 12px; }
.button:active { opacity: .7; }
.row { display: flex; flex-direction: column; padding: 14px 0; color: inherit;
  text-decoration: none; border-bottom: 1px solid #8884; }
.row span, dt { opacity: .65; font-size: 15px; }
dl { margin: 0; } dd { margin: 0 0 14px; overflow-wrap: anywhere; }
"#;

fn send_page(
    stream: &mut TcpStream,
    status: &str,
    title: &str,
    content: &str,
    script: &str,
    body: bool,
) -> std::io::Result<()> {
    let nonce = random_token().map_err(std::io::Error::other)?;
    let script = if script.is_empty() {
        String::new()
    } else {
        format!(r#"<script nonce="{nonce}">{script}</script>"#)
    };
    let html = format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{}</title><style nonce="{nonce}">{PAGE_CSS}</style></head><body>{content}{script}</body></html>"#,
        escape(title)
    );
    let headers = format!(
        "Content-Security-Policy: default-src 'none'; style-src 'nonce-{nonce}'; \
         script-src 'nonce-{nonce}'; connect-src 'self'; base-uri 'none'; form-action 'none'; \
         frame-ancestors 'none'\r\n"
    );
    respond(
        stream,
        status,
        "text/html; charset=utf-8",
        &headers,
        html.as_bytes(),
        body,
    )
}

#[cfg(test)]
#[path = "ios_builds_tests.rs"]
mod tests;
