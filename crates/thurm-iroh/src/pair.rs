//! One-scan pairing: the short-lived endpoint behind a pairing code, and the phone's side of it.
//!
//! The host showing a code runs a [`PairHost`]: an endpoint with a throwaway key that accepts only
//! [`PAIR_ALPN`] and is published nowhere. The code carries a [`PairTicket`]. The phone dials the
//! ticket's endpoint id, so TLS proves it reached the host that made the code, and sends the
//! ticket's secret, which proves it saw the code.
//!
//! The secret only opens the conversation. The host's user admits the phone with
//! [`PairHost::approve`], which names one request: an approval can never apply to a phone or a
//! registration other than the one it was given for.
//!
//! Messages are JSON behind a big-endian `u32` length, on one stream the phone opens.

use std::net::SocketAddr;
use std::str::FromStr as _;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use crossbeam_channel::{Receiver, Sender};
use iroh::endpoint::{Connection, ConnectionError, RecvStream, SendStream, VarInt, presets};
use iroh::{Endpoint, RelayMode};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::time::Instant;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::client::IrohClient;
use crate::error::IrohError;
use crate::server::parse_optional_relay;
use crate::types::{IrohTarget, PeerId, generate_secret_key};

/// ALPN of the pairing protocol.
pub const PAIR_ALPN: &[u8] = b"thurm-pair/1";
/// Version sent in [`PhoneMessage::Hello`].
pub const PAIR_VERSION: u32 = 1;
/// Prefix of the line naming the phone's Iroh endpoint in a registration.
pub const REGISTRATION_PREFIX: &str = "thurm-iroh:";

const SECRET_LEN: usize = 16;
const MAX_FRAME: usize = 64 * 1024;
const MAX_REGISTRATION: usize = 8 * 1024;
/// Connections that have not presented the secret yet.
const MAX_UNPROVEN: usize = 8;
const PROOF_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a phone may hold the code without asking to be added.
const REVIEW_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const TICK: Duration = Duration::from_millis(500);
const OUTBOX: usize = 256;
const CLOSE_LINGER: Duration = Duration::from_secs(2);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

const CLOSE_DONE: u32 = 0;
const CLOSE_PROTOCOL: u32 = 1;
const CLOSE_BAD_CODE: u32 = 2;
const CLOSE_BUSY: u32 = 3;
const CLOSE_TWO_DEVICES: u32 = 4;
const CLOSE_UNSUPPORTED: u32 = 5;
const CLOSE_ENDED: u32 = 6;

/// The one-time secret in a pairing code. Wiped on drop, and absent from `Debug`.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct PairSecret([u8; SECRET_LEN]);

impl PairSecret {
    pub fn generate() -> Result<Self, IrohError> {
        let mut bytes = [0u8; SECRET_LEN];
        getrandom::fill(&mut bytes)
            .map_err(|e| IrohError::Runtime(format!("no randomness for a pairing code: {e}")))?;
        Ok(Self(bytes))
    }

    pub fn encode(&self) -> Zeroizing<String> {
        Zeroizing::new(URL_SAFE_NO_PAD.encode(self.0))
    }

    pub fn decode(text: &str) -> Option<Self> {
        let bytes = Zeroizing::new(URL_SAFE_NO_PAD.decode(text).ok()?);
        Some(Self(bytes.as_slice().try_into().ok()?))
    }

    fn matches(&self, other: &Self) -> bool {
        self.0.ct_eq(&other.0).into()
    }
}

impl std::fmt::Debug for PairSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PairSecret(<redacted>)")
    }
}

impl PartialEq for PairSecret {
    fn eq(&self, other: &Self) -> bool {
        self.matches(other)
    }
}

impl Eq for PairSecret {}

/// What a pairing code says about reaching the [`PairHost`] that made it: `{id, relay?, secret}`
/// under `pair` in the code's payload.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(try_from = "TicketWire", into = "TicketWire")]
pub struct PairTicket {
    pub endpoint_id: PeerId,
    pub relay_url: Option<String>,
    pub secret: PairSecret,
}

#[derive(Serialize, Deserialize)]
struct TicketWire {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relay: Option<String>,
    secret: Zeroizing<String>,
}

impl From<PairTicket> for TicketWire {
    fn from(ticket: PairTicket) -> Self {
        Self {
            id: ticket.endpoint_id.to_string(),
            relay: ticket.relay_url,
            secret: ticket.secret.encode(),
        }
    }
}

impl TryFrom<TicketWire> for PairTicket {
    type Error = String;

    fn try_from(wire: TicketWire) -> Result<Self, String> {
        Ok(Self {
            endpoint_id: PeerId::from_str(&wire.id).map_err(|e| e.to_string())?,
            relay_url: parse_optional_relay(wire.relay.as_deref())
                .map_err(|e| e.to_string())?
                .map(|url| url.to_string()),
            secret: PairSecret::decode(&wire.secret).ok_or("invalid pairing secret")?,
        })
    }
}

/// How adding the phone on one host is going.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HostProgress {
    pub host: String,
    pub state: HostState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostState {
    Adding,
    Added,
    /// The host's user has a step left to do by hand.
    Manual,
    Failed,
    /// A state this build does not know.
    #[serde(other)]
    Unknown,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PhoneMessage {
    Hello {
        v: u32,
        secret: Zeroizing<String>,
    },
    Register {
        registration: String,
        #[serde(default)]
        replace: bool,
    },
    #[serde(other)]
    Unknown,
}

/// What the host tells the phone.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostMessage {
    /// The code is right: register when the user confirms.
    Ready,
    /// The host's user is being asked.
    WaitingForApproval,
    /// Another device has this name: register again under another one, or with `replace`.
    NameTaken {
        suggested: String,
    },
    Progress(HostProgress),
    Done {
        hosts: Vec<HostProgress>,
    },
    Declined,
    Failed {
        message: String,
    },
    #[serde(other)]
    Unknown,
}

/// A phone asking to be added. `id` is what [`PairHost`]'s answers name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairRequest {
    pub id: u64,
    /// The phone's registration lines. Any Iroh endpoint they name is `endpoint_id`.
    pub registration: String,
    /// The user chose, on the phone, to replace the device that has this name.
    pub replace: bool,
    /// The phone's endpoint id, authenticated by the connection.
    pub endpoint_id: PeerId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairEnd {
    /// No relay answered, so no phone could reach this host.
    Offline,
    /// Two devices presented the same code. Neither was added.
    TwoDevices,
    /// The endpoint stopped working.
    Broken,
}

#[derive(Clone, Debug)]
pub enum PairHostEvent {
    /// Show this code. It replaces any earlier one.
    Code {
        ticket: PairTicket,
        shown_for: Duration,
    },
    /// A phone presented the code.
    Connected,
    /// The phone asks to be added. An earlier request is void.
    Request(PairRequest),
    /// The phone left before it was approved; any request is void, and a new code follows.
    Disconnected,
    /// No code is active until [`PairHost::new_code`].
    Ended(PairEnd),
}

#[derive(Clone, Debug)]
pub struct PairHostConfig {
    /// Custom relay; `None` uses n0's.
    pub relay_url: Option<String>,
    /// Loopback only, for tests.
    pub disable_relay: bool,
    /// How long a code is shown before the next one replaces it.
    pub renew_after: Duration,
    /// How long a code works. Longer than `renew_after`, so one scanned just before it was
    /// replaced still connects.
    pub valid_for: Duration,
    pub online_timeout: Duration,
}

impl Default for PairHostConfig {
    fn default() -> Self {
        Self {
            relay_url: None,
            disable_relay: false,
            renew_after: Duration::from_secs(4 * 60),
            valid_for: Duration::from_secs(5 * 60),
            online_timeout: Duration::from_secs(4),
        }
    }
}

enum Command {
    NewCode,
    Ask {
        request: u64,
        reply: Sender<bool>,
    },
    NameTaken {
        request: u64,
        suggested: String,
        reply: Sender<bool>,
    },
    Approve {
        request: u64,
        reply: Sender<bool>,
    },
    Decline {
        request: u64,
        reply: Sender<bool>,
    },
    Progress(HostProgress),
    Done(Vec<HostProgress>),
    Fail(String),
}

enum Wire {
    Hello {
        conn: Connection,
        send: SendStream,
        recv: RecvStream,
        secret: PairSecret,
    },
    Register {
        link: u64,
        registration: String,
        replace: bool,
    },
    Gone {
        link: u64,
    },
}

/// The host's side of a pairing code. Dropping it ends the code and closes the endpoint.
pub struct PairHost {
    commands: mpsc::UnboundedSender<Command>,
    endpoint: Endpoint,
    stop: watch::Sender<bool>,
    rt: Mutex<Option<tokio::runtime::Runtime>>,
}

impl PairHost {
    /// Binds the endpoint and returns at once. The first event is a code, or
    /// [`PairEnd::Offline`]. The receiver disconnects after [`Self::stop`].
    pub fn start(cfg: PairHostConfig) -> Result<(Self, Receiver<PairHostEvent>), IrohError> {
        let relay = parse_optional_relay(cfg.relay_url.as_deref())?;
        let relay_mode = match relay {
            _ if cfg.disable_relay => RelayMode::Disabled,
            Some(url) => RelayMode::custom([url]),
            None => RelayMode::Default,
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("thurm-pair")
            .enable_all()
            .build()
            .map_err(|e| IrohError::Runtime(e.to_string()))?;
        let endpoint = rt
            .block_on(async {
                Endpoint::builder(presets::Minimal)
                    .relay_mode(relay_mode)
                    .secret_key(generate_secret_key())
                    .alpns(vec![PAIR_ALPN.to_vec()])
                    .bind()
                    .await
            })
            .map_err(|e| IrohError::Bind(e.to_string()))?;
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, event_rx) = crossbeam_channel::unbounded();
        let (stop, stop_rx) = watch::channel(false);
        let (wire, wire_rx) = mpsc::channel(MAX_UNPROVEN);
        rt.spawn(accept_loop(endpoint.clone(), wire.clone(), stop_rx.clone()));
        rt.spawn(
            Session {
                cfg,
                endpoint: endpoint.clone(),
                events,
                wire,
                next_id: 1,
                codes: Vec::new(),
                bound: None,
                phase: Phase::Idle,
            }
            .run(command_rx, wire_rx, stop_rx),
        );
        Ok((
            Self {
                commands,
                endpoint,
                stop,
                rt: Mutex::new(Some(rt)),
            },
            event_rx,
        ))
    }

    /// Where the endpoint listens, for a loopback test.
    pub fn local_addrs(&self) -> Vec<SocketAddr> {
        self.endpoint.addr().ip_addrs().copied().collect()
    }

    /// Drops whatever is going on and shows a new code.
    pub fn new_code(&self) {
        let _ = self.commands.send(Command::NewCode);
    }

    /// Tells the phone its request waits for this host's user. False when the request is void.
    pub fn ask(&self, request: u64) -> bool {
        self.answer(|reply| Command::Ask { request, reply })
    }

    /// Asks the phone for another name. The request is void after this.
    pub fn name_taken(&self, request: u64, suggested: String) -> bool {
        self.answer(|reply| Command::NameTaken {
            request,
            suggested,
            reply,
        })
    }

    /// Admits the phone that made `request`, and spends the code. Add the phone only when this
    /// returns true: the request may have become void while the user decided.
    #[must_use]
    pub fn approve(&self, request: u64) -> bool {
        self.answer(|reply| Command::Approve { request, reply })
    }

    /// Refuses the request and spends the code.
    pub fn decline(&self, request: u64) -> bool {
        self.answer(|reply| Command::Decline { request, reply })
    }

    /// Reports on an approved phone's hosts.
    pub fn progress(&self, progress: HostProgress) {
        let _ = self.commands.send(Command::Progress(progress));
    }

    /// Ends an approved pairing with what became of each host.
    pub fn done(&self, hosts: Vec<HostProgress>) {
        let _ = self.commands.send(Command::Done(hosts));
    }

    /// Ends the current pairing with an error the phone shows.
    pub fn fail(&self, message: String) {
        let _ = self.commands.send(Command::Fail(message));
    }

    fn answer(&self, command: impl FnOnce(Sender<bool>) -> Command) -> bool {
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.commands.send(command(reply)).is_ok()
            && answer.recv_timeout(REPLY_TIMEOUT).unwrap_or(false)
    }

    /// Ends the code and closes the endpoint. Idempotent.
    pub fn stop(&self) {
        let _ = self.stop.send(true);
        if let Some(rt) = self.rt.lock().take() {
            crate::shutdown_runtime_safely(rt, self.endpoint.clone(), SHUTDOWN_TIMEOUT);
        }
    }
}

impl Drop for PairHost {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn accept_loop(
    endpoint: Endpoint,
    wire: mpsc::Sender<Wire>,
    mut stop: watch::Receiver<bool>,
) {
    let unproven = Arc::new(Semaphore::new(MAX_UNPROVEN));
    loop {
        let incoming = tokio::select! {
            biased;
            _ = stop.changed() => return,
            incoming = endpoint.accept() => match incoming {
                Some(incoming) => incoming,
                None => return,
            },
        };
        let Ok(permit) = unproven.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let wire = wire.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let hello = async {
                let conn = incoming.await.ok()?;
                let (send, mut recv) = conn.accept_bi().await.ok()?;
                match read_frame(&mut recv).await {
                    Ok(PhoneMessage::Hello {
                        v: PAIR_VERSION,
                        secret,
                    }) => match PairSecret::decode(&secret) {
                        Some(secret) => Some(Wire::Hello {
                            conn,
                            send,
                            recv,
                            secret,
                        }),
                        None => {
                            close(&conn, CLOSE_BAD_CODE);
                            None
                        }
                    },
                    Ok(PhoneMessage::Hello { .. }) => {
                        close(&conn, CLOSE_UNSUPPORTED);
                        None
                    }
                    _ => {
                        close(&conn, CLOSE_PROTOCOL);
                        None
                    }
                }
            };
            if let Ok(Some(hello)) = tokio::time::timeout(PROOF_TIMEOUT, hello).await {
                let _ = wire.send(hello).await;
            }
        });
    }
}

/// A code that has not been presented yet.
struct Code {
    secret: PairSecret,
    relay_url: Option<String>,
    renew_at: Instant,
    expires_at: Instant,
}

/// The connection to the phone that presented the code.
struct Link {
    id: u64,
    conn: Connection,
    outbox: mpsc::Sender<HostMessage>,
}

impl Link {
    fn send(&self, message: HostMessage) {
        if self.outbox.try_send(message).is_err() {
            close(&self.conn, CLOSE_PROTOCOL);
        }
    }
}

enum Phase {
    /// No code is active.
    Idle,
    /// A code is shown.
    Waiting,
    /// A phone holds the code. `request` is the one the user may approve.
    Reviewing {
        link: Link,
        since: Instant,
        request: Option<u64>,
    },
    /// The user admitted the phone. It may lose its link and come back for `last`.
    Approved {
        link: Option<Link>,
        last: Option<HostMessage>,
    },
}

struct Session {
    cfg: PairHostConfig,
    endpoint: Endpoint,
    events: Sender<PairHostEvent>,
    wire: mpsc::Sender<Wire>,
    next_id: u64,
    /// The code shown now, last, and earlier ones that still work.
    codes: Vec<Code>,
    /// The phone that presented a code, and that code: it alone may present it again.
    bound: Option<(PeerId, PairSecret)>,
    phase: Phase,
}

impl Session {
    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut wire: mpsc::Receiver<Wire>,
        mut stop: watch::Receiver<bool>,
    ) {
        self.show_code(&mut stop).await;
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                command = commands.recv() => match command {
                    Some(Command::NewCode) => {
                        self.leave(CLOSE_ENDED);
                        self.show_code(&mut stop).await;
                    }
                    Some(command) => self.command(command),
                    None => break,
                },
                Some(event) = wire.recv() => self.wire(event),
                _ = tick.tick() => self.tick(),
            }
        }
        self.leave(CLOSE_ENDED);
    }

    fn emit(&self, event: PairHostEvent) {
        let _ = self.events.send(event);
    }

    fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn relay_url(&self) -> Option<String> {
        self.endpoint
            .addr()
            .relay_urls()
            .next()
            .map(ToString::to_string)
    }

    /// Forgets every code and lets go of the phone.
    fn leave(&mut self, code: u32) {
        self.codes.clear();
        self.bound = None;
        match std::mem::replace(&mut self.phase, Phase::Idle) {
            Phase::Reviewing { link, .. } => close(&link.conn, code),
            // Its outbox closes, which delivers what is queued and then closes the connection.
            Phase::Approved { .. } | Phase::Idle | Phase::Waiting => {}
        }
    }

    fn end(&mut self, end: PairEnd, code: u32) {
        self.leave(code);
        self.emit(PairHostEvent::Ended(end));
    }

    async fn show_code(&mut self, stop: &mut watch::Receiver<bool>) {
        if !self.cfg.disable_relay {
            let online = tokio::select! {
                _ = stop.changed() => return,
                online = tokio::time::timeout(self.cfg.online_timeout, self.endpoint.online()) => online,
            };
            if online.is_err() {
                return self.end(PairEnd::Offline, CLOSE_ENDED);
            }
        }
        self.issue();
    }

    fn issue(&mut self) {
        let secret = match PairSecret::generate() {
            Ok(secret) => secret,
            Err(e) => {
                log::warn!("thurm-pair: {e}");
                return self.end(PairEnd::Broken, CLOSE_ENDED);
            }
        };
        let now = Instant::now();
        let relay_url = self.relay_url();
        self.codes.retain(|c| c.expires_at > now);
        self.codes.push(Code {
            secret: secret.clone(),
            relay_url: relay_url.clone(),
            renew_at: now + self.cfg.renew_after,
            expires_at: now + self.cfg.valid_for,
        });
        self.phase = Phase::Waiting;
        self.emit(PairHostEvent::Code {
            ticket: PairTicket {
                endpoint_id: PeerId::from_inner(self.endpoint.id()),
                relay_url,
                secret,
            },
            shown_for: self.cfg.renew_after,
        });
    }

    fn tick(&mut self) {
        let now = Instant::now();
        self.codes.retain(|c| c.expires_at > now);
        match &self.phase {
            Phase::Waiting => {
                let relay_url = self.relay_url();
                let stale = self.codes.last().is_none_or(|shown| {
                    now >= shown.renew_at || (relay_url.is_some() && relay_url != shown.relay_url)
                });
                if stale {
                    self.issue();
                }
            }
            Phase::Reviewing {
                link,
                since,
                request: None,
            } if now - *since > REVIEW_TIMEOUT => {
                close(&link.conn, CLOSE_ENDED);
                self.lost();
            }
            _ => {}
        }
    }

    /// The phone left before it was approved.
    fn lost(&mut self) {
        self.emit(PairHostEvent::Disconnected);
        self.issue();
    }

    fn wire(&mut self, event: Wire) {
        match event {
            Wire::Hello {
                conn,
                send,
                recv,
                secret,
            } => self.hello(conn, send, recv, &secret),
            Wire::Register {
                link,
                registration,
                replace,
            } => {
                self.register(link, registration, replace);
            }
            Wire::Gone { link: gone } => match &mut self.phase {
                Phase::Reviewing { link, .. } if link.id == gone => self.lost(),
                Phase::Approved { link, .. } if link.as_ref().is_some_and(|l| l.id == gone) => {
                    *link = None;
                }
                _ => {}
            },
        }
    }

    fn hello(&mut self, conn: Connection, send: SendStream, recv: RecvStream, secret: &PairSecret) {
        let peer = PeerId::from_inner(conn.remote_id());
        if let Some((owner, bound)) = &self.bound
            && bound.matches(secret)
        {
            if *owner == peer {
                return self.resume(conn, send, recv);
            }
            close(&conn, CLOSE_TWO_DEVICES);
            // Once the user approved the owner, a latecomer changes nothing.
            if !matches!(self.phase, Phase::Approved { .. }) {
                self.end(PairEnd::TwoDevices, CLOSE_TWO_DEVICES);
            }
            return;
        }
        let now = Instant::now();
        let known = self
            .codes
            .iter()
            .any(|c| c.expires_at > now && c.secret.matches(secret));
        if !known {
            return close(&conn, CLOSE_BAD_CODE);
        }
        if !matches!(self.phase, Phase::Waiting) {
            return close(&conn, CLOSE_BUSY);
        }
        self.codes.clear();
        self.bound = Some((peer, secret.clone()));
        self.review(conn, send, recv);
    }

    fn review(&mut self, conn: Connection, send: SendStream, recv: RecvStream) {
        let link = self.link(conn, send, recv);
        link.send(HostMessage::Ready);
        self.phase = Phase::Reviewing {
            link,
            since: Instant::now(),
            request: None,
        };
        self.emit(PairHostEvent::Connected);
    }

    /// The phone that holds the code connected again.
    fn resume(&mut self, conn: Connection, send: SendStream, recv: RecvStream) {
        match &self.phase {
            Phase::Idle => close(&conn, CLOSE_ENDED),
            Phase::Waiting => {
                self.codes.clear();
                self.review(conn, send, recv);
            }
            Phase::Reviewing { link, .. } => {
                close(&link.conn, CLOSE_ENDED);
                self.review(conn, send, recv);
            }
            Phase::Approved { .. } => {
                let fresh = self.link(conn, send, recv);
                if let Phase::Approved { link, last } = &mut self.phase {
                    fresh.send(last.clone().unwrap_or(HostMessage::WaitingForApproval));
                    if !is_final(last.as_ref()) {
                        *link = Some(fresh);
                    }
                }
            }
        }
    }

    fn link(&mut self, conn: Connection, send: SendStream, recv: RecvStream) -> Link {
        let id = self.id();
        let (outbox, queued) = mpsc::channel(OUTBOX);
        tokio::spawn(write_loop(conn.clone(), send, queued));
        tokio::spawn(read_loop(id, conn.clone(), recv, self.wire.clone()));
        Link { id, conn, outbox }
    }

    fn register(&mut self, from: u64, registration: String, replace: bool) {
        let id = self.id();
        let Phase::Reviewing { link, request, .. } = &mut self.phase else {
            return;
        };
        if link.id != from {
            return;
        }
        let endpoint_id = PeerId::from_inner(link.conn.remote_id());
        if registration.len() > MAX_REGISTRATION || !names_only(&registration, &endpoint_id) {
            close(&link.conn, CLOSE_PROTOCOL);
            return self.lost();
        }
        *request = Some(id);
        self.emit(PairHostEvent::Request(PairRequest {
            id,
            registration,
            replace,
            endpoint_id,
        }));
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::NewCode => {}
            Command::Ask { request, reply } => {
                let link = self.requested(request);
                let _ = reply.send(link.is_some());
                if let Some(link) = link {
                    link.send(HostMessage::WaitingForApproval);
                }
            }
            Command::NameTaken {
                request,
                suggested,
                reply,
            } => {
                let link = self.requested(request);
                let _ = reply.send(link.is_some());
                if let Some(link) = link {
                    link.send(HostMessage::NameTaken { suggested });
                    if let Phase::Reviewing { request, .. } = &mut self.phase {
                        *request = None;
                    }
                }
            }
            Command::Approve { request, reply } => {
                // Answer first: a caller that stopped waiting was told no, so nothing is approved.
                let approved = self.requested(request).is_some();
                if reply.send(approved).is_ok()
                    && approved
                    && let Phase::Reviewing { link, .. } =
                        std::mem::replace(&mut self.phase, Phase::Idle)
                {
                    self.phase = Phase::Approved {
                        link: Some(link),
                        last: None,
                    };
                }
            }
            Command::Decline { request, reply } => {
                let declined = self.requested(request).is_some();
                if declined {
                    self.finish(HostMessage::Declined);
                }
                let _ = reply.send(declined);
            }
            Command::Progress(progress) => {
                if let Phase::Approved { link, last } = &mut self.phase
                    && !is_final(last.as_ref())
                {
                    let message = HostMessage::Progress(progress);
                    if let Some(link) = link {
                        link.send(message.clone());
                    }
                    *last = Some(message);
                }
            }
            Command::Done(hosts) => {
                if matches!(self.phase, Phase::Approved { .. }) {
                    self.finish(HostMessage::Done { hosts });
                }
            }
            Command::Fail(message) => self.finish(HostMessage::Failed { message }),
        }
    }

    /// The link of the phone whose current request is `id`.
    fn requested(&self, id: u64) -> Option<&Link> {
        match &self.phase {
            Phase::Reviewing {
                link,
                request: Some(current),
                ..
            } if *current == id => Some(link),
            _ => None,
        }
    }

    /// Sends the last word and lets the link drain. An approved phone that missed it can come back.
    fn finish(&mut self, message: HostMessage) {
        match std::mem::replace(&mut self.phase, Phase::Idle) {
            Phase::Reviewing { link, .. } => {
                link.send(message);
                self.codes.clear();
                self.bound = None;
            }
            Phase::Approved { link, last } => {
                let last = if is_final(last.as_ref()) {
                    last
                } else {
                    Some(message)
                };
                if let (Some(link), Some(last)) = (link, &last) {
                    link.send(last.clone());
                }
                self.phase = Phase::Approved { link: None, last };
            }
            other => self.phase = other,
        }
    }
}

fn is_final(message: Option<&HostMessage>) -> bool {
    matches!(
        message,
        Some(HostMessage::Done { .. } | HostMessage::Failed { .. })
    )
}

/// Whether every Iroh endpoint `registration` names is `peer`: a phone registers only itself.
fn names_only(registration: &str, peer: &PeerId) -> bool {
    registration
        .lines()
        .filter_map(|line| line.trim().strip_prefix(REGISTRATION_PREFIX))
        .all(|rest| {
            rest.split_whitespace()
                .next()
                .and_then(|id| PeerId::from_str(id).ok())
                .is_some_and(|id| id == *peer)
        })
}

/// Writes what is queued. When the queue closes, lets the phone read it and closes the connection.
async fn write_loop(
    conn: Connection,
    mut send: SendStream,
    mut queued: mpsc::Receiver<HostMessage>,
) {
    while let Some(message) = queued.recv().await {
        if write_frame(&mut send, &message).await.is_err() {
            return close(&conn, CLOSE_PROTOCOL);
        }
    }
    if send.finish().is_ok() {
        let _ = tokio::time::timeout(CLOSE_LINGER, send.stopped()).await;
    }
    close(&conn, CLOSE_DONE);
}

async fn read_loop(link: u64, conn: Connection, mut recv: RecvStream, wire: mpsc::Sender<Wire>) {
    loop {
        let event = match read_frame(&mut recv).await {
            Ok(PhoneMessage::Register {
                registration,
                replace,
            }) => Wire::Register {
                link,
                registration,
                replace,
            },
            Ok(PhoneMessage::Unknown) => continue,
            Ok(PhoneMessage::Hello { .. }) | Err(_) => {
                close(&conn, CLOSE_PROTOCOL);
                let _ = wire.send(Wire::Gone { link }).await;
                return;
            }
        };
        if wire.send(event).await.is_err() {
            return;
        }
    }
}

fn close(conn: &Connection, code: u32) {
    conn.close(VarInt::from_u32(code), b"");
}

async fn write_frame<T: Serialize>(send: &mut SendStream, message: &T) -> Result<(), IrohError> {
    let body =
        Zeroizing::new(serde_json::to_vec(message).map_err(|e| IrohError::Stream(e.to_string()))?);
    let len = u32::try_from(body.len())
        .ok()
        .filter(|len| *len as usize <= MAX_FRAME)
        .ok_or_else(|| IrohError::Stream("pairing message too long".into()))?;
    let write = async {
        send.write_all(&len.to_be_bytes()).await?;
        send.write_all(&body).await
    };
    write.await.map_err(|e| IrohError::Stream(e.to_string()))
}

async fn read_frame<T: serde::de::DeserializeOwned>(recv: &mut RecvStream) -> Result<T, IrohError> {
    let mut len = [0u8; 4];
    recv.read_exact(&mut len)
        .await
        .map_err(|e| IrohError::Stream(e.to_string()))?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(IrohError::Stream("pairing message too long".into()));
    }
    let mut body = Zeroizing::new(vec![0u8; len]);
    recv.read_exact(&mut body)
        .await
        .map_err(|e| IrohError::Stream(e.to_string()))?;
    serde_json::from_slice(&body).map_err(|e| IrohError::Stream(e.to_string()))
}

/// Why the phone's pairing connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairClosed {
    /// The host said its last word ([`HostMessage::Done`], `Declined` or `Failed`).
    Finished,
    /// The code expired, was replaced or was already used.
    BadCode,
    /// Another phone is pairing with the host.
    Busy,
    /// Two devices presented the code, so the host dropped both.
    TwoDevices,
    /// The host speaks another version of the protocol.
    Unsupported,
    /// The host closed the code.
    Ended,
    /// The host could not be reached.
    Unreachable,
    /// The connection was lost. The same phone may present the code again.
    Lost,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairPhoneEvent {
    Message(HostMessage),
    /// Always the last event, unless the phone closed the connection itself.
    Closed(PairClosed),
}

/// The phone's side of a pairing code. Dropping it closes the connection.
pub struct PairPhone {
    outbox: mpsc::UnboundedSender<PhoneMessage>,
    stop: watch::Sender<bool>,
    /// The connection lives on its endpoint, which closes with the last client.
    _client: IrohClient,
}

impl PairPhone {
    /// Dials the host of `ticket` with `client`'s identity and presents the code. Returns at
    /// once; the receiver disconnects after [`PairPhoneEvent::Closed`] or [`Self::close`].
    pub fn connect(
        client: &IrohClient,
        ticket: &PairTicket,
        direct_addrs: Vec<SocketAddr>,
        timeout: Duration,
    ) -> Result<(Self, Receiver<PairPhoneEvent>), IrohError> {
        if client.is_closed() {
            return Err(IrohError::Closed);
        }
        let target = IrohTarget::new(ticket.endpoint_id, ticket.relay_url.as_deref())?
            .with_direct_addrs(direct_addrs);
        let (endpoint, handle) = client.endpoint();
        let secret = ticket.secret.clone();
        let (outbox, mut queued) = mpsc::unbounded_channel();
        let (events, event_rx) = crossbeam_channel::unbounded();
        let (stop, mut stopped) = watch::channel(false);
        handle.spawn(async move {
            let open = async {
                let conn = endpoint
                    .connect(target.to_endpoint_addr(), PAIR_ALPN)
                    .await
                    .map_err(|_| PairClosed::Unreachable)?;
                let (mut send, recv) = conn.open_bi().await.map_err(|e| closed(&e))?;
                let hello = PhoneMessage::Hello {
                    v: PAIR_VERSION,
                    secret: secret.encode(),
                };
                write_frame(&mut send, &hello)
                    .await
                    .map_err(|_| conn.close_reason().map_or(PairClosed::Lost, |e| closed(&e)))?;
                Ok((conn, send, recv))
            };
            let opened = tokio::select! {
                _ = stopped.changed() => return,
                opened = tokio::time::timeout(timeout, open) => {
                    opened.unwrap_or(Err(PairClosed::Unreachable))
                }
            };
            let (conn, mut send, mut recv) = match opened {
                Ok(opened) => opened,
                Err(why) => {
                    let _ = events.send(PairPhoneEvent::Closed(why));
                    return;
                }
            };
            let reader_conn = conn.clone();
            let reader = tokio::spawn(async move {
                let mut finished = false;
                while let Ok(message) = read_frame::<HostMessage>(&mut recv).await {
                    finished |= is_final(Some(&message)) || message == HostMessage::Declined;
                    if events.send(PairPhoneEvent::Message(message)).is_err() {
                        return;
                    }
                }
                let why = if finished {
                    PairClosed::Finished
                } else {
                    // The stream can fail a moment before the connection says why.
                    tokio::time::timeout(CLOSE_LINGER, reader_conn.closed())
                        .await
                        .map_or(PairClosed::Lost, |e| closed(&e))
                };
                close(&reader_conn, CLOSE_DONE);
                let _ = events.send(PairPhoneEvent::Closed(why));
            });
            loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => {
                        reader.abort();
                        break;
                    }
                    message = queued.recv() => match message {
                        Some(message) if write_frame(&mut send, &message).await.is_ok() => {}
                        Some(_) => break,
                        None => {
                            reader.abort();
                            break;
                        }
                    },
                    _ = conn.closed() => return,
                }
            }
            close(&conn, CLOSE_DONE);
        });
        Ok((
            Self {
                outbox,
                stop,
                _client: client.clone(),
            },
            event_rx,
        ))
    }

    /// Asks the host to add this phone. Send it again to answer [`HostMessage::NameTaken`].
    pub fn register(&self, registration: String, replace: bool) {
        let _ = self.outbox.send(PhoneMessage::Register {
            registration,
            replace,
        });
    }

    /// Closes the connection. No event follows. Idempotent.
    pub fn close(&self) {
        let _ = self.stop.send(true);
    }
}

fn closed(error: &ConnectionError) -> PairClosed {
    let ConnectionError::ApplicationClosed(close) = error else {
        return PairClosed::Lost;
    };
    match u32::try_from(close.error_code.into_inner()) {
        Ok(CLOSE_BAD_CODE) => PairClosed::BadCode,
        Ok(CLOSE_BUSY) => PairClosed::Busy,
        Ok(CLOSE_TWO_DEVICES) => PairClosed::TwoDevices,
        Ok(CLOSE_UNSUPPORTED) => PairClosed::Unsupported,
        Ok(CLOSE_ENDED) => PairClosed::Ended,
        _ => PairClosed::Lost,
    }
}
