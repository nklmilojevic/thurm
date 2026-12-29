//! `thurm pair` in a pseudo-terminal, with a real phone client over loopback, a temporary home and
//! a stand-in daemon.

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::thread::JoinHandle;
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use thurm_iroh::pair::{
    HostMessage, PairClosed, PairHostConfig, PairPhone, PairPhoneEvent, PairSecret, PairTicket,
};
use thurm_iroh::{IrohClient, IrohClientConfig, generate_secret_key};
use thurm_proto::IrohStatus;
use thurm_proto::tailnet::IrohPeerInfo;
use thurm_remote::pairing::{PairingIroh, PendingPushRevokes};

use super::super::admit::Daemon;
use super::*;

const WAIT: Duration = Duration::from_secs(10);
const CLEAR: &str = "\x1b[H\x1b[2J";
const LEAVE: &str = "\x1b[?25h\x1b[?1049l";

#[derive(Default)]
struct FakeDaemon {
    peers: Mutex<Vec<(String, String)>>,
    revoked: Mutex<Vec<String>>,
    /// Saves a peer and then says it failed.
    fails_late: AtomicBool,
    /// Its Iroh listener stops when it saves a peer that it has.
    stops_on_retry: AtomicBool,
    /// Its Iroh listener does not run.
    down: AtomicBool,
    /// Peers from the config file.
    fixed: Vec<(String, String)>,
    /// Runs at the next status request.
    meanwhile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Daemon for FakeDaemon {
    fn iroh(&self) -> Result<IrohStatus, String> {
        if let Some(run) = self.meanwhile.lock().take() {
            run();
        }
        let info = |source: &str, (name, id): &(String, String)| IrohPeerInfo {
            name: Some(name.clone()),
            endpoint_id: id.clone(),
            source: source.into(),
        };
        let paired = self.peers.lock();
        Ok(IrohStatus {
            running: !self.down.load(Ordering::Relaxed),
            paired_peers: self
                .fixed
                .iter()
                .map(|p| info("config", p))
                .chain(
                    paired
                        .iter()
                        .filter(|(_, id)| self.fixed.iter().all(|(_, f)| f != id))
                        .map(|p| info("paired", p)),
                )
                .collect(),
            ..Default::default()
        })
    }

    fn revoke_phone(&self, device: &str) -> Result<(), String> {
        self.peers.lock().retain(|(name, _)| name != device);
        self.revoked.lock().push(device.to_owned());
        Ok(())
    }

    fn authorize_peer(&self, name: &str, endpoint_id: &str) -> Result<IrohStatus, String> {
        let mut peers = self.peers.lock();
        if self.stops_on_retry.load(Ordering::Relaxed)
            && peers.iter().any(|(_, id)| id == endpoint_id)
        {
            self.down.store(true, Ordering::Relaxed);
        }
        peers.retain(|(_, id)| id != endpoint_id);
        peers.push((name.to_owned(), endpoint_id.to_owned()));
        drop(peers);
        if self.fails_late.load(Ordering::Relaxed) {
            return Err("not confirmed".into());
        }
        self.iroh()
    }
}

struct Pty {
    master: File,
    slave: File,
    output: Arc<Mutex<Vec<u8>>>,
}

impl Pty {
    fn new(cols: u16, rows: u16) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let pty = Self {
            master,
            slave,
            output: Arc::default(),
        };
        pty.resize(cols, rows);
        let (mut reader, output) = (pty.master.try_clone().unwrap(), pty.output.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                output.lock().extend_from_slice(&buf[..n]);
            }
        });
        pty
    }

    fn resize(&self, cols: u16, rows: u16) {
        let size = libc::winsize {
            ws_col: cols,
            ws_row: rows,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let set = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
        assert_eq!(set, 0);
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output.lock()).into_owned()
    }

    fn modes(&self) -> (libc::tcflag_t, libc::cc_t) {
        let mut mode: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::tcgetattr(self.slave.as_raw_fd(), &mut mode) },
            0
        );
        // The kernel sets PENDIN by itself.
        (mode.c_lflag & !libc::PENDIN, mode.c_cc[libc::VSUSP])
    }
}

/// The payload of a host reached over Iroh and SSH.
fn payload() -> PairingPayload {
    PairingPayload {
        v: 1,
        name: "box".into(),
        host: "192.0.2.5".into(),
        port: 22,
        user: "me".into(),
        host_keys: Vec::new(),
        tailnet: None,
        tailnet_plain: Vec::new(),
        iroh: Some(PairingIroh {
            endpoint_id: "ab".repeat(32),
            relay_url: None,
        }),
        relay: None,
        code: None,
        remotes: Vec::new(),
        sync_key: None,
        daemon_id: None,
        pair: None,
    }
}

fn ready() -> HostMessage {
    HostMessage::Ready {
        payload: Some(serde_json::to_value(payload()).unwrap()),
    }
}

/// A host with Iroh, no SSH and no home.
fn bare_host(daemon: &FakeDaemon, tailnet: bool) -> Host<'_> {
    Host {
        name: "box".into(),
        tailnet,
        iroh: true,
        ssh: false,
        daemon,
        pending: PendingPushRevokes::new("/nonexistent/pending.json".into()),
        home: "/nonexistent".into(),
    }
}

fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A temporary home with `.ssh`.
struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let home = std::env::temp_dir().join(format!(
            "thurm-pair-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        Self(home)
    }

    /// A host with this home, Iroh and SSH.
    fn host<'a>(&self, daemon: &'a FakeDaemon) -> Host<'a> {
        Host {
            ssh: true,
            home: self.0.clone(),
            pending: PendingPushRevokes::new(self.0.join("pending.json")),
            ..bare_host(daemon, false)
        }
    }

    fn keys(&self) -> String {
        std::fs::read_to_string(self.0.join(".ssh/authorized_keys")).unwrap_or_default()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `thurm pair` on a host reached over Iroh and SSH.
struct Session {
    pty: Pty,
    modes: (libc::tcflag_t, libc::cc_t),
    pairing: Arc<PairHost>,
    stop: Arc<AtomicBool>,
    daemon: Arc<FakeDaemon>,
    moved: Sender<Option<PairingIroh>>,
    home: Home,
    live: Option<JoinHandle<End>>,
}

impl Session {
    fn start(prepare: impl FnOnce(&Path, &FakeDaemon)) -> Self {
        Self::with(PairHostConfig::default(), (80, 20), prepare)
    }

    fn with(
        config: PairHostConfig,
        size: (u16, u16),
        prepare: impl FnOnce(&Path, &FakeDaemon),
    ) -> Self {
        Self::on(config, size, payload(), true, prepare)
    }

    /// On a host with these routes, `ssh` and the payload's Iroh.
    fn on(
        config: PairHostConfig,
        (cols, rows): (u16, u16),
        payload: PairingPayload,
        ssh: bool,
        prepare: impl FnOnce(&Path, &FakeDaemon),
    ) -> Self {
        Self::through(false, config, (cols, rows), payload, ssh, prepare)
    }

    /// With `relay_refused`, as when the user's relay did not let the pairing endpoint in.
    fn through(
        relay_refused: bool,
        config: PairHostConfig,
        (cols, rows): (u16, u16),
        payload: PairingPayload,
        ssh: bool,
        prepare: impl FnOnce(&Path, &FakeDaemon),
    ) -> Self {
        let home = Home::new();
        let daemon = Arc::new(FakeDaemon::default());
        prepare(&home.0, &daemon);

        let pty = Pty::new(cols, rows);
        let modes = pty.modes();
        let (pairing, events) = PairHost::start(PairHostConfig {
            disable_relay: true,
            ..config
        })
        .unwrap();
        let events = if relay_refused {
            let (said, heard) = crossbeam_channel::unbounded();
            std::thread::spawn(move || {
                for mut event in events {
                    if let PairHostEvent::Code { relay_refused, .. } = &mut event {
                        *relay_refused = true;
                    }
                    if said.send(event).is_err() {
                        break;
                    }
                }
            });
            heard
        } else {
            events
        };
        let pairing = Arc::new(pairing);
        let stop = Arc::new(AtomicBool::new(false));
        let (moved, changes) = crossbeam_channel::unbounded();
        let live = {
            let (daemon, stop, home) = (daemon.clone(), stop.clone(), home.0.clone());
            let pairing = pairing.clone();
            let tty = pty.slave.try_clone().unwrap();
            std::thread::spawn(move || {
                let end = Live {
                    pairing: &pairing,
                    events: &events,
                    host: Host {
                        name: "box".into(),
                        tailnet: false,
                        iroh: payload.iroh.is_some(),
                        ssh,
                        daemon: &*daemon,
                        pending: PendingPushRevokes::new(home.join("pending.json")),
                        home,
                    },
                    payload,
                    moved: &changes,
                    reach: &|iroh| {
                        let iroh = if iroh { "Iroh and " } else { "" };
                        format!("It connects over {iroh}SSH.")
                    },
                    stop: &stop,
                    color: true,
                    relay_refused: false,
                }
                .run(tty.as_fd(), tty.as_fd())
                .unwrap();
                pairing.stop();
                end
            })
        };
        Self {
            pty,
            modes,
            pairing,
            stop,
            daemon,
            moved,
            home,
            live: Some(live),
        }
    }

    fn sees(&self, text: &str) {
        until(text, || self.pty.text().contains(text).then_some(()));
    }

    /// The links shown so far, each once.
    fn links(&self) -> Vec<String> {
        let text = self.pty.text();
        let mut links: Vec<String> = text
            .match_indices(ShortCode::COMPACT_PREFIX)
            .map(|(at, _)| text[at..].split(['\r', '\x1b']).next().unwrap().to_owned())
            // The last one may still be arriving.
            .filter(|link| decode(link).is_some())
            .collect();
        links.dedup();
        links
    }

    /// The code shown after `earlier` others.
    fn ticket(&self, earlier: usize) -> PairTicket {
        let link = until("a code", || self.links().get(earlier).cloned());
        decode(&link).unwrap()
    }

    /// Reports the host's Iroh address, and waits until it is offered.
    fn moves(&self, iroh: Option<PairingIroh>) {
        self.moved.send(iroh).unwrap();
        until("the new address to be taken", || {
            self.moved.is_empty().then_some(())
        });
        std::thread::sleep(TICK * 4);
    }

    fn types(&self, text: &str) {
        (&self.pty.master).write_all(text.as_bytes()).unwrap();
    }

    fn authorized_keys(&self) -> String {
        self.home.keys()
    }

    /// How it ended. The terminal is as it was before.
    fn ends(&mut self) -> End {
        let end = self.live.take().unwrap().join().unwrap();
        self.sees(LEAVE);
        assert_eq!(self.pty.text().matches("\x1b[?1049h").count(), 1);
        assert_eq!(self.pty.modes(), self.modes, "the terminal's modes");
        end
    }

    fn nothing_changed(&self) {
        assert_eq!(self.authorized_keys(), "");
        assert!(self.daemon.peers.lock().is_empty());
        assert!(self.daemon.revoked.lock().is_empty());
        assert!(!self.home.0.join("pending.json").exists());
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(live) = self.live.take() {
            let _ = live.join();
        }
    }
}

struct Phone {
    client: IrohClient,
    key: String,
}

impl Phone {
    fn new() -> Self {
        let client = IrohClient::start_with_config(IrohClientConfig {
            secret_key: generate_secret_key(),
            relay_url: None,
            discovery: false,
            disable_relay: true,
        })
        .unwrap();
        Self {
            client,
            key: device_key(),
        }
    }

    fn scan(&self, session: &Session, ticket: &PairTicket) -> Link {
        let (phone, events) =
            PairPhone::connect(&self.client, ticket, session.pairing.local_addrs(), WAIT).unwrap();
        Link { phone, events }
    }

    fn registration(&self, name: &str) -> String {
        format!(
            "{} thurm-ios:{name}\nthurm-iroh:{} {name}",
            self.key,
            self.client.endpoint_id()
        )
    }

    fn peer(&self, name: &str) -> (String, String) {
        (name.to_owned(), self.client.endpoint_id().to_string())
    }
}

struct Link {
    phone: PairPhone,
    events: Receiver<PairPhoneEvent>,
}

impl Link {
    #[track_caller]
    fn hears(&self) -> HostMessage {
        match self.events.recv_timeout(WAIT) {
            Ok(PairPhoneEvent::Message(message)) => message,
            other => panic!("{other:?}"),
        }
    }

    /// Asks to be added, up to the question on the host.
    #[track_caller]
    fn asks(&self, registration: String, replace: bool) {
        assert_eq!(self.hears(), ready());
        assert!(self.phone.register(registration, replace));
        assert_eq!(self.hears(), HostMessage::WaitingForApproval);
    }

    /// The outcome after Allow.
    #[track_caller]
    fn done(&self) -> HostProgress {
        let HostMessage::Progress(adding) = self.hears() else {
            panic!("progress first")
        };
        assert_eq!(
            (adding.host.as_str(), adding.state),
            ("box", HostState::Adding)
        );
        let HostMessage::Done { hosts } = self.hears() else {
            panic!("then done")
        };
        let [host] = &hosts[..] else {
            panic!("{hosts:?}")
        };
        host.clone()
    }
}

/// A device key of random bytes in the shape `DeviceKey` checks.
fn device_key() -> String {
    let mut blob = Vec::new();
    let mut point = vec![4u8];
    for _ in 0..4 {
        let random = PairSecret::generate().unwrap().encode();
        point.extend(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&*random)
                .unwrap(),
        );
    }
    for part in [&b"ecdsa-sha2-nistp256"[..], b"nistp256", &point] {
        blob.extend(u32::try_from(part.len()).unwrap().to_be_bytes());
        blob.extend(part);
    }
    format!("ecdsa-sha2-nistp256 {}", STANDARD.encode(blob))
}

/// The ticket in a compact short code.
fn decode(link: &str) -> Option<PairTicket> {
    let data = link.strip_prefix(ShortCode::COMPACT_PREFIX)?;
    let mut bytes = Vec::with_capacity((data.len() * 5) / 8);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for b in data.bytes() {
        let value = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'2'..=b'7' => u32::from(b - b'2' + 26),
            _ => return None,
        };
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    if bits >= 5 || (buffer & ((1 << bits) - 1)) != 0 || bytes.len() <= 50 {
        return None;
    }
    if bytes[0] != ShortCode::COMPACT_VERSION {
        return None;
    }
    let id = bytes[1..33]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes[33..49]);
    let relay_len = usize::from(bytes[49]);
    let name_start = 50 + relay_len;
    if name_start >= bytes.len() {
        return None;
    }
    let relay = (relay_len > 0).then(|| {
        let raw = std::str::from_utf8(&bytes[50..name_start]).ok()?;
        Some(if raw.contains('/') {
            format!("https://{raw}")
        } else {
            format!("https://{raw}/")
        })
    });
    let relay = match relay {
        Some(Some(url)) => Some(url),
        Some(None) => return None,
        None => None,
    };
    assert_eq!(std::str::from_utf8(&bytes[name_start..]).ok()?, "box");
    Some(PairTicket {
        endpoint_id: id.parse().ok()?,
        relay_url: relay,
        secret: thurm_iroh::pair::PairSecret::decode(&secret)?,
    })
}

fn key_line(key: &str, name: &str) -> String {
    format!("restrict,port-forwarding {key} thurm-ios:{name}\n")
}

fn write_keys(home: &Path, text: &str) {
    std::fs::write(home.join(".ssh/authorized_keys"), text).unwrap();
}

fn allowed(end: End) -> (String, Outcome) {
    match end {
        End::Allowed { device, outcome } => (device, *outcome),
        other => panic!("{other:?}"),
    }
}

#[test]
fn y_adds_the_phone_on_every_route_in_the_code() {
    for answer in ["y\n", "YES\n"] {
        let mut session = Session::start(|_, _| {});
        let phone = Phone::new();
        let link = phone.scan(&session, &session.ticket(0));
        session.sees("Continue on your iPhone or iPad");
        link.asks(phone.registration("iPhone"), false);
        session.sees("Allow iPhone to use this host? [y/N] ");
        session.nothing_changed();
        session.types(answer);

        assert_eq!(link.done().state, HostState::Added);
        let (device, outcome) = allowed(session.ends());
        assert_eq!(device, "iPhone");
        assert_eq!(outcome.routes, ["Iroh", "SSH"]);
        assert_eq!(outcome.notes, [""; 0]);
        assert_eq!(session.authorized_keys(), key_line(&phone.key, "iPhone"));
        assert_eq!(*session.daemon.peers.lock(), [phone.peer("iPhone")]);
        assert!(session.daemon.revoked.lock().is_empty());
    }
}

#[test]
fn anything_but_yes_refuses_and_changes_nothing() {
    for answer in ["n\n", "\n", "yy\n", "\x04"] {
        let mut session = Session::start(|_, _| {});
        let phone = Phone::new();
        let link = phone.scan(&session, &session.ticket(0));
        link.asks(phone.registration("iPhone"), false);
        session.sees("[y/N] ");
        session.types(answer);
        assert_eq!(link.hears(), HostMessage::Declined, "{answer:?}");
        let end = session.ends();
        assert!(matches!(end, End::Declined { .. }), "{answer:?}: {end:?}");
        session.nothing_changed();
    }
}

#[test]
fn a_yes_typed_before_the_question_does_not_answer_it() {
    let mut session = Session::start(|_, _| {});
    let phone = Phone::new();
    let link = phone.scan(&session, &session.ticket(0));
    session.sees("Continue on");
    session.types("y\ny\n");
    link.asks(phone.registration("iPhone"), false);
    session.sees("[y/N] ");
    std::thread::sleep(Duration::from_millis(300));
    session.nothing_changed();
    session.types("n\n");
    assert!(matches!(session.ends(), End::Declined { .. }));
    session.nothing_changed();
}

#[test]
fn a_phone_that_leaves_during_the_question_gets_a_new_code() {
    let mut session = Session::start(|_, _| {});
    let first = Phone::new();
    let link = first.scan(&session, &session.ticket(0));
    link.asks(first.registration("iPhone"), false);
    session.sees("Allow iPhone to use this host?");
    session.types("y");
    link.phone.close();
    session
        .sees("The phone left before it was added. Open Thurm on it to continue, or scan again.");
    let ticket = session.ticket(1);
    // The rest of the old answer reaches no question.
    session.types("\n");

    let second = Phone::new();
    let link = second.scan(&session, &ticket);
    link.asks(second.registration("iPad"), false);
    session.sees("Allow iPad to use this host?");
    session.types("y\n");
    assert_eq!(link.done().state, HostState::Added);
    assert_eq!(allowed(session.ends()).0, "iPad");
    assert_eq!(session.authorized_keys(), key_line(&second.key, "iPad"));
}

#[test]
fn a_name_another_device_has_is_settled_on_the_phone() {
    let other = device_key();
    let peer = ("iPhone-2".to_owned(), "cd".repeat(32));
    let mut session = Session::start(|home, daemon| {
        write_keys(home, &key_line(&other, "iPhone"));
        daemon.peers.lock().push(peer.clone());
    });
    let phone = Phone::new();
    let link = phone.scan(&session, &session.ticket(0));
    assert_eq!(link.hears(), ready());
    assert!(link.phone.register(phone.registration("iPhone"), false));
    let suggested = "iPhone-3".to_owned();
    assert_eq!(link.hears(), HostMessage::NameTaken { suggested });
    session.sees("Another device here is named iPhone.");

    assert!(link.phone.register(phone.registration("iPhone-3"), false));
    assert_eq!(link.hears(), HostMessage::WaitingForApproval);
    session.sees("Allow iPhone-3 to use this host?");
    session.types("y\n");
    assert_eq!(link.done().state, HostState::Added);
    allowed(session.ends());
    assert_eq!(
        session.authorized_keys(),
        key_line(&other, "iPhone") + &key_line(&phone.key, "iPhone-3")
    );
    assert_eq!(*session.daemon.peers.lock(), [peer, phone.peer("iPhone-3")]);
    assert!(session.daemon.revoked.lock().is_empty());
}

/// The app cuts names at 64 characters.
#[test]
fn a_suggested_name_survives_the_app() {
    let long = "x".repeat(64);
    let daemon = FakeDaemon::default();
    daemon.peers.lock().push((long.clone(), "cd".repeat(32)));
    let host = bare_host(&daemon, false);
    assert_eq!(host.free_name(&long), format!("{}-2", &long[..62]));
}

#[test]
fn replace_removes_the_other_device() {
    let other = ("iPhone".to_owned(), "cd".repeat(32));
    for with_key in [true, false] {
        let mut session = Session::start(|home, daemon| {
            if with_key {
                write_keys(home, &key_line(&device_key(), "iPhone"));
            }
            daemon.peers.lock().push(other.clone());
        });
        let phone = Phone::new();
        let link = phone.scan(&session, &session.ticket(0));
        link.asks(phone.registration("iPhone"), true);
        session.sees("iPhone replaces the other device with that name");
        assert!(session.daemon.revoked.lock().is_empty());
        session.types("y\n");
        assert_eq!(link.done().state, HostState::Added);
        assert_eq!(allowed(session.ends()).1.notes, [""; 0]);
        assert_eq!(session.authorized_keys(), key_line(&phone.key, "iPhone"));
        assert_eq!(*session.daemon.peers.lock(), [phone.peer("iPhone")]);
        assert_eq!(*session.daemon.revoked.lock(), ["iPhone"]);
    }
}

#[test]
fn the_same_phone_again_is_no_conflict() {
    let phone = Phone::new();
    let mut session = Session::start(|home, daemon| {
        write_keys(home, &key_line(&phone.key, "iPhone"));
        daemon.peers.lock().push(phone.peer("iPhone"));
    });
    let link = phone.scan(&session, &session.ticket(0));
    link.asks(phone.registration("iPhone"), false);
    session.sees("iPhone wants to connect");
    session.types("y\n");
    assert_eq!(link.done().state, HostState::Added);
    allowed(session.ends());
    assert_eq!(session.authorized_keys(), key_line(&phone.key, "iPhone"));
    assert_eq!(*session.daemon.peers.lock(), [phone.peer("iPhone")]);
}

/// As NixOS has it: a link to a file nobody may write.
#[test]
fn a_read_only_authorized_keys_is_left_for_the_user() {
    let mut session = Session::start(|home, _| {
        let file = home.join("managed");
        std::fs::write(&file, "ssh-ed25519 AAAA admin\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        symlink(&file, home.join(".ssh/authorized_keys")).unwrap();
    });
    let phone = Phone::new();
    let link = phone.scan(&session, &session.ticket(0));
    link.asks(phone.registration("iPhone"), false);
    session.sees("[y/N] ");
    session.types("y\n");
    let done = link.done();
    assert_eq!(done.state, HostState::Added, "Iroh works");
    assert!(done.message.unwrap().contains("add the key by hand"));
    let (_, outcome) = allowed(session.ends());
    assert_eq!(outcome.routes, ["Iroh"]);
    assert_eq!(outcome.added.key, None);
    let notes = outcome.notes.join("\n");
    let line = key_line(&phone.key, "iPhone");
    assert!(notes.contains(line.trim_end()), "{notes}");
    assert_eq!(session.authorized_keys(), "ssh-ed25519 AAAA admin\n");
}

#[test]
fn a_key_already_added_by_hand_needs_nothing_more() {
    let phone = Phone::new();
    let line = key_line(&phone.key, "iPhone");
    let mut session = Session::start(|home, _| {
        std::fs::write(home.join("managed"), &line).unwrap();
        symlink(home.join("managed"), home.join(".ssh/authorized_keys")).unwrap();
    });
    let link = phone.scan(&session, &session.ticket(0));
    link.asks(phone.registration("iPhone"), false);
    session.sees("[y/N] ");
    session.types("y\n");
    assert_eq!(link.done().state, HostState::Added);
    assert_eq!(allowed(session.ends()).1.routes, ["Iroh", "SSH"]);
    assert_eq!(session.authorized_keys(), line);
}

#[test]
fn ctrl_c_cancels_in_every_phase() {
    for asking in [false, true] {
        let mut session = Session::start(|_, _| {});
        let phone = Phone::new();
        let link = phone.scan(&session, &session.ticket(0));
        if asking {
            link.asks(phone.registration("iPhone"), false);
            session.sees("[y/N] ");
        } else {
            assert_eq!(link.hears(), ready());
        }
        session.stop.store(true, Ordering::Relaxed);
        assert_eq!(session.ends(), End::Cancelled);
        assert_eq!(
            link.events.recv_timeout(WAIT).unwrap(),
            PairPhoneEvent::Closed(PairClosed::Ended)
        );
        session.nothing_changed();
    }
}

#[test]
fn a_relay_that_refuses_pairing_is_told_with_the_id_it_needs() {
    // Also when the daemon has the phone but does not serve it yet.
    for down in [false, true] {
        let mut session = Session::through(
            true,
            PairHostConfig::default(),
            (80, 20),
            payload(),
            true,
            |_, daemon| daemon.down.store(down, Ordering::Relaxed),
        );
        session.sees("Your relay does not let pairing in");
        let phone = Phone::new();
        let link = phone.scan(&session, &session.ticket(0));
        link.asks(phone.registration("iPhone"), false);
        session.sees("[y/N] ");
        session.types("y\n");
        let told = link.done().message.unwrap_or_default();
        assert!(!told.contains("allowlist"), "it is for this host's user");
        let (_, outcome) = allowed(session.ends());
        assert_eq!(outcome.routes.contains(&"Iroh"), !down);
        let notes = outcome.notes.join("\n");
        assert!(notes.contains("allowlist"), "{notes}");
        let id = phone.client.endpoint_id().to_string();
        assert!(
            notes.lines().any(|l| l == id),
            "copies as one line: {notes}"
        );
    }
}

#[test]
fn a_renewed_code_replaces_the_one_shown() {
    let session = Session::with(
        PairHostConfig {
            renew_after: Duration::from_secs(1),
            ..Default::default()
        },
        (80, 20),
        |_, _| {},
    );
    let (first, second) = (session.ticket(0), session.ticket(1));
    assert_ne!(first.secret, second.secret);
    let text = session.pty.text();
    let frames: Vec<&str> = text.split(CLEAR).skip(1).collect();
    assert!(
        frames
            .iter()
            .all(|f| f.matches(ShortCode::COMPACT_PREFIX).count() <= 1),
        "one code on the screen at a time"
    );
}

#[test]
fn a_common_window_shows_the_code_and_a_small_one_its_link() {
    let session = Session::start(|_, _| {});
    session.sees("This window is too small for the QR code");
    let link = until("the link", || session.links().first().cloned());
    let text = session.pty.text();
    assert!(text.contains("`thurm pair --link`"), "{text}");
    assert!(text.ends_with(&link), "nothing scrolls the link away");

    session.pty.resize(80, 24);
    let qr = Qr::new(&link, true).unwrap();
    session.sees(&qr.text.replace('\n', "\r\n"));
    session.sees("It connects over Iroh and SSH.\r\nWaiting for your iPhone or iPad.");
    let text = session.pty.text();
    let frame = text.split(CLEAR).last().unwrap();
    assert!(!frame.contains(ShortCode::COMPACT_PREFIX));
}

/// Until the daemon's listener is back, the phone has nothing to connect to, but its access is
/// there and can be removed.
#[test]
fn a_saved_peer_is_not_yet_a_route() {
    let phone = Phone::new();
    let registration = Registration::parse(&phone.registration("iPhone")).unwrap();
    let daemon = FakeDaemon::default();
    daemon.fails_late.store(true, Ordering::Relaxed);
    daemon.down.store(true, Ordering::Relaxed);
    let host = bare_host(&daemon, false);
    let outcome = host.admit(&registration, false);
    assert_eq!(outcome.state, HostState::Manual);
    assert_eq!(outcome.routes, [""; 0]);
    assert!(outcome.message.unwrap().contains("thurm iroh status"));
    daemon.fails_late.store(false, Ordering::Relaxed);
    host.remove("iPhone", &outcome.added).unwrap();
    assert!(daemon.peers.lock().is_empty());

    let outcome = std::thread::scope(|scope| {
        let admitted = scope.spawn(|| bare_host(&daemon, false).admit(&registration, false));
        until("the peer", || {
            (!daemon.peers.lock().is_empty()).then_some(())
        });
        daemon.down.store(false, Ordering::Relaxed);
        admitted.join().unwrap()
    });
    assert_eq!(outcome.state, HostState::Added, "it came back");
}

/// An SSH key and an Iroh peer of one name are one device, as revoking treats them.
#[test]
fn a_name_is_taken_in_either_store() {
    let home = Home::new();
    let phone = Phone::new();
    let both = phone.registration("iPhone");
    let (ssh, iroh) = both.split_once('\n').unwrap();
    let parse = |text: &str| Registration::parse(text).unwrap();
    let other = ("iPhone".to_owned(), "cd".repeat(32));
    let daemon = FakeDaemon::default();
    let host = home.host(&daemon);
    let taken = |text: &str| host.taken(&parse(text)).unwrap().any();

    write_keys(&home.0, &key_line(&device_key(), "iPhone"));
    assert!(taken(iroh), "another phone's SSH key");
    daemon.peers.lock().push(phone.peer("iPhone"));
    assert!(!taken(iroh), "the same phone, by its Iroh peer");
    assert!(taken(&both), "a different key");

    write_keys(&home.0, "");
    *daemon.peers.lock() = vec![other];
    assert!(taken(ssh), "another phone's Iroh peer");
    write_keys(&home.0, &key_line(&phone.key, "iPhone"));
    assert!(!taken(ssh), "the same phone, by its SSH key");
}

/// The question says that the other device loses access: it must not keep a key on a route that is
/// not in the code, and the phone must not lose what it had there.
#[test]
fn replace_covers_routes_that_are_not_in_the_code() {
    let home = Home::new();
    let phone = Phone::new();
    let registration = Registration::parse(&phone.registration("iPhone")).unwrap();
    let daemon = FakeDaemon::default();
    write_keys(&home.0, &key_line(&device_key(), "iPhone"));
    let host = Host {
        ssh: false,
        ..home.host(&daemon)
    };
    assert_eq!(host.admit(&registration, true).routes, ["Iroh"]);
    assert_eq!(home.keys(), "");
    assert_eq!(*daemon.revoked.lock(), ["iPhone"]);
    assert_eq!(*daemon.peers.lock(), [phone.peer("iPhone")]);

    write_keys(&home.0, &key_line(&device_key(), "iPhone"));
    let host = Host {
        iroh: false,
        ..home.host(&daemon)
    };
    let outcome = host.admit(&registration, true);
    assert_eq!(outcome.routes, ["SSH"]);
    assert_eq!(home.keys(), key_line(&phone.key, "iPhone"));
    assert_eq!(*daemon.peers.lock(), [phone.peer("iPhone")]);
}

/// Iroh went away while the question was open, and this phone sent no SSH key.
#[test]
fn a_phone_without_a_route_left_does_not_cost_the_other_one_its_access() {
    let home = Home::new();
    let key = key_line(&device_key(), "iPhone");
    write_keys(&home.0, &key);
    let daemon = FakeDaemon::default();
    let other = ("iPhone".to_owned(), "cd".repeat(32));
    daemon.peers.lock().push(other.clone());
    let registration = Registration {
        device: "iPhone".into(),
        key: None,
        peer: Some("ab".repeat(32)),
    };
    let host = Host {
        iroh: false,
        ..home.host(&daemon)
    };
    let outcome = host.admit(&registration, true);
    assert_eq!(outcome.state, HostState::Failed);
    assert!(outcome.message.is_some());
    assert_eq!(home.keys(), key);
    assert_eq!(*daemon.peers.lock(), [other]);
    assert!(daemon.revoked.lock().is_empty());
}

/// Removing takes back what the pairing added, and nothing the phone or another one had.
#[test]
fn removing_keeps_earlier_access() {
    let home = Home::new();
    let phone = Phone::new();
    let registration = Registration::parse(&phone.registration("iPhone")).unwrap();
    let line = key_line(&phone.key, "iPhone");
    let daemon = FakeDaemon::default();
    let host = home.host(&daemon);

    daemon.peers.lock().push(phone.peer("iPhone"));
    let outcome = host.admit(&registration, false);
    assert!(outcome.added.earlier && outcome.added.peer.is_none());
    assert_eq!(home.keys(), line);
    host.remove("iPhone", &outcome.added).unwrap();
    assert_eq!(home.keys(), "");
    assert_eq!(*daemon.peers.lock(), [phone.peer("iPhone")]);

    daemon.peers.lock().clear();
    write_keys(&home.0, &line);
    let outcome = host.admit(&registration, false);
    assert!(outcome.added.earlier && outcome.added.key.is_none());
    // Another device takes the name before the answer.
    let other = ("iPhone".to_owned(), "cd".repeat(32));
    daemon.peers.lock().push(other.clone());
    host.remove("iPhone", &outcome.added).unwrap();
    assert_eq!(home.keys(), line);
    assert_eq!(*daemon.peers.lock(), [other]);
}

#[test]
fn an_unreadable_file_is_not_a_removed_key() {
    let home = Home::new();
    let phone = Phone::new();
    let registration = Registration::parse(&phone.registration("iPhone")).unwrap();
    let daemon = FakeDaemon::default();
    let host = home.host(&daemon);
    let outcome = host.admit(&registration, false);
    // A link, since root reads everything.
    let file = home.0.join(".ssh/authorized_keys");
    std::fs::remove_file(&file).unwrap();
    symlink("/nonexistent/keys", &file).unwrap();
    let why = host.remove("iPhone", &outcome.added).unwrap_err();
    assert!(why.contains("SSH key is still there"), "{why}");
    assert!(daemon.peers.lock().is_empty(), "the rest is removed");
}

/// The line is one read for the terminal and more than one for the command.
#[test]
fn a_long_line_that_starts_like_yes_is_not_yes() {
    let pty = Pty::new(80, 24);
    let screen = Screen::open(pty.slave.as_fd(), pty.slave.as_fd()).unwrap();
    screen.ask("? ").unwrap();
    (&pty.master)
        .write_all(format!("y{}no\n", " ".repeat(1100)).as_bytes())
        .unwrap();
    // macOS drops what does not fit a line, with its end.
    if cfg!(target_os = "linux") {
        let answer = until("an answer", || screen.answer(TICK).unwrap());
        assert!(!yes(&answer), "{answer:?}");
    } else {
        assert!(
            !screen
                .answer(TICK * 4)
                .unwrap()
                .is_some_and(|answer| yes(&answer))
        );
    }
}

/// With its relay gone too, the host has no new code to show for a while.
#[test]
fn a_phone_that_left_takes_its_question_along() {
    for declined in [false, true] {
        phone_leaves(declined);
    }
}

/// `declined`: the user refuses before this side hears that the phone left.
fn phone_leaves(declined: bool) {
    let pty = Pty::new(80, 24);
    let (pairing, _) = PairHost::start(PairHostConfig {
        disable_relay: true,
        ..Default::default()
    })
    .unwrap();
    let (events, receiver) = crossbeam_channel::unbounded();
    let stop = AtomicBool::new(false);
    let phone = Phone::new();
    let daemon = FakeDaemon::default();
    std::thread::scope(|scope| {
        // Ends the thread when a check below fails, or the scope would wait for it.
        let _stop = StopOnDrop(&stop);
        let live = scope.spawn(|| {
            Live {
                pairing: &pairing,
                events: &receiver,
                host: bare_host(&daemon, false),
                payload: payload(),
                moved: &crossbeam_channel::never(),
                reach: &|_| String::new(),
                stop: &stop,
                color: true,
                relay_refused: false,
            }
            .run(pty.slave.as_fd(), pty.slave.as_fd())
            .unwrap()
        });
        let sees = |what: &str| until(what, || pty.text().contains(what).then_some(()));
        events
            .send(PairHostEvent::Request(PairRequest {
                id: 1,
                registration: phone.registration("iPhone"),
                replace: false,
                endpoint_id: phone.client.endpoint_id(),
            }))
            .unwrap();
        sees("[y/N] ");
        if declined {
            (&pty.master).write_all(b"n\n").unwrap();
            sees("iPhone left before you answered.");
        }
        events.send(PairHostEvent::Disconnected).unwrap();
        sees("The phone left before it was added.");
        stop.store(true, Ordering::Relaxed);
        assert_eq!(live.join().unwrap(), End::Cancelled);
    });
}

#[test]
fn a_withdrawn_code_leaves_the_screen_at_once() {
    let pty = Pty::new(80, 20);
    let (pairing, real) = PairHost::start(PairHostConfig {
        disable_relay: true,
        ..Default::default()
    })
    .unwrap();
    let (events, receiver) = crossbeam_channel::unbounded();
    let stop = AtomicBool::new(false);
    let daemon = FakeDaemon::default();
    std::thread::scope(|scope| {
        let _stop = StopOnDrop(&stop);
        let live = scope.spawn(|| {
            Live {
                pairing: &pairing,
                events: &receiver,
                host: bare_host(&daemon, false),
                payload: payload(),
                moved: &crossbeam_channel::never(),
                reach: &|_| String::new(),
                stop: &stop,
                color: true,
                relay_refused: false,
            }
            .run(pty.slave.as_fd(), pty.slave.as_fd())
            .unwrap()
        });
        let shown = || pty.text().rsplit(CLEAR).next().unwrap().to_owned();
        events.send(real.recv_timeout(WAIT).unwrap()).unwrap();
        until("the code", || {
            shown().contains(ShortCode::COMPACT_PREFIX).then_some(())
        });
        events.send(PairHostEvent::Withdrawn).unwrap();
        until("no code", || {
            shown().contains("Preparing a code").then_some(())
        });
        assert!(!shown().contains(ShortCode::COMPACT_PREFIX));
        stop.store(true, Ordering::Relaxed);
        assert_eq!(live.join().unwrap(), End::Cancelled);
    });
}

/// `failed` tells the phone that no route works.
#[test]
fn a_route_that_works_is_not_a_failure() {
    let phone = Phone::new();
    let registration = Registration::parse(&phone.registration("iPhone")).unwrap();

    let daemon = FakeDaemon::default();
    daemon.fails_late.store(true, Ordering::Relaxed);
    let outcome = bare_host(&daemon, false).admit(&registration, false);
    assert_eq!(outcome.state, HostState::Added, "it runs with the peer");
    assert_eq!(outcome.routes, ["Iroh"]);
    assert!(
        outcome.message.unwrap().contains("not confirmed"),
        "it may be gone after a crash"
    );

    let other = ("iPhone".to_owned(), "cd".repeat(32));
    for (tailnet, state) in [(true, HostState::Added), (false, HostState::Failed)] {
        let daemon = FakeDaemon::default();
        daemon.peers.lock().push(other.clone());
        let outcome = bare_host(&daemon, tailnet).admit(&registration, false);
        assert_eq!(outcome.state, state, "a name taken while the user decided");
        assert!(outcome.message.is_some());
        assert_eq!(*daemon.peers.lock(), std::slice::from_ref(&other));
    }
}

/// Another `thurm pair` adds the name after this one looked.
#[test]
fn a_key_added_meanwhile_is_not_replaced() {
    let home = Home::new();
    let phone = Phone::new();
    let registration = Registration::parse(&phone.registration("iPhone")).unwrap();
    let other = key_line(&device_key(), "iPhone");
    let daemon = FakeDaemon::default();
    let (dir, line) = (home.0.clone(), other.clone());
    *daemon.meanwhile.lock() = Some(Box::new(move || write_keys(&dir, &line)));
    let outcome = home.host(&daemon).admit(&registration, false);
    assert_eq!(outcome.state, HostState::Failed);
    let why = outcome.message.unwrap();
    assert!(why.contains("Another device named iPhone"), "{why}");
    assert!(!outcome.added.any());
    assert_eq!(home.keys(), other);
    assert!(daemon.peers.lock().is_empty());
    assert!(daemon.revoked.lock().is_empty());
}

/// Its own entry would stay when the user takes the phone out of the config file.
#[test]
fn a_peer_from_the_config_file_gets_no_second_entry() {
    let phone = Phone::new();
    let registration = Registration::parse(&phone.registration("iPhone")).unwrap();
    let daemon = FakeDaemon {
        fixed: vec![phone.peer("iPhone")],
        ..Default::default()
    };
    let outcome = bare_host(&daemon, false).admit(&registration, false);
    assert_eq!(outcome.state, HostState::Added);
    assert_eq!(outcome.routes, ["Iroh"]);
    assert!(outcome.added.earlier && !outcome.added.any());
    assert!(daemon.peers.lock().is_empty());
}

#[test]
fn a_phone_gets_the_address_the_host_has_now() {
    let session = Session::start(|_, _| {});
    let ticket = session.ticket(0);
    let iroh = PairingIroh {
        endpoint_id: "ab".repeat(32),
        relay_url: Some("https://relay.example".into()),
    };
    session.moves(Some(iroh.clone()));
    let link = Phone::new().scan(&session, &ticket);
    let payload = serde_json::to_value(PairingPayload {
        iroh: Some(iroh),
        ..payload()
    });
    assert_eq!(
        link.hears(),
        HostMessage::Ready {
            payload: Some(payload.unwrap())
        }
    );
}

/// The phone is added on the routes it was given.
#[test]
fn iroh_can_come_and_go_next_to_another_route() {
    let without = || PairingPayload {
        iroh: None,
        ..payload()
    };
    for comes in [true, false] {
        let first = if comes { without() } else { payload() };
        let mut session = Session::on(PairHostConfig::default(), (120, 40), first, true, |_, _| {});
        session.sees("Waiting for your iPhone or iPad.");
        session.moves(if comes { payload().iroh } else { None });
        session.sees(if comes {
            "It connects over Iroh and SSH."
        } else {
            "It connects over SSH."
        });
        session.pty.resize(80, 20);
        let phone = Phone::new();
        let link = phone.scan(&session, &session.ticket(0));
        let now = if comes { payload() } else { without() };
        assert_eq!(
            link.hears(),
            HostMessage::Ready {
                payload: Some(serde_json::to_value(now).unwrap())
            }
        );
        assert!(link.phone.register(phone.registration("iPhone"), false));
        assert_eq!(link.hears(), HostMessage::WaitingForApproval);
        session.sees("[y/N] ");
        session.types("y\n");
        assert_eq!(link.done().state, HostState::Added);
        let routes = allowed(session.ends()).1.routes;
        if comes {
            assert_eq!(routes, ["Iroh", "SSH"]);
            assert_eq!(*session.daemon.peers.lock(), [phone.peer("iPhone")]);
        } else {
            assert_eq!(routes, ["SSH"]);
            assert!(session.daemon.peers.lock().is_empty());
        }
    }
}

/// `asked`: the question is already there when the last route goes away.
#[test]
fn with_no_route_nobody_is_added_until_one_is_back() {
    for asked in [false, true] {
        let mut session = Session::on(
            PairHostConfig::default(),
            (80, 20),
            payload(),
            false,
            |_, _| {},
        );
        let ticket = session.ticket(0);
        let phone = Phone::new();
        let link = if asked {
            let link = phone.scan(&session, &ticket);
            link.asks(phone.registration("iPhone"), false);
            session.sees("[y/N] ");
            session.moves(None);
            link
        } else {
            session.moves(None);
            let link = phone.scan(&session, &ticket);
            assert_eq!(link.hears(), ready());
            assert!(link.phone.register(phone.registration("iPhone"), false));
            link
        };
        session.sees("No phone can reach this host right now");
        session.types("y\n");
        std::thread::sleep(Duration::from_millis(300));
        let text = session.pty.text();
        let frame = text.split(CLEAR).last().unwrap();
        assert!(frame.starts_with("No phone can reach"), "{frame}");
        session.nothing_changed();

        // The same connection goes on, without another scan.
        session.moves(payload().iroh);
        assert_eq!(link.hears(), HostMessage::WaitingForApproval);
        until("the question", || {
            let text = session.pty.text();
            let frame = text.split(CLEAR).last()?;
            frame.contains("[y/N] ").then_some(())
        });
        session.nothing_changed();
        session.types("y\n");
        assert_eq!(link.done().state, HostState::Added);
        assert_eq!(allowed(session.ends()).1.routes, ["Iroh"]);
    }
}

/// Saving a peer again can stop the listener that served it.
#[test]
fn a_retry_that_stops_iroh_is_not_a_working_route() {
    let phone = Phone::new();
    let registration = Registration::parse(&phone.registration("iPhone")).unwrap();
    let daemon = FakeDaemon::default();
    daemon.fails_late.store(true, Ordering::Relaxed);
    daemon.stops_on_retry.store(true, Ordering::Relaxed);
    let outcome = bare_host(&daemon, false).admit(&registration, false);
    assert_eq!(outcome.state, HostState::Manual);
    assert_eq!(outcome.routes, [""; 0]);
    assert!(outcome.added.peer.is_some());
    let message = outcome.message.unwrap();
    for part in ["thurm iroh status", "not confirmed"] {
        assert!(message.contains(part), "{message}");
    }
}

#[test]
fn a_second_device_ends_it_for_both() {
    let mut session = Session::start(|_, _| {});
    let ticket = session.ticket(0);
    let (one, two) = (Phone::new(), Phone::new());
    let link = one.scan(&session, &ticket);
    link.asks(one.registration("iPhone"), false);
    let _other = two.scan(&session, &ticket);
    let End::Failed(why) = session.ends() else {
        panic!("it must fail")
    };
    assert!(why.contains("Two devices"), "{why}");
    session.nothing_changed();
}

#[test]
fn a_second_device_after_allow_offers_to_remove_the_first() {
    for (answer, removed) in [("y\n", true), ("\n", false)] {
        let mut session = Session::start(|_, _| {});
        let ticket = session.ticket(0);
        let (one, two) = (Phone::new(), Phone::new());
        let link = one.scan(&session, &ticket);
        link.asks(one.registration("iPhone"), false);
        session.sees("[y/N] ");
        session.types("y\n");
        link.done();
        let _other = two.scan(&session, &ticket);
        session.sees("Another device scanned this code too.");
        session.sees("Remove iPhone? [y/N] ");
        assert!(!session.authorized_keys().is_empty());
        session.types(answer);
        match session.ends() {
            End::Removed {
                device,
                earlier,
                result,
            } if removed => {
                assert_eq!(
                    (device.as_str(), earlier, result),
                    ("iPhone", false, Ok(()))
                );
                assert_eq!(session.authorized_keys(), "");
                assert!(session.daemon.peers.lock().is_empty());
            }
            End::Allowed { .. } if !removed => {
                assert_eq!(session.authorized_keys(), key_line(&one.key, "iPhone"));
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn a_second_device_does_not_cost_a_known_phone_its_access() {
    let phone = Phone::new();
    let mut session = Session::start(|home, daemon| {
        write_keys(home, &key_line(&phone.key, "iPhone"));
        daemon.peers.lock().push(phone.peer("iPhone"));
    });
    let ticket = session.ticket(0);
    let link = phone.scan(&session, &ticket);
    link.asks(phone.registration("iPhone"), false);
    session.sees("[y/N] ");
    session.types("y\n");
    link.done();
    let _other = Phone::new().scan(&session, &ticket);
    let (_, outcome) = allowed(session.ends());
    let notes = outcome.notes.join("\n");
    assert!(notes.contains("no new access"), "{notes}");
    assert!(!session.pty.text().contains("Remove "));
    assert_eq!(session.authorized_keys(), key_line(&phone.key, "iPhone"));
    assert_eq!(*session.daemon.peers.lock(), [phone.peer("iPhone")]);
    assert!(session.daemon.revoked.lock().is_empty());
}

/// The phone's connection drops and it dials again with the same code.
#[test]
fn a_phone_that_comes_back_does_not_flash_the_code() {
    let mut session = Session::start(|_, _| {});
    let ticket = session.ticket(0);
    let phone = Phone::new();
    let first = phone.scan(&session, &ticket);
    first.asks(phone.registration("iPhone"), false);
    session.sees("[y/N] ");
    let again = phone.scan(&session, &ticket);
    again.asks(phone.registration("iPhone"), false);
    until("the second question", || {
        (session.pty.text().matches("[y/N] ").count() == 2).then_some(())
    });
    assert_eq!(session.links().len(), 1);
    assert!(!session.pty.text().contains("The phone left"));
    session.types("y\n");
    assert_eq!(again.done().state, HostState::Added);
    allowed(session.ends());
}

#[test]
fn a_registration_must_be_one_device() {
    let key = device_key();
    let id = "ab".repeat(32);
    let ssh = |name: &str| format!("{key} thurm-ios:{name}");
    let iroh = |name: &str| format!("thurm-iroh:{id} {name}");
    let both = Registration::parse(&format!("{}\n{}\n", ssh("iPhone"), iroh("iPhone"))).unwrap();
    assert_eq!(both.device, "iPhone");
    assert_eq!(both.peer.as_deref(), Some(id.as_str()));
    assert!(both.key.is_some());
    assert!(Registration::parse(&ssh("iPhone")).unwrap().peer.is_none());
    assert!(Registration::parse(&iroh("iPhone")).unwrap().key.is_none());
    for bad in [
        String::new(),
        "hello".into(),
        format!("{}\n{}", ssh("iPhone"), iroh("iPad")),
        format!("{}\n{}", ssh("iPhone"), ssh("iPhone")),
        format!("{}\n{}", iroh("iPhone"), iroh("iPhone")),
        format!("{}\nssh-ed25519 AAAA x", ssh("iPhone")),
        iroh("i Phone"),
        iroh("iPhone\u{202e}"),
        iroh("iPh\u{43e}ne"),
        format!("thurm-iroh:{} iPhone", "0".repeat(64)),
    ] {
        assert_eq!(Registration::parse(&bad), None, "{bad:?}");
    }
}
