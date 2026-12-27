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
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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

#[derive(Serialize, Deserialize, Default)]
struct Index {
    /// The token of the page that lists every build.
    list_token: String,
    /// Oldest first.
    builds: Vec<Stored>,
}

/// How much of a build's IPA the phone has been sent.
#[derive(Clone, Copy, Default)]
struct Sent {
    bytes: u64,
    done: bool,
}

struct Shared {
    dir: PathBuf,
    index: Mutex<Index>,
    sent: Mutex<HashMap<String, Sent>>,
    manifest_url: Mutex<String>,
    connections: AtomicUsize,
}

pub struct IosBuilds {
    shared: Arc<Shared>,
    /// One publish or removal at a time: they copy files outside the `index` lock.
    changing: Mutex<()>,
    wanted_port: Mutex<u16>,
    /// The port of the running server.
    port: Mutex<Option<u16>>,
}

impl IosBuilds {
    /// Reads the builds kept under `state_dir`, and serves them if there are any.
    pub fn open(state_dir: &Path, cfg: &IosConfig) -> IosBuilds {
        let dir = state_dir.join("ios-builds");
        let mut index: Index = std::fs::read(dir.join("index.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        // A token becomes a file name.
        index.builds.retain(|b| is_token(&b.token));
        let builds = IosBuilds {
            shared: Arc::new(Shared {
                dir,
                index: Mutex::new(index),
                sent: Mutex::default(),
                manifest_url: Mutex::new(cfg.manifest_url.trim().to_owned()),
                connections: AtomicUsize::new(0),
            }),
            changing: Mutex::new(()),
            wanted_port: Mutex::new(cfg.port),
            port: Mutex::new(None),
        };
        if !builds.shared.index.lock().builds.is_empty() {
            builds.shared.remove_strays();
            if let Err(e) = builds.serve() {
                log::warn!("ios builds: {e}");
            }
        }
        builds
    }

    /// Takes a changed `[ios]` section. A changed port counts from the next daemon start.
    pub fn configure(&self, cfg: &IosConfig) {
        *self.shared.manifest_url.lock() = cfg.manifest_url.trim().to_owned();
        *self.wanted_port.lock() = cfg.port;
    }

    /// Keeps a copy of `ipa` as the latest build of `app`.
    pub fn publish(&self, ipa: &Path, app: IosApp) -> Result<IosBuildList, String> {
        check_manifest_url(&self.shared.manifest_url.lock())?;
        let app = clean_app(app)?;
        let _changing = self.changing.lock();
        let token = random_token()?;
        make_private_dir(&self.shared.dir)
            .map_err(|e| format!("cannot create {}: {e}", self.shared.dir.display()))?;
        let size = copy_ipa(ipa, &self.shared.ipa(&token))?;

        let result = (|| {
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
        // Whatever the index does not name goes: the replaced build, or this one if that failed.
        self.shared.remove_strays();
        result?;
        Ok(self.list())
    }

    pub fn remove(&self, bundle_id: &str) -> Result<IosBuildList, String> {
        let _changing = self.changing.lock();
        if !self
            .shared
            .index
            .lock()
            .builds
            .iter()
            .any(|b| b.app.bundle_id == bundle_id)
        {
            return Err(format!("no build of {bundle_id} is kept"));
        }
        self.change(|index| index.builds.retain(|b| b.app.bundle_id != bundle_id))?;
        self.shared.remove_strays();
        Ok(self.list())
    }

    pub fn list(&self) -> IosBuildList {
        let port = *self.port.lock();
        let index = self.shared.index.lock();
        let Some(port) = port.filter(|_| !index.builds.is_empty()) else {
            return IosBuildList {
                url: None,
                builds: Vec::new(),
            };
        };
        IosBuildList {
            url: Some(format!("http://localhost:{port}/l/{}/", index.list_token)),
            builds: index
                .builds
                .iter()
                .rev()
                .map(|b| IosBuild {
                    app: b.app.clone(),
                    size: b.size,
                    published_ms: b.published_ms,
                    url: format!("http://localhost:{port}/b/{}/", b.token),
                })
                .collect(),
        }
    }

    /// Applies `edit` to the index, on disk first: memory never names a build a restart forgets.
    /// Callers hold `changing`.
    fn change(&self, edit: impl FnOnce(&mut Index)) -> Result<(), String> {
        let mut next = {
            let index = self.shared.index.lock();
            Index {
                list_token: index.list_token.clone(),
                builds: index.builds.clone(),
            }
        };
        if !is_token(&next.list_token) {
            next.list_token = random_token()?;
        }
        edit(&mut next);
        let data = serde_json::to_vec(&next).map_err(|e| e.to_string())?;
        crate::persist::write_atomic(&self.shared.dir.join("index.json"), &data)
            .map_err(|e| format!("cannot save the list of builds: {e}"))?;
        self.shared
            .sent
            .lock()
            .retain(|t, _| next.builds.iter().any(|b| b.token == *t));
        *self.shared.index.lock() = next;
        Ok(())
    }

    /// Starts the server unless it runs.
    fn serve(&self) -> Result<(), String> {
        let mut port = self.port.lock();
        if port.is_some() {
            return Ok(());
        }
        let wanted = *self.wanted_port.lock();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, wanted))
            .or_else(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
            .map_err(|e| format!("cannot listen for install pages: {e}"))?;
        let bound = listener.local_addr().map_err(|e| e.to_string())?.port();
        let shared = Arc::clone(&self.shared);
        std::thread::Builder::new()
            .name("ios-builds".into())
            .spawn(move || accept(&listener, &shared))
            .map_err(|e| format!("cannot start the install page server: {e}"))?;
        *port = Some(bound);
        Ok(())
    }
}

impl Shared {
    fn ipa(&self, token: &str) -> PathBuf {
        self.dir.join(format!("{token}.ipa"))
    }

    fn build(&self, token: &str) -> Option<Stored> {
        let index = self.index.lock();
        index.builds.iter().find(|b| b.token == token).cloned()
    }

    /// Deletes the IPAs the index does not name. A phone still downloading one keeps its open file.
    fn remove_strays(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let known = path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|token| self.build(token).is_some());
            if path.extension().is_some_and(|e| e == "ipa") && !known {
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
        // The file may still grow, so the limit counts here too.
        let copied = std::io::copy(&mut (&mut source).take(MAX_IPA_BYTES), &mut target)?;
        target.sync_all()?;
        Ok::<u64, std::io::Error>(copied)
    })();
    copied.map_err(|e| {
        let _ = std::fs::remove_file(to);
        format!("cannot keep a copy of {shown}: {e}")
    })
}

fn check_manifest_url(url: &str) -> Result<(), String> {
    if url.is_empty() {
        return Err(
            "set manifest_url under [ios] in config.toml first: iOS needs an https:// \
                    address for the install manifest"
                .into(),
        );
    }
    let plain = url
        .strip_prefix("https://")
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'));
    if !plain || url.contains(['?', '#', '@']) || url.chars().any(|c| c.is_control() || c == ' ') {
        return Err("manifest_url under [ios] must be an https:// address without a query".into());
    }
    Ok(())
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
            app.bundle_id.clone()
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

struct Connection(Arc<Shared>);

impl Connection {
    fn admit(shared: &Arc<Shared>) -> Option<Connection> {
        shared
            .connections
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_CONNECTIONS).then_some(n + 1)
            })
            .ok()
            .map(|_| Connection(Arc::clone(shared)))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::AcqRel);
    }
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>) {
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                // Out of file descriptors, most likely: that passes.
                log::debug!("ios builds: accept: {e}");
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        let Some(connection) = Connection::admit(shared) else {
            continue;
        };
        let spawned = std::thread::Builder::new()
            .name("ios-builds-http".into())
            .spawn(move || {
                let mut stream = stream;
                if let Err(e) = handle(&mut stream, &connection.0) {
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
    match route(&head.path) {
        Some(Route::List(token)) if shared.index.lock().list_token == token => {
            let builds = shared.index.lock().builds.clone();
            send_page(stream, "200 OK", "Builds", &list_html(&builds), "", body)
        }
        Some(Route::Page(token)) => match shared.build(token) {
            Some(build) => {
                let manifest = shared.manifest_url.lock().clone();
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
                    r#"{{"sent":{},"size":{},"done":{}}}"#,
                    sent.bytes, build.size, sent.done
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
    let html = "<h1>Build not found</h1><p>A newer build replaced it, or it was removed. \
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
        shared
            .sent
            .lock()
            .insert(build.token.clone(), Sent::default());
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
        entry.bytes = at;
        entry.done |= at >= size;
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
    let install = if check_manifest_url(manifest_url).is_ok() {
        format!(
            r#"<a id="install" class="button" data-manifest="{}" data-bundle="{}" data-version="{}" data-title="{}" data-token="{}">Install</a><p id="status" role="status">Keep Thurm open until the download is done.</p>"#,
            escape(manifest_url),
            escape(&app.bundle_id),
            escape(manifest_version(&app.version)),
            escape(&app.name),
            build.token,
        )
    } else {
        "<p>Set <code>manifest_url</code> under <code>[ios]</code> in config.toml to install \
         this build.</p>"
            .to_owned()
    };
    format!(
        "<h1>{}</h1><p>Version {}</p>{install}<dl>{facts}</dl>",
        escape(&app.name),
        escape(&version_text(app)),
    )
}

const PAGE_JS: &str = r#"
const button = document.getElementById("install");
if (button) {
  const status = document.getElementById("status");
  const d = button.dataset;
  const query = Object.entries({
    bundle: d.bundle, version: d.version, title: d.title, port: location.port, token: d.token,
  }).map(([k, v]) => k + "=" + encodeURIComponent(v)).join("&");
  button.href = "itms-services://?action=download-manifest&url=" +
    encodeURIComponent(d.manifest + "?" + query);
  const mb = bytes => (bytes / 1e6).toFixed(1) + " MB";
  let timer;
  const look = async () => {
    try {
      const reply = await fetch("state", { cache: "no-store" });
      if (reply.status === 404) {
        clearInterval(timer);
        button.remove();
        status.textContent = "A newer build replaced this one. Ask for the new link.";
        return;
      }
      const s = await reply.json();
      if (s.done) {
        clearInterval(timer);
        status.textContent = "Downloaded. iOS is installing it; look on your Home Screen.";
      } else if (s.sent) {
        status.textContent = "Downloading " + mb(s.sent) + " of " + mb(s.size) +
          ". Keep Thurm open.";
      }
    } catch {}
  };
  button.addEventListener("click", () => {
    status.textContent = "Confirm the install, then keep Thurm open.";
    clearInterval(timer);
    timer = setInterval(look, 1000);
  });
}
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
