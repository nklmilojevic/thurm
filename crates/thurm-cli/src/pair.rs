//! `thurm pair`: the phone's pairing code made on the host itself, the same `thurm://pair?d=` link
//! the Mac's Pair iPhone sheet makes, with this host alone and every route it has.
//!
//! In a terminal the code also carries a one-scan pairing endpoint (`live`): the phone asks to be
//! added, and the user allows it here. Elsewhere the code is printed without it, with what to do
//! by hand.

mod admit;
mod live;
mod term;

use std::io::{IsTerminal as _, Read as _};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs as _, UdpSocket};
use std::os::fd::AsFd as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use base64::Engine as _;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use sha2::Digest as _;
use thurm_client::Client;
use thurm_config::Config;
use thurm_iroh::pair::{HostState, PairHost, PairHostConfig};
use thurm_proto::tailnet::{HttpsState, TailscaleState};
use thurm_proto::{IrohStatus, Request, Response, TailscaleStatus};
use thurm_remote::pairing::{PairingIroh, PairingPayload, PairingTailnet, PendingPushRevokes};

use admit::{Host, iroh_status};
use live::{End, Live, TAILSCALE_STAYS};
use term::Qr;

const DAEMON_TIMEOUT: Duration = Duration::from_secs(15);
const SSHD_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a daemon that just started may take to find its Iroh relay.
const RELAY_WAIT: Duration = Duration::from_secs(8);
const IROH_REFRESH: Duration = Duration::from_secs(3);
/// Short, since the end of the command waits for a refresh that is under way.
const IROH_REFRESH_TIMEOUT: Duration = Duration::from_secs(2);

pub fn run(
    c: &Client,
    name: Option<String>,
    address: Option<&str>,
    link_only: bool,
    json: bool,
) -> super::R {
    let config =
        Config::load().map_err(|e| format!("could not read the config, for the relays: {e}"))?;
    let address = address.map(parse_address).transpose()?;
    let tailscale = match c.request_timeout(Request::TailscaleStatus, Some(DAEMON_TIMEOUT)) {
        Ok(Response::TailscaleStatus(status)) => Ok(status),
        Ok(_) => Err("Tailscale: the daemon gave no status.".to_owned()),
        Err(e) => Err(format!("Tailscale: the daemon gave no status ({e}).")),
    };
    let ssh = ssh_route(address.as_ref(), Path::new("/etc/ssh"));
    if let (Some(_), Err(why)) = (&address, &ssh) {
        return Err(why.clone().into());
    }
    let discovery = config.iroh_listen.discovery;
    let iroh_on = config.iroh_listen.enabled;
    let iroh = |timeout| iroh_status(c.request_timeout(Request::IrohStatus, Some(timeout)));
    let mut routes = Routes::new(
        tailscale.as_ref().map_err(Clone::clone).and_then(tailnet),
        iroh_route(|| iroh(DAEMON_TIMEOUT), iroh_on, discovery, RELAY_WAIT),
        ssh,
    )?;
    let name = match (name, &tailscale) {
        (Some(name), _) => name,
        (None, Ok(status)) if routes.tailnet.is_some() => status.hostname.clone(),
        _ => host_name().ok_or("could not tell this machine's name: give one with --name")?,
    };
    let user = user_name().ok_or("could not tell this user's name")?;
    let (sync_key, daemon_id) = sync_identity(c);
    let mut payload = PairingPayload {
        relay: non_empty(config.push.relay.clone()).filter(|_| config.push.enabled),
        code: non_empty(config.push.code.clone())
            .filter(|_| config.push.enabled && !config.push.relay.is_empty()),
        sync_key,
        daemon_id,
        ..routes.payload(&name, &user)
    };

    if json {
        let out = serde_json::json!({ "link": payload.to_link()?, "payload": payload });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(ExitCode::SUCCESS);
    }
    if link_only {
        println!("{}", payload.to_link()?);
        return Ok(ExitCode::SUCCESS);
    }
    let (stdin, stdout) = (std::io::stdin(), std::io::stdout());
    let interactive = stdin.is_terminal()
        && stdout.is_terminal()
        && std::env::var_os("TERM").is_some_and(|t| t != "dumb");
    if !interactive {
        print_code(&payload, &routes)?;
        return Ok(ExitCode::SUCCESS);
    }

    let stop = Arc::new(AtomicBool::new(false));
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        signal_hook::flag::register(signal, stop.clone())?;
    }
    let pairing = PairHost::start(PairHostConfig {
        relay_url: config.iroh_listen.relay_url.clone(),
        ..Default::default()
    });
    let end = match &pairing {
        Ok((pairing, events)) => {
            let host = Host {
                name,
                tailnet: routes.tailnet.is_some(),
                iroh: routes.iroh.is_some(),
                ssh: routes.ssh.is_some(),
                daemon: c,
                home: home().ok_or("could not find the home directory")?,
                pending: PendingPushRevokes::default(),
            };
            let (changed, moved) = crossbeam_channel::unbounded();
            let (running, ended) = crossbeam_channel::bounded(0);
            std::thread::scope(|scope| {
                // Dropped when pairing ends, which ends the thread.
                let _running: Sender<()> = running;
                let (read, known) = (|| iroh(IROH_REFRESH_TIMEOUT), routes.iroh.clone());
                scope.spawn(move || {
                    watch_iroh(read, discovery, known, IROH_REFRESH, &changed, &ended);
                });
                Live {
                    pairing,
                    events,
                    host,
                    payload: payload.clone(),
                    moved: &moved,
                    reach: &|iroh| format!("It connects over {}.", routes.describe(&user, iroh)),
                    stop: &stop,
                    color: color(),
                    relay_refused: false,
                }
                .run(stdin.as_fd(), stdout.as_fd())
            })?
        }
        Err(_) => End::Offline { refused: false },
    };
    let code = match end {
        End::Allowed { device, outcome } => {
            println!("{}", outcome.summary(&device));
            for note in &outcome.notes {
                println!("{note}");
            }
            ExitCode::from(u8::from(outcome.state == HostState::Failed))
        }
        End::Removed {
            device,
            earlier,
            result,
        } => {
            match result {
                Ok(()) if earlier => println!(
                    "What this pairing added for {device} was removed. The access it had before stays."
                ),
                Ok(()) => println!("{device} was removed. Run `thurm pair` for a new code."),
                Err(why) => eprintln!("thurm: {device} was not removed completely: {why}"),
            }
            if routes.tailnet.is_some() {
                println!("{TAILSCALE_STAYS}");
            }
            ExitCode::FAILURE
        }
        End::Declined { device } => {
            println!("{device} was not allowed. Nothing was changed.");
            ExitCode::FAILURE
        }
        End::Failed(why) => {
            eprintln!("thurm: {why}");
            ExitCode::FAILURE
        }
        End::Cancelled => {
            println!("Pairing cancelled. Nothing was changed.");
            ExitCode::from(130)
        }
        End::Offline { refused } => {
            let why = if refused {
                "Your relay does not let pairing in, and Iroh's public relays do not answer"
            } else {
                "The pairing relay does not answer"
            };
            match iroh_route(|| iroh(DAEMON_TIMEOUT), iroh_on, discovery, Duration::ZERO) {
                Err(iroh) if routes.tailnet.is_none() && routes.ssh.is_none() => {
                    return Err(
                        format!("a phone cannot reach this host right now. {iroh} {why}.").into(),
                    );
                }
                now => routes.iroh = now.ok(),
            }
            payload.iroh = routes.iroh.clone();
            println!("{why}, so this code needs a step by hand.\n");
            print_code(&payload, &routes)?;
            ExitCode::SUCCESS
        }
    };
    Ok(code)
}

/// Prints the code without a pairing endpoint, and how to add the phone by hand.
fn print_code(payload: &PairingPayload, routes: &Routes) -> Result<(), Box<dyn std::error::Error>> {
    let link = payload.to_link()?;
    let qr = Qr::new(&link, color())?;
    let stdout = std::io::stdout();
    let too_small = stdout
        .is_terminal()
        .then(|| term::size(stdout.as_fd()))
        .flatten()
        .filter(|size| !qr.fits(*size, &[]));
    if too_small.is_some() {
        println!(
            "This window is too small for the QR code, which needs {} columns and {} rows. Enlarge the window or make its text smaller and run this again, or open this link on your iPhone or iPad:",
            qr.cols, qr.rows
        );
    } else {
        print!("{}", qr.text);
        println!("Scan this with the Thurm app (+), or paste the link:");
    }
    println!("{link}");
    for line in routes.by_hand(&payload.user) {
        println!("{line}");
    }
    Ok(())
}

/// The ways the phone can reach this host. At least one is there.
#[derive(Debug, Default)]
struct Routes {
    tailnet: Option<Tailnet>,
    iroh: Option<PairingIroh>,
    ssh: Option<SshRoute>,
}

impl Routes {
    /// Fails when there is none, with how to turn each on.
    fn new(
        tailnet: Result<Tailnet, String>,
        iroh: Result<PairingIroh, String>,
        ssh: Result<SshRoute, String>,
    ) -> Result<Self, String> {
        match (tailnet, iroh, ssh) {
            (Err(tailnet), Err(iroh), Err(ssh)) => Err(format!(
                "a phone cannot reach this host yet. Turn on one of these:\n  {tailnet}\n  {iroh}\n  {ssh}"
            )),
            (tailnet, iroh, ssh) => Ok(Self {
                tailnet: tailnet.ok(),
                iroh: iroh.ok(),
                ssh: ssh.ok(),
            }),
        }
    }

    fn payload(&self, name: &str, user: &str) -> PairingPayload {
        let (host, port, host_keys) = match (&self.ssh, &self.tailnet) {
            (Some(ssh), _) => (ssh.host.clone(), ssh.port, ssh.host_keys.clone()),
            (None, Some(tailnet)) => (tailnet.host.clone(), 22, Vec::new()),
            (None, None) => (name.to_owned(), 22, Vec::new()),
        };
        let tailnet = self.tailnet.as_ref();
        PairingPayload {
            v: 1,
            name: name.to_owned(),
            host,
            port,
            user: user.to_owned(),
            host_keys,
            tailnet: tailnet
                .and_then(|t| t.wss.clone())
                .map(|url| PairingTailnet { url }),
            tailnet_plain: tailnet.map(|t| t.plain.clone()).unwrap_or_default(),
            iroh: self.iroh.clone(),
            relay: None,
            code: None,
            remotes: Vec::new(),
            sync_key: None,
            daemon_id: None,
            pair: None,
        }
    }

    fn describe(&self, user: &str, iroh: bool) -> String {
        let mut names = Vec::new();
        if self.tailnet.is_some() {
            names.push("Tailscale".to_owned());
        }
        if iroh {
            names.push("Iroh".to_owned());
        }
        if let Some(ssh) = &self.ssh {
            names.push(format!("SSH ({})", ssh.target(user)));
        }
        list(&names)
    }

    /// What each route needs from the user when the phone cannot ask to be added.
    fn by_hand(&self, user: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(t) = &self.tailnet {
            let urls: Vec<&str> = t.wss.iter().chain(&t.plain).map(String::as_str).collect();
            out.push(format!(
                "Tailscale: the phone connects to {} and needs Tailscale (Tailscale in Thurm, the Tailscale app, or your headscale client), signed in as {}.",
                urls.join(", "),
                t.account
                    .as_deref()
                    .unwrap_or("the account that signed this host in"),
            ));
        }
        if self.iroh.is_some() {
            out.push(
                "Iroh: the app shows a line `thurm-iroh:ID NAME`. Run `thurm iroh authorize NAME ID` here."
                    .into(),
            );
        }
        if let Some(ssh) = &self.ssh {
            out.push(format!(
                "SSH: the phone connects to {}. The app shows a key line. Add it to ~/.ssh/authorized_keys here, with `{} ` in front.",
                ssh.target(user),
                thurm_remote::pairing::KEY_OPTIONS,
            ));
        }
        out
    }
}

/// `a`, `a and b`, or `a, b and c`.
fn list<S: AsRef<str>>(items: &[S]) -> String {
    let items: Vec<&str> = items.iter().map(AsRef::as_ref).collect();
    match items.split_last() {
        Some((last, [])) => (*last).to_owned(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// `wss` once HTTPS is ready, and the plain tailnet endpoints (`ws://`), IP literals first.
#[derive(Debug, Default)]
struct Tailnet {
    host: String,
    wss: Option<String>,
    plain: Vec<String>,
    account: Option<String>,
}

fn tailnet(s: &TailscaleStatus) -> Result<Tailnet, String> {
    match s.state {
        TailscaleState::Running => {}
        TailscaleState::Off | TailscaleState::Stopped => {
            return Err("Tailscale: run `thurm tailscale on`.".into());
        }
        TailscaleState::NeedsLogin => {
            return Err(
                "Tailscale: sign this host in with the link `thurm tailscale status` shows.".into(),
            );
        }
        _ => {
            return Err(
                "Tailscale: it is not running yet, and `thurm tailscale status` says why.".into(),
            );
        }
    }
    let wss = match (&s.https.state, &s.url) {
        (HttpsState::Ready, Some(url)) => Some(url.clone()),
        _ => None,
    };
    let plain = plain_urls(s);
    let Some(first) = wss.as_ref().or(plain.first()) else {
        return Err(
            "Tailscale: HTTPS is not ready (`thurm tailscale status` says why), so wait for it, or set \
             `tailscale.plain_listen` (e.g. \":7297\") or `tailscale.host_listen` for a tailnet without \
             HTTPS."
                .into(),
        );
    };
    let host = match &s.dns_name {
        Some(dns) if !dns.is_empty() => dns.trim_end_matches('.').to_owned(),
        _ => ws_host(first).to_owned(),
    };
    Ok(Tailnet {
        host,
        wss,
        plain,
        account: s.account.as_ref().map(|a| a.login_name.clone()),
    })
}

/// The plain endpoints of the node and of this host's own Tailscale, each once, IPv4 literals
/// first, then IPv6, then names.
fn plain_urls(s: &TailscaleStatus) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for url in s.node_urls.iter().chain(&s.host_urls) {
        if url.starts_with("ws://") && !urls.contains(url) {
            urls.push(url.clone());
        }
    }
    // IPv4 literals, then IPv6, then names; a stable sort keeps each group in its order.
    urls.sort_by_key(|url| match ws_host(url).parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(_)) => 0,
        Ok(std::net::IpAddr::V6(_)) => 1,
        Err(_) => 2,
    });
    urls
}

/// The host of a `ws://` or `wss://` address, without its port or path (an IPv6 literal without
/// its brackets).
fn ws_host(url: &str) -> &str {
    let rest = url.trim_start_matches("wss://").trim_start_matches("ws://");
    if let Some(v6) = rest.strip_prefix('[') {
        return v6.split(']').next().unwrap_or_default();
    }
    rest.split(['/', ':']).next().unwrap_or_default()
}

/// The host's Iroh address, or why a phone cannot use one. Without discovery a phone finds the host
/// only through its relay.
fn iroh_address(status: &IrohStatus, discovery: bool) -> Result<PairingIroh, String> {
    let address = PairingIroh::from_status(status).ok_or_else(|| match &status.error {
        Some(e) if status.enabled => format!("Iroh: it is on but does not run: {e}."),
        _ if status.enabled => {
            "Iroh: it is starting, and `thurm iroh status` says when it runs.".into()
        }
        _ => "Iroh: run `thurm iroh enable`.".into(),
    })?;
    if !discovery && address.relay_url.is_none() {
        return Err("Iroh: it is on but has no relay yet, which a phone needs while `iroh.listen.discovery` is off. Run this again once `thurm iroh status` shows a relay.".into());
    }
    Ok(address)
}

/// Waits up to `wait` for a listener that is on to have an address. `on` is what the config says: a
/// daemon this command just started reports the listener as off, then as starting.
fn iroh_route(
    read: impl Fn() -> Result<IrohStatus, String>,
    on: bool,
    discovery: bool,
    wait: Duration,
) -> Result<PairingIroh, String> {
    let until = Instant::now() + wait;
    loop {
        let status = read().map_err(|e| format!("Iroh: the daemon gave no status ({e})."))?;
        match iroh_address(&status, discovery) {
            Err(_)
                if (on || status.enabled) && status.error.is_none() && Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(200));
            }
            address => return address,
        }
    }
}

/// Sends the host's Iroh address each time it changes from `known`, or goes away, until `ended`
/// disconnects. A daemon that does not answer changes nothing.
fn watch_iroh(
    read: impl Fn() -> Result<IrohStatus, String>,
    discovery: bool,
    mut known: Option<PairingIroh>,
    every: Duration,
    changed: &Sender<Option<PairingIroh>>,
    ended: &Receiver<()>,
) {
    while ended.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
        if let Ok(status) = read() {
            let now = iroh_address(&status, discovery).ok();
            if now != known {
                known.clone_from(&now);
                let _ = changed.send(now);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SshRoute {
    host: String,
    port: u16,
    /// `SHA256:` fingerprints.
    host_keys: Vec<String>,
}

impl SshRoute {
    fn target(&self, user: &str) -> String {
        match self.port {
            22 => format!("{user}@{}", self.host),
            port => format!("{user}@{}, port {port}", self.host),
        }
    }
}

/// `address`, or this machine's address on its default network, when an SSH server answers.
fn ssh_route(address: Option<&(String, u16)>, key_dir: &Path) -> Result<SshRoute, String> {
    let turn_on = if cfg!(target_os = "macos") {
        "turn on Remote Login in System Settings > General > Sharing"
    } else {
        "start the SSH server"
    };
    let (host, port) = match address {
        Some(address) => address.clone(),
        None => (
            default_address()
                .ok_or(
                    "SSH: this machine has no network address, so give one with `thurm pair --address HOST`.",
                )?
                .to_string(),
            22,
        ),
    };
    let answers = match probe(&host, port) {
        Probe::Ssh => true,
        Probe::Other => false,
        // A public address may not lead back here from inside its own network.
        Probe::Unreachable => {
            address.is_some()
                && [port, 22]
                    .iter()
                    .any(|p| probe("127.0.0.1", *p) == Probe::Ssh)
        }
    };
    if !answers {
        return Err(format!(
            "SSH: {turn_on} (none answers at {host} port {port}), or give its address with `thurm pair --address HOST:PORT`."
        ));
    }
    let host_keys = host_keys(key_dir);
    if host_keys.is_empty() {
        return Err(format!(
            "SSH: the phone checks this host's keys, so put the public ones in {}.",
            key_dir.display()
        ));
    }
    Ok(SshRoute {
        host,
        port,
        host_keys,
    })
}

/// `HOST`, `HOST:PORT`, `[V6]:PORT` or a bare IPv6 address.
fn parse_address(text: &str) -> Result<(String, u16), String> {
    let invalid = || format!("{text:?} is not an address: give HOST or HOST:PORT");
    let (host, port) = if text.parse::<IpAddr>().is_ok() {
        (text, None)
    } else if let Some(rest) = text.strip_prefix('[') {
        let (host, port) = rest.split_once(']').ok_or_else(invalid)?;
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(invalid());
        }
        match port {
            "" => (host, None),
            _ => (host, Some(port.strip_prefix(':').ok_or_else(invalid)?)),
        }
    } else {
        match text.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (text, None),
        }
    };
    let port = match port {
        Some(port) => port.parse().ok().filter(|p| *p != 0).ok_or_else(invalid)?,
        None => 22,
    };
    let valid = |c: char| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '%');
    if host.is_empty() || host.starts_with('-') || !host.chars().all(valid) {
        return Err(invalid());
    }
    Ok((host.to_owned(), port))
}

/// The address this machine uses on its default route. Connecting a UDP socket sends nothing.
fn default_address() -> Option<IpAddr> {
    [("0.0.0.0:0", "192.0.2.1:9"), ("[::]:0", "[2001:db8::1]:9")]
        .into_iter()
        .find_map(|(bind, to)| {
            let socket = UdpSocket::bind(bind).ok()?;
            socket.connect(to).ok()?;
            Some(socket.local_addr().ok()?.ip())
                .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Probe {
    Unreachable,
    /// Something that is not an SSH server.
    Other,
    Ssh,
}

/// What answers at the addresses of `host`, an SSH server if any does.
fn probe(host: &str, port: u16) -> Probe {
    let greets = |mut stream: &TcpStream| {
        stream.set_read_timeout(Some(SSHD_TIMEOUT)).ok()?;
        let mut start = [0u8; 4];
        stream.read_exact(&mut start).ok()?;
        (&start == b"SSH-").then_some(())
    };
    let probe = |addr: SocketAddr| match TcpStream::connect_timeout(&addr, SSHD_TIMEOUT) {
        Err(_) => Probe::Unreachable,
        Ok(stream) if greets(&stream).is_some() => Probe::Ssh,
        Ok(_) => Probe::Other,
    };
    let mut best = Probe::Unreachable;
    for addr in (host, port).to_socket_addrs().into_iter().flatten() {
        best = best.max(probe(addr));
        if best == Probe::Ssh {
            break;
        }
    }
    best
}

/// The fingerprints of the host keys sshd uses by default.
fn host_keys(dir: &Path) -> Vec<String> {
    ["ed25519", "ecdsa", "rsa"]
        .iter()
        .filter_map(|kind| {
            let line =
                std::fs::read_to_string(dir.join(format!("ssh_host_{kind}_key.pub"))).ok()?;
            let blob = base64::engine::general_purpose::STANDARD
                .decode(line.split_whitespace().nth(1)?)
                .ok()?;
            Some(format!(
                "SHA256:{}",
                base64::engine::general_purpose::STANDARD_NO_PAD.encode(sha2::Sha256::digest(blob))
            ))
        })
        .collect()
}

/// The host book's signing key and the daemon's id.
fn sync_identity(c: &Client) -> (Option<String>, Option<String>) {
    let (mut sync_key, mut daemon_id) = (None, None);
    if c.has_capability(thurm_proto::CAP_HOST_BOOK_SYNC)
        && let Ok(Response::HostBook(book)) =
            c.request_timeout(Request::HostBookGet, Some(DAEMON_TIMEOUT))
    {
        sync_key = non_empty(book.signing_pubkey);
        daemon_id = non_empty(book.book_id);
    }
    if daemon_id.is_none()
        && c.has_capability(thurm_proto::CAP_DAEMON_ID)
        && let Ok(Response::Text(id)) = c.request_timeout(Request::DaemonId, Some(DAEMON_TIMEOUT))
    {
        daemon_id = non_empty(id);
    }
    (sync_key, daemon_id)
}

fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

fn color() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

/// The home directory, as the scripts that edit `authorized_keys` find it.
fn home() -> Option<PathBuf> {
    ["THURM_HOME", "HOME"]
        .iter()
        .find_map(|var| std::env::var_os(var).filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

/// This machine's name without its domain.
fn host_name() -> Option<String> {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } != 0 {
        return None;
    }
    let name = std::ffi::CStr::from_bytes_until_nul(&buf)
        .ok()?
        .to_str()
        .ok()?;
    non_empty(name.split('.').next()?.to_owned())
}

fn user_name() -> Option<String> {
    if let Ok(u) = std::env::var("USER")
        && !u.is_empty()
    {
        return Some(u);
    }
    let uid = unsafe { libc::getuid() };
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let mut buf_len = 4096usize;
    loop {
        let mut buf = vec![0u8; buf_len];
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 1024 * 1024 {
            buf_len *= 2;
            continue;
        }
        if rc != 0 || result.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        return unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
            .to_str()
            .ok()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use thurm_proto::tailnet::TailscaleHttps;

    fn serving() -> TailscaleStatus {
        TailscaleStatus {
            state: TailscaleState::Running,
            hostname: "bastion".into(),
            dns_name: Some("bastion.tail1234.ts.net.".into()),
            url: Some("wss://bastion.tail1234.ts.net/v1/connect".into()),
            https: TailscaleHttps {
                state: HttpsState::Ready,
                error: None,
            },
            ..Default::default()
        }
    }

    fn ssh() -> SshRoute {
        SshRoute {
            host: "192.168.1.5".into(),
            port: 2222,
            host_keys: vec!["SHA256:abc".into()],
        }
    }

    fn iroh() -> PairingIroh {
        PairingIroh {
            endpoint_id: "ab".repeat(32),
            relay_url: None,
        }
    }

    /// A server on loopback that greets like `greeting`.
    fn server(greeting: &'static [u8]) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.write_all(greeting);
            }
        });
        port
    }

    #[test]
    fn tailscale_counts_only_once_serving_https_or_plain() {
        assert_eq!(
            tailnet(&serving()).unwrap().wss.as_deref(),
            Some("wss://bastion.tail1234.ts.net/v1/connect")
        );
        let mut provisioning = serving();
        provisioning.https.state = HttpsState::Provisioning;
        let err = tailnet(&provisioning).unwrap_err();
        assert!(err.contains("HTTPS"), "{err}");
        assert!(err.contains("tailscale.plain_listen"), "{err}");
        assert!(err.contains("tailscale.host_listen"), "{err}");
        let off = tailnet(&TailscaleStatus::default()).unwrap_err();
        assert!(off.contains("thurm tailscale on"), "{off}");
        let login = tailnet(&TailscaleStatus {
            state: TailscaleState::NeedsLogin,
            ..Default::default()
        });
        assert!(login.unwrap_err().contains("sign"));
    }

    fn running(relay: Option<&str>) -> IrohStatus {
        IrohStatus {
            enabled: true,
            running: true,
            endpoint_id: Some("ab".repeat(32)),
            relay_url: relay.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn iroh_without_discovery_needs_its_relay() {
        let wait = Duration::from_millis(500);
        let none = || Ok(running(None));
        assert!(
            iroh_route(none, true, true, wait).is_ok(),
            "discovery finds it"
        );
        let err = iroh_route(none, true, false, wait).unwrap_err();
        assert!(err.contains("no relay yet"), "{err}");

        // A daemon that was just started: off, starting, running.
        let asked = std::cell::Cell::new(0);
        let started = || {
            asked.set(asked.get() + 1);
            Ok(match asked.get() {
                1 => IrohStatus::default(),
                2 => IrohStatus {
                    enabled: true,
                    ..Default::default()
                },
                _ => running(None),
            })
        };
        assert!(iroh_route(started, true, true, Duration::from_secs(10)).is_ok());

        // Off, or failed: nothing to wait for.
        let begun = Instant::now();
        let long = Duration::from_secs(60);
        assert!(iroh_route(|| Ok(IrohStatus::default()), false, true, long).is_err());
        let failed = || {
            Ok(IrohStatus {
                enabled: true,
                error: Some("no key".into()),
                ..Default::default()
            })
        };
        assert!(
            iroh_route(failed, true, true, long)
                .unwrap_err()
                .contains("no key")
        );
        assert!(begun.elapsed() < Duration::from_secs(5));

        let asked = std::cell::Cell::new(0);
        let late = || {
            asked.set(asked.get() + 1);
            Ok(running(
                (asked.get() > 1).then_some("https://relay.example"),
            ))
        };
        let route = iroh_route(late, true, false, Duration::from_secs(10)).unwrap();
        assert!(route.relay_url.is_some());
    }

    #[test]
    fn each_change_of_the_address_is_passed_on_once() {
        let status = parking_lot::Mutex::new(Ok(running(None)));
        let (changed, moved) = crossbeam_channel::unbounded();
        let (open, ended) = crossbeam_channel::bounded::<()>(0);
        std::thread::scope(|scope| {
            let _open = open;
            let every = Duration::from_millis(10);
            let read = || status.lock().clone();
            scope.spawn(move || watch_iroh(read, false, None, every, &changed, &ended));
            let quiet = || assert!(moved.recv_timeout(every * 10).is_err());
            quiet();
            for relay in [
                Some("https://one.example/"),
                Some("https://two.example/"),
                None,
            ] {
                *status.lock() = Ok(running(relay));
                let now = moved.recv_timeout(Duration::from_secs(10)).unwrap();
                assert_eq!(now.and_then(|a| a.relay_url).as_deref(), relay);
                *status.lock() = Err("no answer".into());
                quiet();
                *status.lock() = Ok(running(relay));
                quiet();
            }
        });
    }

    #[test]
    fn no_route_at_all_says_how_to_turn_on_each() {
        let none = |what: &str| format!("{what}.");
        let err =
            Routes::new(Err(none("Tailscale")), Err(none("Iroh")), Err(none("SSH"))).unwrap_err();
        assert_eq!(err.lines().count(), 4, "{err}");
        for route in ["Tailscale.", "Iroh.", "SSH."] {
            assert!(err.contains(route), "{err}");
        }
        assert!(Routes::new(Err(none("Tailscale")), Ok(iroh()), Err(none("SSH"))).is_ok());
    }

    #[test]
    fn plain_routes_pair_without_https() {
        let s = TailscaleStatus {
            https: TailscaleHttps {
                state: HttpsState::CertsOff,
                error: None,
            },
            url: None,
            host_urls: vec![
                "ws://bastion.hs.example:7297/v1/connect".into(),
                "ws://100.64.0.7:7297/v1/connect".into(),
            ],
            node_urls: vec![
                "ws://100.64.0.9:7297/v1/connect".into(),
                "ws://100.64.0.7:7297/v1/connect".into(),
                "ws://thurm.hs.example:7297/v1/connect".into(),
            ],
            ..serving()
        };
        let t = tailnet(&s).unwrap();
        assert!(t.wss.is_none());
        assert_eq!(
            t.plain,
            [
                "ws://100.64.0.9:7297/v1/connect",
                "ws://100.64.0.7:7297/v1/connect",
                "ws://thurm.hs.example:7297/v1/connect",
                "ws://bastion.hs.example:7297/v1/connect",
            ]
        );
    }

    #[test]
    fn plain_routes_put_ipv4_first_then_ipv6_then_names() {
        let s = TailscaleStatus {
            host_urls: vec![
                "ws://bastion.hs.example:7297/v1/connect".into(),
                "ws://[fd7a:115c:a1e0::1]:7297/v1/connect".into(),
                "ws://100.64.0.7:7297/v1/connect".into(),
            ],
            ..Default::default()
        };
        assert_eq!(
            plain_urls(&s),
            [
                "ws://100.64.0.7:7297/v1/connect",
                "ws://[fd7a:115c:a1e0::1]:7297/v1/connect",
                "ws://bastion.hs.example:7297/v1/connect",
            ]
        );
    }

    #[test]
    fn ws_host_is_the_bare_address() {
        assert_eq!(
            ws_host("ws://[fd7a:115c::1]:7297/v1/connect"),
            "fd7a:115c::1"
        );
        assert_eq!(ws_host("ws://100.64.0.7:7297/v1/connect"), "100.64.0.7");
        assert_eq!(
            ws_host("wss://bastion.tail1234.ts.net/v1/connect"),
            "bastion.tail1234.ts.net"
        );
    }

    /// The fields the iOS app reads. A code with only Tailscale is what it always was.
    #[test]
    fn a_code_carries_the_routes_there_are() {
        let mut s = serving();
        s.host_urls = vec!["ws://100.64.0.7:7297/v1/connect".into()];
        let tailscale = Routes {
            tailnet: Some(tailnet(&s).unwrap()),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(tailscale.payload("bastion", "me")).unwrap(),
            serde_json::json!({
                "v": 1,
                "name": "bastion",
                "host": "bastion.tail1234.ts.net",
                "port": 22,
                "user": "me",
                "host_keys": [],
                "tailnet": { "url": "wss://bastion.tail1234.ts.net/v1/connect" },
                "tailnet_plain": ["ws://100.64.0.7:7297/v1/connect"],
            })
        );

        let all = Routes {
            iroh: Some(iroh()),
            ssh: Some(ssh()),
            ..tailscale
        };
        let payload = all.payload("bastion", "me");
        assert_eq!((payload.host.as_str(), payload.port), ("192.168.1.5", 2222));
        assert_eq!(payload.host_keys, ["SHA256:abc"]);
        assert_eq!(payload.iroh, Some(iroh()));
        assert!(payload.tailnet.is_some());
        assert_eq!(
            all.describe("me", true),
            "Tailscale, Iroh and SSH (me@192.168.1.5, port 2222)"
        );
        assert_eq!(all.by_hand("me").len(), 3);

        let iroh_only = Routes {
            iroh: Some(iroh()),
            ..Default::default()
        };
        let payload = iroh_only.payload("box", "me");
        assert_eq!(payload.host, "box");
        assert!(payload.host_keys.is_empty() && payload.tailnet.is_none());
        let link = payload.to_link().unwrap();
        assert_eq!(PairingPayload::from_link(&link).unwrap(), payload);
    }

    #[test]
    fn addresses_are_parsed_strictly() {
        let ok = |text: &str, host: &str, port| {
            assert_eq!(parse_address(text), Ok((host.to_owned(), port)), "{text}");
        };
        ok("box.example.net", "box.example.net", 22);
        ok("box:2222", "box", 2222);
        ok("fd00::1", "fd00::1", 22);
        ok("[fd00::1]:2222", "fd00::1", 2222);
        ok("[fd00::1]", "fd00::1", 22);
        for bad in [
            "",
            ":22",
            "box:",
            "box:0",
            "box:99999",
            "me@box",
            "a b",
            "-box",
            "[box]:22",
            "[fd00::1]x",
            "a:b:c",
            "http://box",
        ] {
            assert!(parse_address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn ssh_is_offered_only_when_a_server_answers() {
        let dir = KeyDir::new();
        let dir = dir.0.as_path();
        let address = |port| ("127.0.0.1".to_owned(), port);
        let sshd = address(server(b"SSH-2.0-OpenSSH_10.0\r\n"));

        let err = ssh_route(Some(&sshd), dir).unwrap_err();
        assert!(err.contains("keys"), "{err}");
        let blob = base64::engine::general_purpose::STANDARD.encode("a key");
        std::fs::write(
            dir.join("ssh_host_ed25519_key.pub"),
            format!("ssh-ed25519 {blob} root@box\n"),
        )
        .unwrap();
        let route = ssh_route(Some(&sshd), dir).unwrap();
        assert_eq!((route.host.as_str(), route.port), ("127.0.0.1", sshd.1));
        let [key] = &route.host_keys[..] else {
            panic!("{route:?}")
        };
        assert_eq!(key.len(), "SHA256:".len() + 43, "{key}");

        let web = server(b"HTTP/1.1 400\r\n");
        assert_eq!(probe("127.0.0.1", web), Probe::Other);
        assert!(ssh_route(Some(&address(web)), dir).is_err());

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        assert_eq!(probe("127.0.0.1", port), Probe::Unreachable);
    }

    /// A new directory, gone with the test.
    struct KeyDir(PathBuf);

    impl KeyDir {
        fn new() -> Self {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir =
                std::env::temp_dir().join(format!("thurm-pair-keys-{}-{now}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for KeyDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
