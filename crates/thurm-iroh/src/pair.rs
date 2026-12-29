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

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::str::FromStr as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use crossbeam_channel::{Receiver, Sender};
use iroh::endpoint::{
    Connection, ConnectionError, Incoming, RecvStream, SendStream, VarInt, presets,
};
use iroh::{Endpoint, RelayConfig, RelayMode, Watcher as _};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use subtle::ConstantTimeEq as _;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};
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
const MAX_OFFER: usize = 60 * 1024;
/// Connections that have not presented the secret yet. One more pushes out the oldest, so idle
/// strangers cannot keep the phone out.
const MAX_UNPROVEN: usize = 32;
const PROOF_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a phone may hold the code without asking to be added.
const REVIEW_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How often one phone may come back with the same code.
const MAX_RETURNS: u32 = 32;
const TICK: Duration = Duration::from_millis(500);
const OUTBOX: usize = 256;
/// How long to wait for the other side to read the last word and close.
const CLOSE_LINGER: Duration = Duration::from_secs(2);
/// How long [`PairHost::stop`] lets the last messages arrive.
const STOP_TIMEOUT: Duration = Duration::from_secs(4);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
const HANDOFF: Duration = Duration::from_millis(200);
/// How long the relay may be gone before the code on screen is called useless.
const RELAY_GRACE: Duration = Duration::from_secs(10);

const CLOSE_DONE: u32 = 0;
const CLOSE_PROTOCOL: u32 = 1;
const CLOSE_BAD_CODE: u32 = 2;
const CLOSE_TWO_DEVICES: u32 = 3;
const CLOSE_UNSUPPORTED: u32 = 4;
const CLOSE_ENDED: u32 = 5;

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

    /// Raw 16-byte secret, for compact pairing code encoding.
    pub fn as_bytes(&self) -> &[u8; SECRET_LEN] {
        &self.0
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

impl PairTicket {
    /// Whether the phone will accept this ticket's relay.
    pub fn validate(&self) -> Result<(), String> {
        parse_optional_relay(self.relay_url.as_deref())
            .map(drop)
            .map_err(|e| e.to_string())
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
    /// The code is right: register when the user confirms. `payload` is the pairing payload of
    /// the host, which a short code leaves out.
    Ready {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<Value>,
    },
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
    /// The custom relay refused the pairing endpoint, and no public relay answered.
    Refused,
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
        /// The custom relay refused the pairing endpoint, so this code uses n0's. This does not
        /// say whether that relay lets the phone in.
        relay_refused: bool,
    },
    /// The code shown stopped working before its time: hide it. Another one or
    /// [`PairHostEvent::Ended`] follows.
    Withdrawn,
    /// A phone presented the code. `offer` is the id of the payload it was sent.
    Connected { offer: Option<u64> },
    /// The phone asks to be added.
    Request(PairRequest),
    /// The phone left before it was approved; any request is void, and a new code follows.
    Disconnected,
    /// Another device presented the code after a phone was approved with it; reported once. The approved one may
    /// not be the one the user meant.
    SecondDevice,
    /// No code is active until [`PairHost::new_code`].
    Ended(PairEnd),
}

#[derive(Clone, Debug)]
pub struct PairHostConfig {
    /// Custom relay; `None` uses n0's. When it refuses the pairing endpoint, whose id is new each
    /// time and so on no allowlist, n0's are used instead. When it does not answer, they are not.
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
            online_timeout: Duration::from_secs(6),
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
    Progress {
        request: u64,
        progress: HostProgress,
    },
    Done {
        request: u64,
        hosts: Vec<HostProgress>,
    },
    Fail {
        request: u64,
        message: String,
    },
}

enum Wire {
    Opened {
        opening: u64,
        endpoint: Result<Endpoint, PairEnd>,
        relay_refused: bool,
    },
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

#[derive(Clone)]
struct Offer {
    id: u64,
    payload: Value,
}

/// The host's side of a pairing code. Dropping it ends the code and closes the endpoint.
pub struct PairHost {
    commands: mpsc::UnboundedSender<Command>,
    endpoint: Arc<Mutex<Option<Endpoint>>>,
    offer: Arc<Mutex<Option<Offer>>>,
    stop: watch::Sender<bool>,
    /// Disconnects when the session has said its last word.
    ended: Receiver<()>,
    rt: Mutex<Option<tokio::runtime::Runtime>>,
}

impl PairHost {
    /// Returns at once. The first event is a code, or [`PairHostEvent::Ended`]. The receiver
    /// disconnects after [`Self::stop`].
    pub fn start(cfg: PairHostConfig) -> Result<(Self, Receiver<PairHostEvent>), IrohError> {
        let relay = parse_optional_relay(cfg.relay_url.as_deref())?;
        let public = relay_only(&RelayMode::Default);
        let (relay_mode, fallback) = match relay {
            _ if cfg.disable_relay => (RelayMode::Disabled, None),
            Some(url) => (relay_only(&RelayMode::custom([url])), Some(public)),
            None => (public, None),
        };
        Self::start_on(cfg, relay_mode, fallback)
    }

    fn start_on(
        cfg: PairHostConfig,
        relay_mode: RelayMode,
        fallback: Option<RelayMode>,
    ) -> Result<(Self, Receiver<PairHostEvent>), IrohError> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("thurm-pair")
            .enable_all()
            .build()
            .map_err(|e| IrohError::Runtime(e.to_string()))?;
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, event_rx) = crossbeam_channel::unbounded();
        let (stop, stop_rx) = watch::channel(false);
        let (wire, wire_rx) = mpsc::channel(MAX_UNPROVEN);
        let (alive, ended) = crossbeam_channel::bounded(0);
        let endpoint = Arc::new(Mutex::new(None));
        let offer = Arc::new(Mutex::new(None));
        let session = Session {
            cfg,
            relay_mode,
            fallback,
            relay_refused: false,
            endpoint: None,
            shared_endpoint: endpoint.clone(),
            events,
            wire,
            writers: JoinSet::new(),
            next_id: 1,
            codes: Vec::new(),
            bound: None,
            relay_lost: None,
            offer: offer.clone(),
            code_due: false,
            phase: Phase::Idle,
        };
        rt.spawn(async move {
            let _alive = alive;
            session.run(command_rx, wire_rx, stop_rx).await;
        });
        Ok((
            Self {
                commands,
                endpoint,
                offer,
                stop,
                ended,
                rt: Mutex::new(Some(rt)),
            },
            event_rx,
        ))
    }

    /// Where the endpoint of the last code listens, for a loopback test.
    pub fn local_addrs(&self) -> Vec<SocketAddr> {
        let endpoint = self.endpoint.lock().clone();
        endpoint.map_or_else(Vec::new, |e| e.addr().ip_addrs().copied().collect())
    }

    /// Drops whatever is going on and shows a new code, on a new endpoint.
    pub fn new_code(&self) {
        let _ = self.commands.send(Command::NewCode);
    }

    /// Sets the pairing payload that phones get when they connect. Call it before showing the
    /// first short code, and when the payload changes; a connected phone keeps the one it got.
    /// `id` is the caller's: [`PairHostEvent::Connected`] names the offer the phone got.
    /// False when it is too long to send.
    pub fn offer(&self, id: u64, payload: Value) -> bool {
        if payload.to_string().len() > MAX_OFFER {
            return false;
        }
        *self.offer.lock() = Some(Offer { id, payload });
        true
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
    pub fn progress(&self, request: u64, progress: HostProgress) {
        let _ = self.commands.send(Command::Progress { request, progress });
    }

    /// Ends an approved pairing with what became of each host.
    pub fn done(&self, request: u64, hosts: Vec<HostProgress>) {
        let _ = self.commands.send(Command::Done { request, hosts });
    }

    /// Ends the request, approved or not, with an error the phone shows.
    pub fn fail(&self, request: u64, message: String) {
        let _ = self.commands.send(Command::Fail { request, message });
    }

    fn answer(&self, command: impl FnOnce(Sender<bool>) -> Command) -> bool {
        // No buffer: an answer counts only once this thread took it.
        let (reply, answer) = crossbeam_channel::bounded(0);
        self.commands.send(command(reply)).is_ok()
            && answer.recv_timeout(REPLY_TIMEOUT).unwrap_or(false)
    }

    /// Ends the code, lets the phone hear what was already said, and closes the endpoint. Can
    /// block for a few seconds. Idempotent.
    pub fn stop(&self) {
        let _ = self.stop.send(true);
        let Some(rt) = self.rt.lock().take() else {
            return;
        };
        let _ = self.ended.recv_timeout(STOP_TIMEOUT);
        match self.endpoint.lock().take() {
            Some(endpoint) => crate::shutdown_runtime_safely(rt, endpoint, SHUTDOWN_TIMEOUT),
            None => rt.shutdown_background(),
        }
    }
}

impl Drop for PairHost {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn accept_loop(endpoint: Endpoint, wire: mpsc::Sender<Wire>) {
    let mut tasks = JoinSet::new();
    let mut unproven: VecDeque<AbortHandle> = VecDeque::new();
    while let Some(incoming) = endpoint.accept().await {
        while tasks.try_join_next().is_some() {}
        unproven.retain(|task| !task.is_finished());
        if unproven.len() >= MAX_UNPROVEN
            && let Some(oldest) = unproven.pop_front()
        {
            oldest.abort();
        }
        let wire = wire.clone();
        unproven.push_back(tasks.spawn(async move {
            if let Ok(Some(hello)) = tokio::time::timeout(PROOF_TIMEOUT, hello(incoming)).await {
                let _ = wire.send(hello).await;
            }
        }));
    }
}

async fn hello(incoming: Incoming) -> Option<Wire> {
    let conn = incoming.await.ok()?;
    let (send, mut recv) = conn.accept_bi().await.ok()?;
    let refusal = match read_frame(&mut recv).await {
        Ok(PhoneMessage::Hello {
            v: PAIR_VERSION,
            secret,
        }) => match PairSecret::decode(&secret) {
            Some(secret) => {
                return Some(Wire::Hello {
                    conn,
                    send,
                    recv,
                    secret,
                });
            }
            None => CLOSE_BAD_CODE,
        },
        Ok(PhoneMessage::Hello { .. }) => CLOSE_UNSUPPORTED,
        _ => CLOSE_PROTOCOL,
    };
    close(&conn, refusal);
    None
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

/// The phone that presented a code. It alone may present that code again.
struct Bound {
    peer: PeerId,
    secret: PairSecret,
    returns: u32,
    /// Set while the phone is away and not approved.
    until: Option<Instant>,
}

impl Bound {
    fn expired(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now >= until)
    }
}

struct Open {
    endpoint: Endpoint,
    accepting: AbortHandle,
}

enum Phase {
    /// No code is active.
    Idle,
    /// The endpoint is getting ready.
    Opening(u64),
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
        request: u64,
        link: Option<Link>,
        last: Option<HostMessage>,
        /// The host heard about a second device.
        warned: bool,
    },
}

struct Session {
    cfg: PairHostConfig,
    relay_mode: RelayMode,
    /// Used once `relay_mode`'s relay refused.
    fallback: Option<RelayMode>,
    relay_refused: bool,
    endpoint: Option<Open>,
    shared_endpoint: Arc<Mutex<Option<Endpoint>>>,
    events: Sender<PairHostEvent>,
    wire: mpsc::Sender<Wire>,
    /// Links still delivering what was said on them.
    writers: JoinSet<()>,
    next_id: u64,
    /// Codes nobody presented: the one shown now, last, and earlier ones that still work.
    codes: Vec<Code>,
    bound: Option<Bound>,
    relay_lost: Option<Instant>,
    /// The host waits for a code that the relay's absence held back.
    code_due: bool,
    /// The payload a phone gets with [`HostMessage::Ready`].
    offer: Arc<Mutex<Option<Offer>>>,
    phase: Phase,
}

impl Session {
    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut wire: mpsc::Receiver<Wire>,
        mut stop: watch::Receiver<bool>,
    ) {
        self.open();
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                // Before commands: a second device that is already here counts before an approval.
                Some(event) = wire.recv() => self.wire(event),
                command = commands.recv() => match command {
                    Some(command) => self.command(command),
                    None => break,
                },
                _ = tick.tick() => self.tick(),
            }
        }
        // What the caller said before stopping still reaches the phone; nothing new is approved.
        while let Ok(command) = commands.try_recv() {
            if matches!(
                command,
                Command::Progress { .. }
                    | Command::Done { .. }
                    | Command::Fail { .. }
                    | Command::Decline { .. }
            ) {
                self.command(command);
            }
        }
        self.leave();
        let writers = std::mem::take(&mut self.writers);
        if let Some(open) = self.endpoint.take() {
            retire(open, writers).await;
        }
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
        let addr = self.endpoint.as_ref()?.endpoint.addr();
        addr.relay_urls().next().map(ToString::to_string)
    }

    fn relay_connected(&self) -> bool {
        self.endpoint.as_ref().is_some_and(|open| {
            let relays = open.endpoint.home_relay_status().get();
            relays.iter().any(|relay| relay.is_connected())
        })
    }

    /// Whether the relay refuses the endpoint it let in before.
    fn relay_denied(&self) -> bool {
        !self.relay_refused
            && self
                .endpoint
                .as_ref()
                .is_some_and(|open| denied(&open.endpoint.home_relay_status().get()))
    }

    /// Forgets every code and lets go of the phone.
    fn leave(&mut self) {
        self.let_go(CLOSE_ENDED);
    }

    fn let_go(&mut self, code: u32) {
        self.codes.clear();
        self.bound = None;
        // An approved phone's link closes once it delivered what is queued.
        if let Phase::Reviewing { link, .. } = std::mem::replace(&mut self.phase, Phase::Idle) {
            close(&link.conn, code);
        }
    }

    fn end(&mut self, end: PairEnd, code: u32) {
        self.let_go(code);
        self.emit(PairHostEvent::Ended(end));
    }

    /// Starts over on a new endpoint: whoever knew the last one's id cannot disturb this one.
    fn open(&mut self) {
        self.open_on(self.relay_mode.clone(), self.fallback.clone(), false);
    }

    /// `refused`: `relay_mode` already stands in for the relay that refused.
    fn open_on(&mut self, relay_mode: RelayMode, fallback: Option<RelayMode>, refused: bool) {
        self.leave();
        if let Some(open) = self.endpoint.take() {
            tokio::spawn(retire(open, std::mem::take(&mut self.writers)));
        }
        let opening = self.id();
        self.phase = Phase::Opening(opening);
        let online_timeout = (!self.cfg.disable_relay).then_some(self.cfg.online_timeout);
        let wire = self.wire.clone();
        tokio::spawn(async move {
            let mut endpoint = bind(relay_mode, online_timeout).await;
            let relay_refused = refused || matches!(endpoint, Err(PairEnd::Refused));
            if matches!(endpoint, Err(PairEnd::Refused))
                && let Some(public) = fallback
            {
                log::info!("thurm-pair: the relay refused the pairing endpoint; using n0's");
                endpoint = bind(public, online_timeout).await;
            }
            if relay_refused && matches!(endpoint, Err(PairEnd::Offline)) {
                endpoint = Err(PairEnd::Refused);
            }
            let _ = wire
                .send(Wire::Opened {
                    opening,
                    endpoint,
                    relay_refused,
                })
                .await;
        });
    }

    fn opened(&mut self, opening: u64, endpoint: Result<Endpoint, PairEnd>, relay_refused: bool) {
        if !matches!(self.phase, Phase::Opening(current) if current == opening) {
            if let Ok(endpoint) = endpoint {
                tokio::spawn(async move { endpoint.close().await });
            }
            return;
        }
        self.relay_refused = relay_refused;
        match endpoint {
            Ok(endpoint) => {
                *self.shared_endpoint.lock() = Some(endpoint.clone());
                let accepting =
                    tokio::spawn(accept_loop(endpoint.clone(), self.wire.clone())).abort_handle();
                self.endpoint = Some(Open {
                    endpoint,
                    accepting,
                });
                self.issue();
            }
            Err(end) => self.end(end, CLOSE_ENDED),
        }
    }

    fn issue(&mut self) {
        let Some(open) = &self.endpoint else {
            return self.end(PairEnd::Broken, CLOSE_ENDED);
        };
        let endpoint_id = PeerId::from_inner(open.endpoint.id());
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
        self.relay_lost = None;
        self.code_due = false;
        self.phase = Phase::Waiting;
        self.emit(PairHostEvent::Code {
            ticket: PairTicket {
                endpoint_id,
                relay_url,
                secret,
            },
            shown_for: self.cfg.renew_after,
            relay_refused: self.relay_refused,
        });
    }

    fn tick(&mut self) {
        while self.writers.try_join_next().is_some() {}
        let now = Instant::now();
        self.codes.retain(|c| c.expires_at > now);
        if self.bound.as_ref().is_some_and(|b| b.expired(now)) {
            self.bound = None;
        }
        match &self.phase {
            Phase::Waiting if self.fallback.is_some() && self.relay_denied() => {
                if let Some(public) = self.fallback.clone() {
                    self.emit(PairHostEvent::Withdrawn);
                    self.open_on(public, None, true);
                }
            }
            Phase::Waiting if !self.cfg.disable_relay && !self.relay_connected() => {
                let since = *self.relay_lost.get_or_insert(now);
                if now - since > RELAY_GRACE {
                    let end = if self.relay_refused {
                        PairEnd::Refused
                    } else {
                        PairEnd::Offline
                    };
                    self.end(end, CLOSE_ENDED);
                }
            }
            Phase::Waiting => {
                self.relay_lost = None;
                let relay_url = self.relay_url();
                let stale = self.code_due
                    || self.codes.last().is_none_or(|shown| {
                        now >= shown.renew_at
                            || (relay_url.is_some() && relay_url != shown.relay_url)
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
        if let Some(bound) = &mut self.bound {
            bound.until = Some(Instant::now() + self.cfg.valid_for);
        }
        self.emit(PairHostEvent::Disconnected);
        self.phase = Phase::Waiting;
        self.code_due = true;
        // Without a relay nobody could use a new code: `tick` shows one when it is back.
        if self.cfg.disable_relay || self.relay_connected() {
            self.issue();
        }
    }

    fn wire(&mut self, event: Wire) {
        match event {
            Wire::Opened {
                opening,
                endpoint,
                relay_refused,
            } => self.opened(opening, endpoint, relay_refused),
            Wire::Hello {
                conn,
                send,
                recv,
                secret,
            } => self.hello(conn, send, recv, secret),
            Wire::Register {
                link,
                registration,
                replace,
            } => self.register(link, registration, replace),
            Wire::Gone { link: gone } => match &mut self.phase {
                Phase::Reviewing { link, .. } if link.id == gone => self.lost(),
                Phase::Approved { link, .. } if link.as_ref().is_some_and(|l| l.id == gone) => {
                    *link = None;
                }
                _ => {}
            },
        }
    }

    fn hello(&mut self, conn: Connection, send: SendStream, recv: RecvStream, secret: PairSecret) {
        let peer = PeerId::from_inner(conn.remote_id());
        let now = Instant::now();
        let fresh = self
            .codes
            .iter()
            .position(|c| c.expires_at > now && c.secret.matches(&secret));
        if self.bound.as_ref().is_some_and(|b| b.expired(now)) {
            self.bound = None;
        }
        let bound = self
            .bound
            .as_ref()
            .is_some_and(|b| b.secret.matches(&secret));
        if fresh.is_none() && !bound {
            return close(&conn, CLOSE_BAD_CODE);
        }
        let held = matches!(self.phase, Phase::Reviewing { .. } | Phase::Approved { .. });
        let owner = self.bound.as_ref().is_some_and(|b| b.peer == peer);
        // A code is for one device. While a phone holds one, so is any other code still out there.
        if !owner && (bound || held) {
            close(&conn, CLOSE_TWO_DEVICES);
            match &mut self.phase {
                Phase::Approved { warned, .. } => {
                    if !std::mem::replace(warned, true) {
                        self.emit(PairHostEvent::SecondDevice);
                    }
                }
                _ => self.end(PairEnd::TwoDevices, CLOSE_TWO_DEVICES),
            }
            return;
        }
        if let Some(fresh) = fresh {
            self.codes.remove(fresh);
        }
        let returns = match &self.bound {
            Some(bound) if owner => bound.returns + 1,
            _ => 0,
        };
        if returns > MAX_RETURNS {
            close(&conn, CLOSE_PROTOCOL);
            if !matches!(self.phase, Phase::Approved { .. }) {
                self.end(PairEnd::Broken, CLOSE_PROTOCOL);
            }
            return;
        }
        self.bound = Some(Bound {
            peer,
            secret,
            returns,
            until: None,
        });
        if matches!(self.phase, Phase::Approved { .. }) {
            return self.rejoin(conn, send, recv);
        }
        if let Phase::Reviewing { link, .. } = &self.phase {
            close(&link.conn, CLOSE_ENDED);
            self.emit(PairHostEvent::Disconnected);
        }
        let link = self.link(conn, send, recv);
        let (offer, payload) = self.offer.lock().clone().map(|o| (o.id, o.payload)).unzip();
        link.send(HostMessage::Ready { payload });
        self.phase = Phase::Reviewing {
            link,
            since: now,
            request: None,
        };
        self.emit(PairHostEvent::Connected { offer });
    }

    /// The approved phone is back: tell it where things stand.
    fn rejoin(&mut self, conn: Connection, send: SendStream, recv: RecvStream) {
        let fresh = self.link(conn, send, recv);
        if let Phase::Approved { link, last, .. } = &mut self.phase {
            fresh.send(last.clone().unwrap_or(HostMessage::WaitingForApproval));
            if !is_final(last.as_ref()) {
                *link = Some(fresh);
            }
        }
    }

    fn link(&mut self, conn: Connection, send: SendStream, recv: RecvStream) -> Link {
        let id = self.id();
        let (outbox, queued) = mpsc::channel(OUTBOX);
        self.writers.spawn(write_loop(conn.clone(), send, queued));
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
        // One request at a time: the one on screen must not change under the user's pointer.
        if request.is_some()
            || registration.len() > MAX_REGISTRATION
            || !names_only(&registration, &endpoint_id)
        {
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
            Command::NewCode => self.open(),

            Command::Ask { request, reply } => {
                let link = self.requested(request);
                let _ = reply.send_timeout(link.is_some(), HANDOFF);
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
                let _ = reply.send_timeout(link.is_some(), HANDOFF);
                if let Some(link) = link {
                    link.send(HostMessage::NameTaken { suggested });
                    if let Phase::Reviewing { request, since, .. } = &mut self.phase {
                        *request = None;
                        *since = Instant::now();
                    }
                }
            }
            Command::Approve { request, reply } => {
                // Answer first: a caller that stopped waiting was told no, so nothing is approved.
                let approved = self.requested(request).is_some();
                if reply.send_timeout(approved, HANDOFF).is_ok()
                    && approved
                    && let Phase::Reviewing { link, .. } =
                        std::mem::replace(&mut self.phase, Phase::Idle)
                {
                    self.phase = Phase::Approved {
                        request,
                        link: Some(link),
                        last: None,
                        warned: false,
                    };
                }
            }
            Command::Decline { request, reply } => {
                let declined = self.requested(request).is_some();
                if declined {
                    self.finish(HostMessage::Declined);
                }
                let _ = reply.send_timeout(declined, HANDOFF);
            }
            Command::Progress { request, progress } => {
                if let Phase::Approved {
                    request: approved,
                    link,
                    last,
                    ..
                } = &mut self.phase
                    && *approved == request
                    && !is_final(last.as_ref())
                {
                    let message = HostMessage::Progress(progress);
                    if let Some(link) = link {
                        link.send(message.clone());
                    }
                    *last = Some(message);
                }
            }
            Command::Done { request, hosts } => {
                if self.approved(request) {
                    self.finish(HostMessage::Done { hosts });
                }
            }
            Command::Fail { request, message } => {
                if self.approved(request) || self.requested(request).is_some() {
                    self.finish(HostMessage::Failed { message });
                }
            }
        }
    }

    fn approved(&self, id: u64) -> bool {
        matches!(&self.phase, Phase::Approved { request, .. } if *request == id)
    }

    /// The link of the phone whose current request is `id`.
    fn requested(&self, id: u64) -> Option<&Link> {
        match &self.phase {
            Phase::Reviewing {
                link,
                request: Some(current),
                ..
            } if *current == id && link.conn.close_reason().is_none() => Some(link),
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
            Phase::Approved {
                request,
                link,
                last,
                warned,
            } => {
                let last = if is_final(last.as_ref()) {
                    last
                } else {
                    Some(message)
                };
                if let (Some(link), Some(last)) = (link, &last) {
                    link.send(last.clone());
                }
                self.phase = Phase::Approved {
                    request,
                    link: None,
                    last,
                    warned,
                };
            }
            other => self.phase = other,
        }
    }
}

/// The relays without UDP address discovery, which takes three seconds where UDP is filtered and
/// is of no use to an endpoint without direct paths.
fn relay_only(mode: &RelayMode) -> RelayMode {
    let relays: Vec<_> = mode.relay_map().relays();
    RelayMode::Custom(
        relays
            .into_iter()
            .map(|relay| {
                let mut relay = RelayConfig::clone(&relay);
                relay.quic = None;
                relay
            })
            .collect(),
    )
}

async fn bind(
    relay_mode: RelayMode,
    online_timeout: Option<Duration>,
) -> Result<Endpoint, PairEnd> {
    // No direct paths: they would add nothing here, and make the phone ask for local network access.
    let mut builder = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .relay_mode(relay_mode)
        .secret_key(generate_secret_key())
        .alpns(vec![PAIR_ALPN.to_vec()]);
    if online_timeout.is_none() {
        builder = builder
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
            .map_err(|_| PairEnd::Broken)?;
    }
    let endpoint = builder.bind().await.map_err(|e| {
        log::warn!("thurm-pair: could not open an endpoint: {e}");
        PairEnd::Broken
    })?;
    if let Some(timeout) = online_timeout {
        let online = async {
            tokio::select! {
                () = endpoint.online() => Ok(()),
                () = refused(&endpoint) => Err(PairEnd::Refused),
            }
        };
        let online = tokio::time::timeout(timeout, online).await;
        if let Err(end) = online.unwrap_or(Err(PairEnd::Offline)) {
            endpoint.close().await;
            return Err(end);
        }
    }
    Ok(endpoint)
}

fn denied(relays: &[iroh::endpoint::RelayStatus]) -> bool {
    relays.iter().any(|r| r.auth_denied_reason().is_some())
}

/// Returns once a relay denied `endpoint` access.
async fn refused(endpoint: &Endpoint) {
    let mut relays = endpoint.home_relay_status();
    let mut now = relays.get();
    while !denied(&now) {
        now = match relays.updated().await {
            Ok(now) => now,
            Err(_) => return std::future::pending().await,
        };
    }
}

/// Closes an endpoint once its links delivered what was said on them.
async fn retire(open: Open, mut writers: JoinSet<()>) {
    open.accepting.abort();
    let drain = async { while writers.join_next().await.is_some() {} };
    let _ = tokio::time::timeout(CLOSE_LINGER, drain).await;
    let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, open.endpoint.close()).await;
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
    // Closing discards what the phone has not read, so it closes, once it read the last word.
    if send.finish().is_ok() {
        let _ = tokio::time::timeout(CLOSE_LINGER, conn.closed()).await;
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
    /// The host refused what this phone sent. Trying again will not help.
    Refused,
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
    /// Cleared before [`PairPhoneEvent::Closed`] is reported.
    open: Arc<AtomicBool>,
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
        let open = Arc::new(AtomicBool::new(true));
        let still_open = open.clone();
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
                    still_open.store(false, Ordering::Release);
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
                still_open.store(false, Ordering::Release);
                let _ = events.send(PairPhoneEvent::Closed(why));
            });
            // One future, so a host that stops reading cannot hold up `close`.
            let writes = async {
                while let Some(message) = queued.recv().await {
                    if write_frame(&mut send, &message).await.is_err() {
                        return;
                    }
                }
            };
            tokio::select! {
                biased;
                _ = stopped.changed() => reader.abort(),
                _ = conn.closed() => return,
                () = writes => {}
            }
            close(&conn, CLOSE_DONE);
        });
        Ok((
            Self {
                outbox,
                stop,
                open,
                _client: client.clone(),
            },
            event_rx,
        ))
    }

    /// Asks the host to add this phone. Send it again to answer [`HostMessage::NameTaken`].
    /// False when it cannot be sent: too long, or the connection has ended.
    #[must_use]
    pub fn register(&self, registration: String, replace: bool) -> bool {
        registration.len() <= MAX_REGISTRATION
            && self.open.load(Ordering::Acquire)
            && self
                .outbox
                .send(PhoneMessage::Register {
                    registration,
                    replace,
                })
                .is_ok()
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
        Ok(CLOSE_PROTOCOL) => PairClosed::Refused,
        Ok(CLOSE_TWO_DEVICES) => PairClosed::TwoDevices,
        Ok(CLOSE_UNSUPPORTED) => PairClosed::Unsupported,
        Ok(CLOSE_ENDED) => PairClosed::Ended,
        _ => PairClosed::Lost,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends `bytes` over a loopback stream and reads one frame from it.
    async fn read(bytes: Vec<u8>) -> Result<String, IrohError> {
        let host = bind(RelayMode::Disabled, None).await.unwrap();
        let phone = bind(RelayMode::Disabled, None).await.unwrap();
        let addr = host.addr();
        let sender = tokio::spawn(async move {
            let conn = phone.connect(addr, PAIR_ALPN).await.unwrap();
            let (mut send, _recv) = conn.open_bi().await.unwrap();
            // The reader may refuse before everything is written.
            let _ = send.write_all(&bytes).await;
            conn.closed().await;
        });
        let conn = host.accept().await.unwrap().await.unwrap();
        let (_send, mut recv) = conn.accept_bi().await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut recv))
            .await
            .expect("a frame is judged by its length alone");
        close(&conn, CLOSE_DONE);
        sender.await.unwrap();
        got
    }

    #[tokio::test]
    async fn frames_up_to_the_limit_are_read_and_longer_ones_refused_unread() {
        assert_eq!(MAX_FRAME, 64 * 1024);
        let text = "x".repeat(MAX_FRAME - 2);
        let body = serde_json::to_vec(&text).unwrap();
        assert_eq!(body.len(), MAX_FRAME);
        let mut largest = u32::try_from(MAX_FRAME).unwrap().to_be_bytes().to_vec();
        largest.extend(&body);
        assert_eq!(read(largest).await.unwrap(), text);

        let too_long = u32::try_from(MAX_FRAME + 1).unwrap().to_be_bytes().to_vec();
        let error = read(too_long).await.unwrap_err();
        assert!(error.to_string().contains("too long"), "{error}");
    }

    /// A relay for everyone, or for one endpoint that is nobody here.
    async fn relay(everyone: bool) -> (thurm_iroh_relay::RunningRelay, RelayMode) {
        relay_on(everyone, 0).await.unwrap()
    }

    async fn relay_on(
        everyone: bool,
        port: u16,
    ) -> Result<(thurm_iroh_relay::RunningRelay, RelayMode), String> {
        let local = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
        let nobody = generate_secret_key().public();
        let server = thurm_iroh_relay::spawn_server(&thurm_iroh_relay::ResolvedConfig {
            dev: true,
            behind_tls_proxy: false,
            http_bind: local,
            https_bind: None,
            quic_bind: None,
            quic_addr_discovery: false,
            tls_mode: thurm_iroh_relay::TlsMode::None,
            cert: None,
            key: None,
            hostnames: Vec::new(),
            acme_contact: None,
            acme_cache_dir: None,
            acme_staging: false,
            allow_peers: (!everyone).then_some(nobody).into_iter().collect(),
            allow_peers_file: None,
            access_token_env: None,
            allow_all: everyone,
            client_rx_bytes_per_sec: None,
            client_rx_burst_bytes: None,
            relay_urls: Vec::new(),
        })
        .await?;
        let url = format!("http://{}", server.http_addr().unwrap());
        Ok((server, relay_at(&url)))
    }

    fn relay_at(url: &str) -> RelayMode {
        relay_only(&RelayMode::custom([url.parse().unwrap()]))
    }

    /// The first event of a host on `own`, with `public` in place of n0's relays.
    async fn first_event(own: &RelayMode, public: &RelayMode, timeout: Duration) -> PairHostEvent {
        let cfg = PairHostConfig {
            online_timeout: timeout,
            ..Default::default()
        };
        let (host, events) = PairHost::start_on(cfg, own.clone(), Some(public.clone())).unwrap();
        tokio::task::spawn_blocking(move || {
            let event = events.recv_timeout(Duration::from_secs(30)).unwrap();
            host.stop();
            event
        })
        .await
        .unwrap()
    }

    fn is_on(ticket: &PairTicket, relay: &RelayMode) -> bool {
        let url = relay.relay_map().urls::<Vec<_>>()[0].to_string();
        ticket.relay_url == Some(url)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_relay_that_refuses_pairing_is_replaced_by_public_ones() {
        let (_open, open) = relay(true).await;
        let (_strict, strict) = relay(false).await;
        let (_public, public) = relay(true).await;
        let dead = relay_at("http://127.0.0.1:1");
        let (long, short) = (Duration::from_secs(20), Duration::from_secs(2));

        let event = first_event(&open, &public, long).await;
        assert!(
            matches!(&event, PairHostEvent::Code { ticket, relay_refused: false, .. } if is_on(ticket, &open)),
            "{event:?}"
        );
        let started = Instant::now();
        let event = first_event(&strict, &public, long).await;
        assert!(
            matches!(&event, PairHostEvent::Code { ticket, relay_refused: true, .. } if is_on(ticket, &public)),
            "{event:?}"
        );
        assert!(started.elapsed() < long, "a refusal is not waited out");
        let event = first_event(&dead, &public, short).await;
        assert!(
            matches!(event, PairHostEvent::Ended(PairEnd::Offline)),
            "a relay that is down is not replaced: {event:?}"
        );
        for unusable in [&dead, &strict] {
            let event = first_event(&strict, unusable, short).await;
            assert!(
                matches!(event, PairHostEvent::Ended(PairEnd::Refused)),
                "{event:?}"
            );
        }
    }

    async fn next(events: &Receiver<PairHostEvent>) -> PairHostEvent {
        let events = events.clone();
        tokio::task::spawn_blocking(move || events.recv_timeout(Duration::from_secs(30)).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_phone_pairs_with_the_code_a_refusal_led_to() {
        let (_strict, strict) = relay(false).await;
        let (_public, public) = relay(true).await;
        let (host, events) =
            PairHost::start_on(PairHostConfig::default(), strict, Some(public.clone())).unwrap();
        let PairHostEvent::Code { ticket, .. } = next(&events).await else {
            panic!("no code");
        };
        let phone = bind(public, Some(Duration::from_secs(20))).await.unwrap();
        let relay = ticket.relay_url.as_ref().unwrap().parse().unwrap();
        let id = ticket.endpoint_id.to_string().parse().unwrap();
        let addr = iroh::EndpointAddr::new(id).with_relay_url(relay);
        let conn = phone.connect(addr, PAIR_ALPN).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let hello = PhoneMessage::Hello {
            v: PAIR_VERSION,
            secret: ticket.secret.encode(),
        };
        write_frame(&mut send, &hello).await.unwrap();
        let ready: HostMessage = read_frame(&mut recv).await.unwrap();
        assert!(matches!(ready, HostMessage::Ready { .. }), "{ready:?}");
        let register = PhoneMessage::Register {
            registration: format!("{REGISTRATION_PREFIX}{} iPhone", phone.id()),
            replace: false,
        };
        write_frame(&mut send, &register).await.unwrap();
        let request = loop {
            match next(&events).await {
                PairHostEvent::Request(request) => break request.id,
                PairHostEvent::Connected { .. } => {}
                other => panic!("{other:?}"),
            }
        };
        let host = tokio::task::spawn_blocking(move || {
            assert!(host.approve(request));
            host.done(request, Vec::new());
            host
        })
        .await
        .unwrap();
        let done: HostMessage = read_frame(&mut recv).await.unwrap();
        assert!(matches!(done, HostMessage::Done { .. }), "{done:?}");
        tokio::task::spawn_blocking(move || host.stop())
            .await
            .unwrap();
    }

    /// A relay on the port of one that just stopped, which is free again in a moment.
    async fn reopen(everyone: bool, port: u16) -> thurm_iroh_relay::RunningRelay {
        for _ in 0..50 {
            if let Ok((server, _)) = relay_on(everyone, port).await {
                return server;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("port {port} stayed taken");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_relay_that_starts_refusing_is_replaced_too() {
        let (open, own) = relay(true).await;
        let (_public, public) = relay(true).await;
        let port = open.http_addr().unwrap().port();
        let (host, events) =
            PairHost::start_on(PairHostConfig::default(), own.clone(), Some(public.clone()))
                .unwrap();
        let first = next(&events).await;
        assert!(
            matches!(&first, PairHostEvent::Code { ticket, relay_refused: false, .. } if is_on(ticket, &own)),
            "{first:?}"
        );
        open.shutdown().await.unwrap();
        let strict = reopen(false, port).await;
        let gone = next(&events).await;
        assert!(matches!(gone, PairHostEvent::Withdrawn), "{gone:?}");
        let second = next(&events).await;
        assert!(
            matches!(&second, PairHostEvent::Code { ticket, relay_refused: true, .. } if is_on(ticket, &public)),
            "{second:?}"
        );

        strict.shutdown().await.unwrap();
        let _open = reopen(true, port).await;
        host.new_code();
        let third = next(&events).await;
        assert!(
            matches!(&third, PairHostEvent::Code { ticket, relay_refused: false, .. } if is_on(ticket, &own)),
            "a new code tries the user's relay again: {third:?}"
        );
        tokio::task::spawn_blocking(move || host.stop())
            .await
            .unwrap();
    }
}
