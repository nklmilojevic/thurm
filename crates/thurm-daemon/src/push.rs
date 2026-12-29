//! Agent notices for the iOS app's lock screen. The app registers its device here (relay URL,
//! device id, secret); each notice is posted to the relay, which holds the APNs key, signed
//! with the device's secret. A notice carries the pane's title and what it wants (permission
//! or attention), never terminal content.
//!
//! The app can also follow an agent in a Live Activity: the activity's push token is kept
//! with the pane, and the agent's state (status, pane title, since when) is posted for it on
//! every change, until the agent leaves or the pane closes.
//!
//! When a pane is read (on the Mac, or on another phone), the devices it sent notices to hear
//! of it (`POST /v1/read`), so the notices leave their lock screens too. Notices carry a
//! sequence number and a read the last one it covers: a read arriving late (iOS delays silent
//! pushes) leaves a newer notice standing.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, KeyInit, Mac};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use thurm_proto::PaneId;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Device {
    pub device: String,
    pub relay: String,
    pub secret: String,
    /// What the app calls this daemon.
    pub host: String,
    pub name: String,
    /// Per-device alert filter and Push-to-Start Live Activity preference.
    #[serde(default)]
    pub rules: thurm_proto::PushRules,
    /// Monotonic generation bumped when `rules.push_to_start` changes so a stale `410`
    /// `ActivityGone` from an earlier rule toggle cannot clobber a newer `push_to_start = true`.
    #[serde(skip)]
    pub(crate) push_start_gen: u64,
}

impl PartialEq for Device {
    fn eq(&self, other: &Self) -> bool {
        self.device == other.device
            && self.relay == other.relay
            && self.secret == other.secret
            && self.host == other.host
            && self.name == other.name
            && self.rules == other.rules
    }
}

impl Device {
    /// Same registration fields sent by `RegisterPushDevice` (ignoring `rules`).
    pub(crate) fn same_registration(&self, other: &Device) -> bool {
        self.device == other.device
            && self.relay == other.relay
            && self.secret == other.secret
            && self.host == other.host
            && self.name == other.name
    }

    /// Same relay authentication identity (`device`, `relay`, `secret`).
    pub(crate) fn same_identity(&self, other: &Device) -> bool {
        self.device == other.device && self.relay == other.relay && self.secret == other.secret
    }
}

/// A Live Activity following a pane's agent.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Follow {
    pub device: String,
    pub pane: PaneId,
    pub token: String,
    /// The state last sent, to send only changes.
    #[serde(default)]
    pub last: Option<ActivityState>,
    /// Monotonic follow instance ID so a stale `X-Thurm-Activity: unknown` response from an
    /// earlier follow or device registration cannot prune a replacement follow with the same
    /// `(device, token)`.
    #[serde(default)]
    pub generation: u64,
}

/// What a Live Activity shows: structured status and git/progress metadata, never raw terminal
/// content or verbatim permission requests.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ActivityState {
    /// The agent's name ("Claude Code").
    pub agent: String,
    /// working, needs_input, permission, done, error or idle.
    pub status: String,
    pub title: String,
    /// When the status began (Unix seconds).
    pub since: u64,
    pub permission: Option<u64>,
    /// Current git branch of the pane's working tree, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Uncommitted git additions/deletions, when non-zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<u32>,
    /// Concise status/phase summary (OSC 7501 program lead or hook message).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Deterministic progress percentage (0..=100), when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    /// Progress state ("normal", "error", "indeterminate", "paused"), when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_state: Option<String>,
    /// Last finished turn duration in whole seconds (when `status == "done"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_seconds: Option<u32>,
    /// Completed turns in this session, when > 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns: Option<u32>,
    /// OSC 7501 blocked kind ("permission", "question", "auth") when `status == "needs_input"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_kind: Option<String>,
    /// Whether `[agents.policy]` escalated this permission prompt for urgent attention.
    #[serde(default, skip_serializing_if = "is_false")]
    pub escalated: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl ActivityState {
    /// Whether any optional enrichment field beyond the original 5-field relay schema is set.
    fn has_enrichment(&self) -> bool {
        self.branch.is_some()
            || self.added.is_some()
            || self.removed.is_some()
            || self.detail.is_some()
            || self.progress.is_some()
            || self.progress_state.is_some()
            || self.turn_seconds.is_some()
            || self.turns.is_some()
            || self.blocked_kind.is_some()
            || self.escalated
    }

    /// Core 5-field payload compatible with older relays that reject optional enrichment keys.
    fn minimal(&self) -> ActivityState {
        ActivityState {
            agent: self.agent.clone(),
            status: self.status.clone(),
            title: self.title.clone(),
            since: self.since,
            permission: self.permission,
            ..Default::default()
        }
    }

    fn progress_bucket(&self) -> Option<u8> {
        self.progress.map(|p| if p >= 100 { 4 } else { p / 25 })
    }

    /// Nothing worth an update: same status, agent, prompt, blocked kind, and coarse progress
    /// milestone (plus non-working detail). Noisy title, git diff, and minor progress ticks ride
    /// along with the next state change so APNs update budgets stay healthy.
    fn same_as(&self, other: &ActivityState) -> bool {
        self.status == other.status
            && self.agent == other.agent
            && self.permission == other.permission
            && self.blocked_kind == other.blocked_kind
            && self.progress_state == other.progress_state
            && self.progress_bucket() == other.progress_bucket()
            && self.escalated == other.escalated
            && (self.status == "working" || self.detail == other.detail)
    }
}

/// A title for the lock screen: without the spinners agents animate in it (braille, circles,
/// stars), so it doesn't flicker or change for nothing.
pub fn clean_title(title: &str) -> String {
    let spinner =
        |c: char| ('\u{2800}'..='\u{28FF}').contains(&c) || "◐◓◑◒◴◷◶◵✳✶✻✽✢✺·•⋯…".contains(c);
    let words: Vec<&str> = title
        .split_whitespace()
        .filter(|w| !w.chars().all(spinner))
        .collect();
    let joined = words.join(" ");
    joined
        .trim_matches(|c: char| c == '|' || c == '-' || c == ':' || c.is_whitespace())
        .chars()
        .take(120)
        .collect()
}

/// A pane was read: its notices on these devices, up to sequence number `seq`, are stale.
struct ReadJob {
    pane: PaneId,
    seq: u64,
    devices: Vec<Device>,
}

struct ActivityJob {
    device: Device,
    token: String,
    pane: PaneId,
    generation: u64,
    push_start_gen: u64,
    state: ActivityState,
    end: bool,
    start: bool,
}

/// Maximum simultaneous Live Activities (followed + pending Push-to-Start) per device.
const MAX_DEVICE_ACTIVITIES: usize = 4;
/// How long an un-adopted Push-to-Start attempt suppresses duplicate `"start"` posts.
const PENDING_START_TTL: Duration = Duration::from_secs(45 * 60);
/// How long a relay worker remembers that its relay rejected enriched `/v1/activity` fields with
/// HTTP 400 and accepted the 5-field minimal payload, avoiding repeated 400 retries while still
/// re-probing after relay upgrades.
const STRICT_RELAY_TTL: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy, Debug)]
struct PendingStart {
    started_at: std::time::Instant,
    generation: u64,
}

fn allows_notice(rules: &thurm_proto::PushRules, notice: &Notice) -> bool {
    if !rules.enabled {
        return false;
    }
    let kind = notice
        .kind
        .or_else(|| notice.permission.map(|_| NoticeKind::Permission));
    match kind {
        Some(NoticeKind::Permission) => rules.permission,
        Some(NoticeKind::NeedsInput) => rules.needs_input,
        Some(NoticeKind::Done) => rules.done,
        Some(NoticeKind::Error) => rules.error,
        None => true,
    }
}

fn is_start_status(status: &str) -> bool {
    matches!(status, "working" | "needs_input" | "permission")
}

/// Classification of an agent notification, used for alert copy and relay metadata.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    Permission,
    NeedsInput,
    Done,
    Error,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Notice {
    pub pane: PaneId,
    pub title: String,
    /// The permission prompt to answer, when that is what the agent wants.
    pub permission: Option<u64>,
    /// What kind of agent state triggered the notice (optional for older callers).
    pub kind: Option<NoticeKind>,
    /// Whether `[agents.policy]` escalated this notice for urgent delivery.
    pub escalated: bool,
}

/// Maximum registered push devices kept by the daemon.
const MAX_DEVICES: usize = 64;
/// Maximum coalesced `(pane, device_id)` read notifications queued while the relay is busy.
const MAX_PENDING_READS: usize = 256;
/// Maximum number of per-relay delivery worker threads kept by [`Pusher`].
const MAX_RELAY_WORKERS: usize = 16;
/// Bounded notice queue depth per relay worker before backpressure drops new notices.
const PER_RELAY_NOTICE_QUEUE: usize = 64;

/// Normalizes a relay URL into a worker map key: trims whitespace and trailing `/`,
/// lowercases scheme and host (including IPv6 bracketed literals), and preserves port and path.
pub(crate) fn normalize_relay_key(relay: &str) -> String {
    let trimmed = relay.trim().trim_end_matches('/');
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return trimmed.to_ascii_lowercase();
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let norm_auth = if let Some(after_bracket) = authority.strip_prefix('[') {
        if let Some((addr, suffix)) = after_bracket.split_once(']') {
            format!("[{}]{suffix}", addr.to_ascii_lowercase())
        } else {
            authority.to_ascii_lowercase()
        }
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        format!("{}:{port}", host.to_ascii_lowercase())
    } else {
        authority.to_ascii_lowercase()
    };
    let norm_path = path.trim_end_matches('/');
    format!("{}://{norm_auth}{norm_path}", scheme.to_ascii_lowercase())
}

struct RelayQueueState {
    notices: VecDeque<(Notice, u64, Vec<Device>)>,
    reads: Vec<ReadJob>,
    activities: Vec<ActivityJob>,
    shutdown: bool,
}

struct RelayQueue {
    inner: Mutex<RelayQueueState>,
    wake: Condvar,
    shutdown_flag: AtomicBool,
    /// Held by the relay worker from checking a post's device to the post's end: waiting for it
    /// (`Pusher::settle`) means no post decided before a revocation is still on its way.
    sending: Mutex<()>,
}

struct RelayWorker {
    queue: Arc<RelayQueue>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RelayWorker {
    fn stop_async(&self) {
        let mut st = self.queue.inner.lock();
        st.shutdown = true;
        self.queue.shutdown_flag.store(true, Ordering::Release);
        self.queue.wake.notify_all();
    }

    fn join(&mut self) {
        if let Some(handle) = self.handle.take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for RelayWorker {
    fn drop(&mut self) {
        self.stop_async();
        self.join();
    }
}

fn shutdown_evicted(evicted: Vec<RelayWorker>) {
    for w in &evicted {
        w.stop_async();
    }
    drop(evicted);
}

fn coalesce_reads(reads: &mut Vec<ReadJob>, pane: PaneId, seq: u64, devices: Vec<Device>) {
    for device in devices {
        if let Some(existing) = reads.iter_mut().find(|r| {
            r.pane == pane && r.devices.first().is_some_and(|d| d.device == device.device)
        }) {
            if seq >= existing.seq {
                existing.seq = seq;
                existing.devices[0] = device;
            }
        } else {
            if reads.len() >= MAX_PENDING_READS {
                reads.remove(0);
            }
            reads.push(ReadJob {
                pane,
                seq,
                devices: vec![device],
            });
        }
    }
}

/// Locks:
/// - `notified -> devices -> follows/unsaved_gone -> pending_starts`
/// - `devices -> follows -> workers -> relay.sending (try_lock only) -> relay.inner`
/// - `pending_starts` is a strict leaf lock (never held across `devices`, `follows`, `workers`, or
///   `relay.inner`).
/// - Relay workers hold `relay.sending -> devices -> follows -> pending_starts` (never acquire
///   `workers`, never acquire `relay.inner` under `relay.sending`).
/// - `Pusher::settle` clones queues under `workers`, drops `workers`, then locks `relay.sending`.
/// - Never acquire `devices` or `workers` under `relay.inner`.
pub struct Pusher {
    /// `[push] enabled` is true: while false, nothing is registered or sent. The relay workers
    /// check it before each post, so what was queued before push went off is dropped.
    enabled: Arc<AtomicBool>,
    /// Number of currently registered devices (updated under `devices` lock).
    device_count: Arc<AtomicUsize>,
    /// Explicitly configured `[push] relay` URL from config (trusted even if plain loopback HTTP).
    configured_relay: Mutex<String>,
    /// When each pane last sent a notice (see `notify`).
    last_notice: Mutex<HashMap<PaneId, std::time::Instant>>,
    /// Each pane's last notice since it was last read, and the devices it sent notices to (see
    /// `read`).
    notified: Mutex<HashMap<PaneId, (u64, Vec<String>)>>,
    /// The next notice's sequence number. Initialized from `max(persisted + 1, now_ms)` and
    /// persisted on each sent notice so backward clock steps never break `seq <= upTo` read-sync.
    next_seq: AtomicU64,
    /// Monotonic generation assigned to each new [`Follow`].
    next_follow_gen: AtomicU64,
    /// Monotonic generation assigned to each Push-to-Start attempt.
    next_start_gen: AtomicU64,
    /// Shared with relay workers, which forget a device the relay no longer knows.
    devices: Arc<Mutex<Vec<Device>>>,
    /// See `Store::unsaved_gone`.
    unsaved_gone: Arc<Mutex<Vec<Device>>>,
    follows: Arc<Mutex<Vec<Follow>>>,
    /// In-flight or recently dispatched Push-to-Start attempts awaiting [`Pusher::follow`].
    pending_starts: Arc<Mutex<HashMap<(String, PaneId), PendingStart>>>,
    /// Lazily spawned per-relay delivery workers keyed by [`normalize_relay_key`].
    workers: Mutex<HashMap<String, RelayWorker>>,
    path: PathBuf,
    follows_path: PathBuf,
    seq_path: PathBuf,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn normalize_device_name(name: &str) -> String {
    name.replace(' ', "-")
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .max_redirects(0)
        // `post` reads the status and headers of an error itself.
        .http_status_as_error(false)
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::Rustls)
                .unversioned_rustls_crypto_provider(Arc::new(
                    rustls::crypto::aws_lc_rs::default_provider(),
                ))
                .build(),
        )
        .build()
        .into()
}

impl Pusher {
    /// Devices are kept in `state_dir/push-devices.json`. `enabled`: see [`Pusher::set_enabled`].
    pub fn new(state_dir: &Path, enabled: bool) -> Pusher {
        let path = state_dir.join("push-devices.json");
        let follows_path = state_dir.join("push-activities.json");
        let seq_path = state_dir.join("push-seq.json");
        let devices: Vec<Device> = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let follows: Vec<Follow> = std::fs::read(&follows_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let next_follow_gen = follows
            .iter()
            .map(|f| f.generation)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let persisted_seq: u64 = std::fs::read(&seq_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(0);
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1);
        let initial_seq = now_ms.max(persisted_seq.saturating_add(1)).max(1);
        let device_count = Arc::new(AtomicUsize::new(devices.len()));
        Pusher {
            enabled: Arc::new(AtomicBool::new(enabled)),
            device_count,
            configured_relay: Mutex::new(String::new()),
            last_notice: Mutex::new(HashMap::new()),
            notified: Mutex::new(HashMap::new()),
            next_seq: AtomicU64::new(initial_seq),
            next_follow_gen: AtomicU64::new(next_follow_gen),
            next_start_gen: AtomicU64::new(1),
            devices: Arc::new(Mutex::new(devices)),
            unsaved_gone: Arc::new(Mutex::new(Vec::new())),
            follows: Arc::new(Mutex::new(follows)),
            pending_starts: Arc::new(Mutex::new(HashMap::new())),
            workers: Mutex::new(HashMap::new()),
            path,
            follows_path,
            seq_path,
        }
    }

    /// Returns `true` when push is enabled and at least one device is registered.
    pub fn has_active_devices(&self) -> bool {
        self.enabled.load(Ordering::Acquire) && self.device_count.load(Ordering::Acquire) > 0
    }

    /// Returns `true` when at least one device is registered (even if push is temporarily toggled off).
    pub fn has_registered_devices(&self) -> bool {
        self.device_count.load(Ordering::Acquire) > 0
    }

    /// `[push] enabled`. While false, push is off: registrations are refused and devices
    /// registered earlier get nothing.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.pending_starts.lock().clear();
        }
    }

    /// Records the explicitly configured `[push] relay` URL so `http://` loopback relays are
    /// accepted when explicitly configured in `[push] relay`.
    pub fn set_configured_relay(&self, relay: &str) {
        *self.configured_relay.lock() = relay.trim().to_owned();
    }

    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn spawn_relay_worker(
        &self,
        relay_key: &str,
        queue: Arc<RelayQueue>,
    ) -> Option<std::thread::JoinHandle<()>> {
        let on = Arc::clone(&self.enabled);
        let store = self.store();
        std::thread::Builder::new()
            .name(format!("thurm-push-{relay_key}"))
            .spawn(move || {
                let agent = http_agent();
                let mut strict_relay_until: Option<std::time::Instant> = None;
                let still_active =
                    || on.load(Ordering::Acquire) && !queue.shutdown_flag.load(Ordering::Acquire);
                let send = |path: &str,
                            what: &str,
                            devices: &[Device],
                            body: &dyn Fn(&Device) -> String| {
                    for d in devices.iter().take_while(|_| still_active()) {
                        let _sending = queue.sending.lock();
                        // Queued before it was revoked or registered again: not for it now.
                        if !still_active() || !store.registered(d) {
                            continue;
                        }
                        let r = post(&agent, d, path, &body(d));
                        store.check(d, what, r);
                    }
                };
                loop {
                    let (notices, reads, activities) = {
                        let mut st = queue.inner.lock();
                        while !st.shutdown
                            && st.notices.is_empty()
                            && st.reads.is_empty()
                            && st.activities.is_empty()
                        {
                            queue.wake.wait(&mut st);
                        }
                        if st.shutdown {
                            break;
                        }
                        (
                            std::mem::take(&mut st.notices),
                            std::mem::take(&mut st.reads),
                            std::mem::take(&mut st.activities),
                        )
                    };
                    // Deliver all drained notices BEFORE any drained reads so a read never races
                    // ahead of the notice it supersedes.
                    for (notice, seq, devices) in &notices {
                        if !still_active() {
                            break;
                        }
                        for d in devices.iter().take_while(|_| still_active()) {
                            let _sending = queue.sending.lock();
                            // Queued before it was revoked or registered again: not for it now.
                            if !still_active() || !store.registered(d) {
                                continue;
                            }
                            let use_minimal = strict_relay_until
                                .is_some_and(|until| std::time::Instant::now() < until);
                            let mut first_notice = notice.clone();
                            if use_minimal {
                                first_notice.escalated = false;
                            }
                            let mut r =
                                post(&agent, d, "/v1/push", &body(d, &first_notice, *seq));
                            if !use_minimal {
                                if r.is_ok() {
                                    if notice.escalated {
                                        strict_relay_until = None;
                                    }
                                } else if matches!(r, Err(PostError::BadRequest(_)))
                                    && notice.escalated
                                {
                                    let mut fallback = notice.clone();
                                    fallback.escalated = false;
                                    r = post(&agent, d, "/v1/push", &body(d, &fallback, *seq));
                                    if r.is_ok() {
                                        strict_relay_until =
                                            Some(std::time::Instant::now() + STRICT_RELAY_TTL);
                                    }
                                }
                            }
                            store.check(d, "push", r);
                        }
                    }
                    for r in &reads {
                        if !still_active() {
                            break;
                        }
                        send("/v1/read", "read", &r.devices, &|d| {
                            read_body(d, r.pane, r.seq)
                        });
                    }
                    for job in activities.into_iter().take_while(|_| still_active()) {
                        let _sending = queue.sending.lock();
                        if !still_active() || !store.registered(&job.device) {
                            if job.start {
                                store.clear_pending_start(
                                    &job.device.device,
                                    job.pane,
                                    job.generation,
                                );
                            }
                            continue;
                        }
                        let use_minimal = strict_relay_until
                            .is_some_and(|until| std::time::Instant::now() < until);
                        if job.start {
                            if !store.start_allowed(&job.device, job.push_start_gen)
                                || !store.pending_start_active(
                                    &job.device.device,
                                    job.pane,
                                    job.generation,
                                )
                            {
                                store.clear_pending_start(
                                    &job.device.device,
                                    job.pane,
                                    job.generation,
                                );
                                continue;
                            }
                            let first_state = if use_minimal {
                                job.state.minimal()
                            } else {
                                job.state.clone()
                            };
                            let body = start_activity_body(&job.device, job.pane, &first_state);
                            let mut r = post(&agent, &job.device, "/v1/activity", &body);
                            if !use_minimal {
                                if r.is_ok() {
                                    strict_relay_until = None;
                                } else if matches!(r, Err(PostError::BadRequest(_)))
                                    && job.state.has_enrichment()
                                {
                                    let fallback = start_activity_body(
                                        &job.device,
                                        job.pane,
                                        &job.state.minimal(),
                                    );
                                    r = post(&agent, &job.device, "/v1/activity", &fallback);
                                    if r.is_ok() {
                                        strict_relay_until =
                                            Some(std::time::Instant::now() + STRICT_RELAY_TTL);
                                    }
                                }
                            }
                            store.check_start(
                                &job.device,
                                job.pane,
                                job.generation,
                                job.push_start_gen,
                                r,
                            );
                        } else {
                            let first_state = if use_minimal {
                                job.state.minimal()
                            } else {
                                job.state.clone()
                            };
                            let body = activity_body(
                                &job.device,
                                &job.token,
                                job.pane,
                                &first_state,
                                job.end,
                            );
                            let mut r = post(&agent, &job.device, "/v1/activity", &body);
                            if !use_minimal {
                                if r.is_ok() {
                                    strict_relay_until = None;
                                } else if matches!(r, Err(PostError::BadRequest(_)))
                                    && job.state.has_enrichment()
                                {
                                    let fallback = activity_body(
                                        &job.device,
                                        &job.token,
                                        job.pane,
                                        &job.state.minimal(),
                                        job.end,
                                    );
                                    r = post(&agent, &job.device, "/v1/activity", &fallback);
                                    if r.is_ok() {
                                        strict_relay_until =
                                            Some(std::time::Instant::now() + STRICT_RELAY_TTL);
                                    }
                                }
                            }
                            store.check_activity(&job.device, &job.token, job.generation, r);
                        }
                    }
                }
            })
            .map_err(|e| log::warn!("failed to spawn push relay worker for {relay_key}: {e}"))
            .ok()
    }

    fn ensure_worker(&self, relay_key: &str) -> (Option<Arc<RelayQueue>>, Vec<RelayWorker>) {
        self.ensure_worker_with_active(relay_key, None)
    }

    /// Ensures a worker exists for `relay_key`.
    ///
    /// When `active_relays` is `None`, holds `self.devices` across `self.workers` so lock ordering
    /// stays strictly `devices -> workers -> relay.sending (try_lock) -> relay.inner` and a
    /// concurrent registration cannot make the active set stale before `workers` is locked.
    /// Returns any evicted workers so callers shut them down and join outside all `Pusher` locks.
    fn ensure_worker_with_active(
        &self,
        relay_key: &str,
        active_relays: Option<&HashSet<String>>,
    ) -> (Option<Arc<RelayQueue>>, Vec<RelayWorker>) {
        if let Some(w) = self.workers.lock().get(relay_key) {
            return (Some(Arc::clone(&w.queue)), Vec::new());
        }
        let devices_guard = active_relays.is_none().then(|| self.devices.lock());
        let owned_active = devices_guard.as_ref().map(|devs| {
            devs.iter()
                .map(|d| normalize_relay_key(&d.relay))
                .collect::<HashSet<String>>()
        });
        let active = active_relays.unwrap_or_else(|| owned_active.as_ref().unwrap());

        let mut workers = self.workers.lock();
        if let Some(w) = workers.get(relay_key) {
            return (Some(Arc::clone(&w.queue)), Vec::new());
        }
        let mut evicted = Vec::new();
        if workers.len() >= MAX_RELAY_WORKERS {
            // Only evict unreferenced workers that have NO HTTP POST in flight (`sending.try_lock`
            // succeeds) and empty queues. Setting `shutdown` and `shutdown_flag` under BOTH
            // `_sending` and `inner` guarantees the worker cannot start another post after being
            // selected for eviction, so `settle()` can never miss an in-flight post and
            // `shutdown_evicted` joins immediately.
            let evict_keys: Vec<String> = workers
                .iter()
                .filter_map(|(k, w)| {
                    if active.contains(k.as_str()) {
                        return None;
                    }
                    let _sending = w.queue.sending.try_lock()?;
                    let mut st = w.queue.inner.lock();
                    if st.notices.is_empty() && st.reads.is_empty() && st.activities.is_empty() {
                        st.shutdown = true;
                        w.queue.shutdown_flag.store(true, Ordering::Release);
                        w.queue.wake.notify_all();
                        Some(k.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for k in evict_keys {
                if let Some(w) = workers.remove(&k) {
                    evicted.push(w);
                }
            }
            if workers.len() >= MAX_RELAY_WORKERS {
                return (None, evicted);
            }
        }
        drop(devices_guard);
        let queue = Arc::new(RelayQueue {
            inner: Mutex::new(RelayQueueState {
                notices: VecDeque::new(),
                reads: Vec::new(),
                activities: Vec::new(),
                shutdown: false,
            }),
            wake: Condvar::new(),
            shutdown_flag: AtomicBool::new(false),
            sending: Mutex::new(()),
        });
        let Some(handle) = self.spawn_relay_worker(relay_key, Arc::clone(&queue)) else {
            return (None, evicted);
        };
        let q = Arc::clone(&queue);
        workers.insert(
            relay_key.to_owned(),
            RelayWorker {
                queue,
                handle: Some(handle),
            },
        );
        (Some(q), evicted)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn register(&self, device: Device) -> Result<(), String> {
        self.register_with_policy(device, cfg!(test))
    }

    pub fn register_with_policy(
        &self,
        mut device: Device,
        allow_local_http: bool,
    ) -> Result<(), String> {
        if !self.enabled() {
            return Err("push notifications are off on this host ([push] enabled = false)".into());
        }
        let configured = self.configured_relay.lock().clone();
        validate_relay_with(&device.relay, Some(&configured), allow_local_http)?;
        if device.device.is_empty() || device.secret.len() < 32 {
            return Err("push registration needs a device id and a secret".into());
        }
        let mut devices = self.devices.lock();
        // One registration per device id: registering it with another relay or secret replaces
        // it and drops its activities (their tokens went with the old relay identity). Phones are
        // told apart by id only: two phones may share a name (two "iPhone"s over the tailnet), and
        // a name says nothing about which SSH key a phone holds. A phone whose key was replaced is
        // forgotten by `revoke_named`, which the Mac sends after the key edit.
        if devices.iter().any(|d| d.same_registration(&device)) {
            // The app registers on every connect: the same registration again changes nothing,
            // and its rules and activities go on.
            return Ok(());
        }
        let prev = devices.iter().find(|d| d.device == device.device).cloned();
        let replaced = prev.is_some();
        let identity_changed = prev.as_ref().is_some_and(|p| !p.same_identity(&device));
        if let Some(p) = &prev
            && !identity_changed
        {
            device.push_start_gen = p.push_start_gen;
            if device.rules == thurm_proto::PushRules::default() {
                device.rules = p.rules.clone();
            }
        } else {
            device.push_start_gen = 0;
        }
        if !replaced && devices.len() >= MAX_DEVICES {
            return Err(format!(
                "too many push devices registered (max {MAX_DEVICES})"
            ));
        }
        let id = device.device.clone();
        let mut next: Vec<Device> = devices.iter().filter(|d| d.device != id).cloned().collect();
        next.push(device);
        let distinct_relays: HashSet<String> =
            next.iter().map(|d| normalize_relay_key(&d.relay)).collect();
        if distinct_relays.len() > MAX_RELAY_WORKERS {
            return Err(format!(
                "too many distinct push relays registered (max {MAX_RELAY_WORKERS})"
            ));
        }
        // Saved before it takes effect: a failed write leaves the registrations as they were.
        self.store().save_devices(&next)?;
        self.device_count.store(next.len(), Ordering::Release);
        *devices = next;
        if identity_changed {
            let mut follows = self.follows.lock();
            let before = follows.len();
            follows.retain(|f| f.device != id);
            if follows.len() != before {
                save_json(&self.follows_path, &*follows)?;
            }
            self.pending_starts.lock().retain(|(dev, _), _| dev != &id);
        }
        Ok(())
    }

    /// Updates alert filters and Push-to-Start Live Activity preference for an already-registered
    /// `device`.
    pub fn set_rules(&self, device: &str, rules: thurm_proto::PushRules) -> Result<(), String> {
        if !self.enabled() {
            return Err("push notifications are off on this host ([push] enabled = false)".into());
        }
        let mut devices = self.devices.lock();
        let Some(idx) = devices.iter().position(|d| d.device == device) else {
            return Err("register the device for push first".into());
        };
        if devices[idx].rules == rules {
            if !rules.push_to_start {
                self.pending_starts
                    .lock()
                    .retain(|(dev, _), _| dev != device);
                self.cancel_queued_starts(Some(device), None);
            }
            return Ok(());
        }
        let mut next = devices.clone();
        if next[idx].rules.push_to_start != rules.push_to_start {
            next[idx].push_start_gen = next[idx].push_start_gen.wrapping_add(1);
        }
        next[idx].rules = rules.clone();
        self.store().save_devices(&next)?;
        *devices = next;
        if !rules.push_to_start {
            self.pending_starts
                .lock()
                .retain(|(dev, _), _| dev != device);
            self.cancel_queued_starts(Some(device), None);
        }
        Ok(())
    }

    pub fn unregister(&self, device: &str) -> Result<(), String> {
        self.store().forget(&[device.to_owned()])
    }

    fn store(&self) -> Store {
        Store {
            devices: Arc::clone(&self.devices),
            device_count: Arc::clone(&self.device_count),
            unsaved_gone: Arc::clone(&self.unsaved_gone),
            follows: Arc::clone(&self.follows),
            pending_starts: Arc::clone(&self.pending_starts),
            path: self.path.clone(),
            follows_path: self.follows_path.clone(),
        }
    }

    /// Waits for any post in flight across active relay workers: after `unregister` or
    /// `revoke_named`, nothing more reaches the devices they forgot. A post takes at most the
    /// relay timeout (10 s).
    pub fn settle(&self) {
        let queues: Vec<Arc<RelayQueue>> = self
            .workers
            .lock()
            .values()
            .map(|w| Arc::clone(&w.queue))
            .collect();
        for q in queues {
            drop(q.sending.lock());
        }
    }

    /// Forgets every device registered under the phone name `name` (spaces as dashes, as its
    /// device key's comment has it), and its activities. Returns their ids. Use [`Self::unregister`]
    /// to remove a specific registration by device id.
    ///
    /// A revocation whose write fails still stops delivery to those devices at once; they stay
    /// saved until a later write (a retry of this, or any other change) drops them.
    pub fn revoke_named(&self, name: &str) -> Result<Vec<String>, String> {
        let target = normalize_device_name(name);
        let gone: Vec<String> = {
            let devices = self.devices.lock();
            let unsaved = self.unsaved_gone.lock();
            devices
                .iter()
                .chain(unsaved.iter())
                .filter(|d| normalize_device_name(&d.name) == target)
                .map(|d| d.device.clone())
                .collect()
        };
        if !gone.is_empty() {
            self.store().forget(&gone)?;
        }
        Ok(gone)
    }

    /// Queues `notice` for every registered device but those in `open` (phones with the app
    /// open, which hear it live). Dropped per-relay when that relay's queue is full: a stuck
    /// relay must not hold up healthy relays or the daemon.
    pub fn notify(&self, notice: Notice, open: &[String]) {
        if !self.enabled() {
            return;
        }
        let devices: Vec<Device> = self
            .devices
            .lock()
            .iter()
            .filter(|d| !open.contains(&d.device) && allows_notice(&d.rules, &notice))
            .cloned()
            .collect();
        if devices.is_empty() || !self.fresh(&notice) {
            return;
        }
        let mut grouped: BTreeMap<String, Vec<Device>> = BTreeMap::new();
        for d in devices {
            grouped
                .entry(normalize_relay_key(&d.relay))
                .or_default()
                .push(d);
        }
        let pane = notice.pane;
        // Held across sequence persistence, enqueueing, and recording so seqs stay strictly
        // monotonic on disk even if the process exits immediately after posting and a read can't
        // race between queueing and recording.
        let mut notified = self.notified.lock();
        let mut evicted = Vec::new();
        let mut targets: Vec<(Vec<Device>, Arc<RelayQueue>)> = Vec::with_capacity(grouped.len());
        for (relay_key, devs) in grouped {
            let (q_opt, ev) = self.ensure_worker(&relay_key);
            evicted.extend(ev);
            if let Some(q) = q_opt {
                targets.push((devs, q));
            }
        }
        let any_space = targets
            .iter()
            .any(|(_, q)| q.inner.lock().notices.len() < PER_RELAY_NOTICE_QUEUE);
        if !any_space {
            self.last_notice.lock().remove(&pane);
            drop(notified);
            shutdown_evicted(evicted);
            return;
        }
        let seq = self.next_seq.load(Ordering::Relaxed);
        if let Err(e) = save_json(&self.seq_path, &seq) {
            log::warn!("persist push sequence: {e}");
            self.last_notice.lock().remove(&pane);
            drop(notified);
            shutdown_evicted(evicted);
            return;
        }
        self.next_seq
            .store(seq.saturating_add(1), Ordering::Relaxed);
        let mut accepted_ids = Vec::new();
        for (devs, queue) in targets {
            let mut st = queue.inner.lock();
            if !st.shutdown && st.notices.len() < PER_RELAY_NOTICE_QUEUE {
                st.notices.push_back((notice.clone(), seq, devs.clone()));
                queue.wake.notify_one();
                for d in devs {
                    accepted_ids.push(d.device);
                }
            }
        }
        if accepted_ids.is_empty() {
            // Dropped everywhere: no device will see it, so no device has it to take down, and the
            // next notice may buzz at once.
            self.last_notice.lock().remove(&pane);
            drop(notified);
            shutdown_evicted(evicted);
            return;
        }
        let (last, sent) = notified.entry(pane).or_default();
        *last = seq;
        for id in accepted_ids {
            if !sent.contains(&id) {
                sent.push(id);
            }
        }
        drop(notified);
        shutdown_evicted(evicted);
    }

    /// `pane` was read (or closed): the devices it sent notices to since it was last read take
    /// them down, but those in `open` (the app open hears it live). The next notice buzzes
    /// again at once.
    pub fn read(&self, pane: PaneId, open: &[String]) {
        self.last_notice.lock().remove(&pane);
        let Some((seq, notified)) = self.notified.lock().remove(&pane) else {
            return;
        };
        if !self.enabled() {
            return;
        }
        let devices: Vec<Device> = self
            .devices
            .lock()
            .iter()
            .filter(|d| notified.contains(&d.device) && !open.contains(&d.device))
            .cloned()
            .collect();
        if devices.is_empty() {
            return;
        }
        let mut grouped: BTreeMap<String, Vec<Device>> = BTreeMap::new();
        for d in devices {
            grouped
                .entry(normalize_relay_key(&d.relay))
                .or_default()
                .push(d);
        }
        let mut evicted = Vec::new();
        for (relay_key, devs) in grouped {
            let (q_opt, ev) = self.ensure_worker(&relay_key);
            evicted.extend(ev);
            if let Some(queue) = q_opt {
                let mut st = queue.inner.lock();
                if !st.shutdown {
                    coalesce_reads(&mut st.reads, pane, seq, devs);
                    queue.wake.notify_one();
                }
            }
        }
        shutdown_evicted(evicted);
    }

    /// One buzz per pane per moment: a turn's end often raises two notices together (finished,
    /// then the agent's own "waiting for input"). Permission prompts always go: each has its
    /// own Allow / Deny.
    fn fresh(&self, notice: &Notice) -> bool {
        const QUIET: std::time::Duration = std::time::Duration::from_secs(30);
        let now = std::time::Instant::now();
        let mut last = self.last_notice.lock();
        let recent = last
            .get(&notice.pane)
            .is_some_and(|t| now.duration_since(*t) < QUIET);
        if recent && notice.permission.is_none() {
            return false;
        }
        last.insert(notice.pane, now);
        true
    }

    /// `device` follows `pane` in a Live Activity with push `token` (replacing an earlier one).
    /// When `state` is `Some`, seeds `last` without posting an immediate update so the daemon does
    /// not overwrite the richer state the app started the Live Activity with. When `state` is
    /// `None` (the agent already exited), ends the activity immediately.
    pub fn follow(
        &self,
        device: &str,
        pane: PaneId,
        token: String,
        state: Option<ActivityState>,
    ) -> Result<(), String> {
        if !self.enabled() {
            return Err("push notifications are off on this host ([push] enabled = false)".into());
        }
        if token.is_empty() || token.len() > 400 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("bad activity token".into());
        }
        // Held until the follow is saved and its update queued, as `register` holds it: a
        // registration replaced meanwhile (another relay, a new secret) comes before or after
        // this follow as a whole, never with this follow's update carrying the old one.
        let devices = self.devices.lock();
        let Some(registered) = devices.iter().find(|d| d.device == device).cloned() else {
            return Err("register the device for push first".into());
        };
        // While a permission prompt waits, the app started the activity showing the request
        // verbatim, with its Allow button: an update from here (which has no request) would
        // replace that, so the state is only recorded. Any other state goes out at once, so an
        // activity started on an older state (a prompt answered meanwhile) catches up. Only this
        // activity gets it: the pane's other activities have theirs already. The caller holds
        // the pane's lock, so `state` is current until the next transition updates this follow.
        let post = state.as_ref().is_none_or(|s| s.permission.is_none());
        let generation = self.next_follow_gen.fetch_add(1, Ordering::Relaxed);
        let mut follows = self.follows.lock();
        let mut next_follows = follows.clone();
        next_follows.retain(|f| !(f.device == device && f.pane == pane));
        // An agent already gone: its activity ends with that update, and is not followed.
        if state.is_some() {
            next_follows.push(Follow {
                device: device.to_owned(),
                pane,
                token: token.clone(),
                last: state.clone(),
                generation,
            });
        }
        save_json(&self.follows_path, &next_follows)?;
        *follows = next_follows;
        self.pending_starts
            .lock()
            .remove(&(device.to_owned(), pane));
        let (queued, evicted) = if post {
            let active_relays: HashSet<String> = devices
                .iter()
                .map(|d| normalize_relay_key(&d.relay))
                .collect();
            let (shown, end) = shown_state(None, state.as_ref());
            let push_start_gen = registered.push_start_gen;
            self.queue_activity_with_active(
                ActivityJob {
                    device: registered,
                    token,
                    pane,
                    generation,
                    push_start_gen,
                    state: shown,
                    end,
                    start: false,
                },
                Some(&active_relays),
            )
        } else {
            self.cancel_queued_starts(Some(device), Some(pane));
            (false, Vec::new())
        };
        let queue_failed = post && !queued;
        if queue_failed && state.is_some() {
            if let Some(f) = follows
                .iter_mut()
                .find(|f| f.device == device && f.pane == pane && f.generation == generation)
            {
                f.last = None;
            }
            let _ = save_json(&self.follows_path, &*follows);
        }
        drop(follows);
        drop(devices);
        shutdown_evicted(evicted);
        if queue_failed && state.is_none() {
            return Err("push relay worker limit reached; could not end live activity".into());
        }
        Ok(())
    }

    pub fn unfollow(&self, device: &str, pane: PaneId) -> Result<(), String> {
        let mut follows = self.follows.lock();
        let mut next_follows = follows.clone();
        next_follows.retain(|f| !(f.device == device && f.pane == pane));
        save_json(&self.follows_path, &next_follows)?;
        *follows = next_follows;
        self.pending_starts
            .lock()
            .remove(&(device.to_owned(), pane));
        self.cancel_queued_starts(Some(device), Some(pane));
        Ok(())
    }

    /// `pane`'s agent is now `state` (None: gone, which ends its activities). Devices in `open`
    /// have the app open and update their activities themselves: their change goes out with
    /// the next one, but an end always goes.
    pub fn agent_changed(&self, pane: PaneId, state: Option<ActivityState>, open: &[String]) {
        if !self.enabled() {
            return;
        }
        let devices = self.devices.lock();
        let mut follows = self.follows.lock();
        let active_relays: HashSet<String> = devices
            .iter()
            .map(|d| normalize_relay_key(&d.relay))
            .collect();
        let mut evicted = Vec::new();
        let mut changed = false;
        follows.retain_mut(|f| {
            if f.pane != pane {
                return true;
            }
            let unchanged = match (&f.last, &state) {
                (Some(last), Some(now)) => last.same_as(now),
                _ => false,
            };
            if unchanged {
                return true;
            }
            if let Some(now) = &state
                && open.contains(&f.device)
            {
                // The open app updates its activity itself: that is what it shows now, and
                // what an end goes on showing.
                f.last = Some(now.clone());
                changed = true;
                return true;
            }
            let Some(device) = devices.iter().find(|d| d.device == f.device) else {
                changed = true;
                return false;
            };
            let (shown, end) = shown_state(f.last.as_ref(), state.as_ref());
            let (queued, ev) = self.queue_activity_with_active(
                ActivityJob {
                    device: device.clone(),
                    token: f.token.clone(),
                    pane,
                    generation: f.generation,
                    push_start_gen: device.push_start_gen,
                    state: shown,
                    end,
                    start: false,
                },
                Some(&active_relays),
            );
            evicted.extend(ev);
            if !queued {
                return true;
            }
            changed = true;
            f.last = state.clone();
            state.is_some()
        });
        if changed {
            let _ = save_json(&self.follows_path, &*follows);
        }
        if state.is_none() {
            self.pending_starts.lock().retain(|(_, p), _| *p != pane);
            self.cancel_queued_starts(None, Some(pane));
        } else if let Some(ref s) = state
            && is_start_status(&s.status)
        {
            let mut start_jobs = Vec::new();
            {
                let now = std::time::Instant::now();
                let mut pending = self.pending_starts.lock();
                pending.retain(|_, ps| now.duration_since(ps.started_at) < PENDING_START_TTL);
                for d in devices.iter() {
                    if !d.rules.push_to_start
                        || open.contains(&d.device)
                        || follows.iter().any(|f| f.device == d.device && f.pane == pane)
                        || pending.contains_key(&(d.device.clone(), pane))
                    {
                        continue;
                    }
                    let follow_count = follows.iter().filter(|f| f.device == d.device).count();
                    let pending_count = pending
                        .iter()
                        .filter(|((dev, p), _)| {
                            dev == &d.device
                                && !follows.iter().any(|f| f.device == d.device && f.pane == *p)
                        })
                        .count();
                    if follow_count + pending_count >= MAX_DEVICE_ACTIVITIES {
                        continue;
                    }
                    let generation = self.next_start_gen.fetch_add(1, Ordering::Relaxed);
                    pending.insert(
                        (d.device.clone(), pane),
                        PendingStart {
                            started_at: now,
                            generation,
                        },
                    );
                    start_jobs.push((
                        d.device.clone(),
                        generation,
                        ActivityJob {
                            device: d.clone(),
                            token: String::new(),
                            pane,
                            generation,
                            push_start_gen: d.push_start_gen,
                            state: s.clone(),
                            end: false,
                            start: true,
                        },
                    ));
                }
            }
            for (dev_id, generation, job) in start_jobs {
                let (queued, ev) = self.queue_activity_with_active(job, Some(&active_relays));
                evicted.extend(ev);
                if !queued {
                    let mut pending = self.pending_starts.lock();
                    if pending
                        .get(&(dev_id.clone(), pane))
                        .is_some_and(|ps| ps.generation == generation)
                    {
                        pending.remove(&(dev_id, pane));
                    }
                }
            }
        }
        drop(follows);
        drop(devices);
        shutdown_evicted(evicted);
    }

    /// Hands `job` to its relay worker, replacing an update of the same activity still waiting.
    ///
    /// Returns `(queued, evicted)` where `queued` is `true` iff `job` was enqueued on a
    /// non-shutdown relay worker.
    fn queue_activity_with_active(
        &self,
        job: ActivityJob,
        active_relays: Option<&HashSet<String>>,
    ) -> (bool, Vec<RelayWorker>) {
        let key = normalize_relay_key(&job.device.relay);
        let (q_opt, evicted) = self.ensure_worker_with_active(&key, active_relays);
        if let Some(queue) = q_opt {
            let mut st = queue.inner.lock();
            if !st.shutdown {
                st.activities.retain(|w| {
                    if job.start {
                        !(w.device.device == job.device.device && w.start && w.pane == job.pane)
                    } else {
                        !(w.device.device == job.device.device
                            && ((!w.start && w.token == job.token)
                                || (w.start && w.pane == job.pane)))
                    }
                });
                st.activities.push(job);
                queue.wake.notify_one();
                return (true, evicted);
            }
        }
        log::warn!(
            "live activity to {} for {}: could not queue update (relay worker unavailable)",
            job.device.relay,
            job.device.device
        );
        (false, evicted)
    }

    /// Removes still-queued `event: "start"` jobs matching optional `device` and `pane` filters.
    ///
    /// Must not be called while holding `pending_starts` or `relay.inner`.
    fn cancel_queued_starts(&self, device: Option<&str>, pane: Option<PaneId>) {
        let queues: Vec<Arc<RelayQueue>> = self
            .workers
            .lock()
            .values()
            .map(|w| Arc::clone(&w.queue))
            .collect();
        for queue in queues {
            let mut st = queue.inner.lock();
            if !st.shutdown {
                st.activities.retain(|w| {
                    !(w.start
                        && device.is_none_or(|d| w.device.device == d)
                        && pane.is_none_or(|p| w.pane == p))
                });
            }
        }
    }

    #[cfg(test)]
    fn fill_notice_queue(&self, relay: &str) {
        let key = normalize_relay_key(relay);
        let (q_opt, evicted) = self.ensure_worker(&key);
        if let Some(queue) = q_opt {
            let mut st = queue.inner.lock();
            while st.notices.len() < PER_RELAY_NOTICE_QUEUE {
                st.notices.push_back((
                    Notice {
                        pane: 0,
                        title: String::new(),
                        permission: None,
                        kind: None,
                        escalated: false,
                    },
                    0,
                    Vec::new(),
                ));
            }
        }
        shutdown_evicted(evicted);
    }

    #[cfg(test)]
    fn queued_reads(&self, relay: &str) -> Vec<(PaneId, u64, Vec<Device>)> {
        let key = normalize_relay_key(relay);
        let Some(queue) = self.workers.lock().get(&key).map(|w| Arc::clone(&w.queue)) else {
            return Vec::new();
        };
        queue
            .inner
            .lock()
            .reads
            .iter()
            .map(|r| (r.pane, r.seq, r.devices.clone()))
            .collect()
    }

    #[cfg(test)]
    fn queued_activities_len(&self, relay: &str) -> usize {
        let key = normalize_relay_key(relay);
        let Some(queue) = self.workers.lock().get(&key).map(|w| Arc::clone(&w.queue)) else {
            return 0;
        };
        queue.inner.lock().activities.len()
    }

    #[cfg(test)]
    fn worker_count(&self) -> usize {
        self.workers.lock().len()
    }

    #[cfg(test)]
    fn has_worker(&self, relay: &str) -> bool {
        let key = normalize_relay_key(relay);
        self.workers.lock().contains_key(&key)
    }
}

impl Drop for Pusher {
    fn drop(&mut self) {
        let workers = {
            let mut map = self.workers.lock();
            for w in map.values() {
                w.stop_async();
            }
            std::mem::take(&mut *map)
        };
        drop(workers);
    }
}

/// The registered devices and their activities, as saved.
struct Store {
    devices: Arc<Mutex<Vec<Device>>>,
    device_count: Arc<AtomicUsize>,
    /// Devices revoked (gone from `devices`, so nothing is sent to them) whose removal from the
    /// file has not been written yet. The next successful write of `devices` drops them there
    /// too. Locked after `devices`.
    unsaved_gone: Arc<Mutex<Vec<Device>>>,
    follows: Arc<Mutex<Vec<Follow>>>,
    pending_starts: Arc<Mutex<HashMap<(String, PaneId), PendingStart>>>,
    path: PathBuf,
    follows_path: PathBuf,
}

impl Store {
    /// Writes `devices` as the registrations. Success also persists every revocation whose
    /// own write failed (`unsaved_gone`): those devices are not in `devices`.
    fn save_devices(&self, devices: &[Device]) -> Result<(), String> {
        save_json(&self.path, devices)?;
        self.unsaved_gone.lock().clear();
        Ok(())
    }

    /// Forgets the devices `gone` and their activities.
    ///
    /// Delivery to them stops here whether or not the write succeeds. When it fails, they are
    /// kept in `unsaved_gone`: still in the file, so the error is returned and a retry (which
    /// finds them there) writes it again.
    fn forget(&self, gone: &[String]) -> Result<(), String> {
        let mut devices = self.devices.lock();
        let (removed, next): (Vec<Device>, Vec<Device>) =
            devices.drain(..).partition(|d| gone.contains(&d.device));
        self.device_count.store(next.len(), Ordering::Release);
        *devices = next;
        let mut follows = self.follows.lock();
        follows.retain(|f| !gone.contains(&f.device));
        self.pending_starts
            .lock()
            .retain(|(dev, _), _| !gone.contains(dev));
        if let Err(e) = self.save_devices(&devices) {
            let mut unsaved = self.unsaved_gone.lock();
            unsaved.retain(|d| !gone.contains(&d.device));
            unsaved.extend(removed);
            return Err(e);
        }
        save_json(&self.follows_path, &*follows)
    }

    /// `device` is registered with the same relay identity (not revoked, not re-registered with a
    /// different relay or secret since).
    fn registered(&self, device: &Device) -> bool {
        self.devices.lock().iter().any(|d| d.same_identity(device))
    }

    /// Forgets `device` and its activities if it still has the same relay identity: a
    /// registration made since (another relay, a new secret) stays. Returns whether it was
    /// forgotten.
    fn forget_registration(&self, device: &Device) -> Result<bool, String> {
        let mut devices = self.devices.lock();
        if !devices.iter().any(|d| d.same_identity(device)) {
            return Ok(false);
        }
        let next: Vec<Device> = devices
            .iter()
            .filter(|d| !d.same_identity(device))
            .cloned()
            .collect();
        self.save_devices(&next)?;
        self.device_count.store(next.len(), Ordering::Release);
        *devices = next;
        let mut follows = self.follows.lock();
        follows.retain(|f| f.device != device.device);
        save_json(&self.follows_path, &*follows)?;
        self.pending_starts
            .lock()
            .retain(|(dev, _), _| dev != &device.device);
        Ok(true)
    }

    /// Forgets a single dead Live Activity follow without removing the device registration.
    /// Verifies both that `device` still has the current relay identity and that the follow's
    /// generation matches, so a stale response from an earlier registration or follow cannot
    /// prune a replacement follow reusing the same token.
    fn forget_follow(&self, device: &Device, token: &str, generation: u64) -> Result<bool, String> {
        let devices = self.devices.lock();
        if !devices.iter().any(|d| d.same_identity(device)) {
            return Ok(false);
        }
        let mut follows = self.follows.lock();
        let before = follows.len();
        follows.retain(|f| {
            !(f.device == device.device && f.token == token && f.generation == generation)
        });
        if follows.len() == before {
            return Ok(false);
        }
        save_json(&self.follows_path, &*follows)?;
        Ok(true)
    }

    fn clear_pending_start(&self, device: &str, pane: PaneId, generation: u64) {
        let mut pending = self.pending_starts.lock();
        if pending
            .get(&(device.to_owned(), pane))
            .is_some_and(|ps| ps.generation == generation)
        {
            pending.remove(&(device.to_owned(), pane));
        }
    }

    fn start_allowed(&self, device: &Device, push_start_gen: u64) -> bool {
        self.devices.lock().iter().any(|d| {
            d.same_identity(device) && d.rules.push_to_start && d.push_start_gen == push_start_gen
        })
    }

    fn pending_start_active(&self, device: &str, pane: PaneId, generation: u64) -> bool {
        let follows = self.follows.lock();
        if follows.iter().any(|f| f.device == device && f.pane == pane) {
            return false;
        }
        let now = std::time::Instant::now();
        self.pending_starts
            .lock()
            .get(&(device.to_owned(), pane))
            .is_some_and(|ps| {
                ps.generation == generation && now.duration_since(ps.started_at) < PENDING_START_TTL
            })
    }

    /// After a `/v1/activity` Push-to-Start post (`event: "start"`): an `ActivityGone` error
    /// disables `push_to_start` on that device (if `push_start_gen` still matches) without
    /// forgetting the device or its follows; a transient `Other` error clears only the matching
    /// pending-start entry so the next transition can retry.
    fn check_start(
        &self,
        device: &Device,
        pane: PaneId,
        generation: u64,
        push_start_gen: u64,
        result: Result<(), PostError>,
    ) {
        match result {
            Ok(()) => {}
            Err(PostError::ActivityGone) => {
                let mut devices = self.devices.lock();
                if let Some(idx) = devices
                    .iter()
                    .position(|d| d.same_identity(device) && d.push_start_gen == push_start_gen)
                {
                    if devices[idx].rules.push_to_start {
                        let mut next = devices.clone();
                        next[idx].rules.push_to_start = false;
                        next[idx].push_start_gen = next[idx].push_start_gen.wrapping_add(1);
                        if let Err(e) = self.save_devices(&next) {
                            log::warn!(
                                "disable push_to_start for {} after ActivityGone: {e}",
                                device.name
                            );
                        } else {
                            *devices = next;
                        }
                    }
                    drop(devices);
                    self.pending_starts
                        .lock()
                        .retain(|(dev, _), _| dev != &device.device);
                    log::info!(
                        "push-to-start to {}: no valid push-to-start token for {}; disabled push_to_start",
                        device.relay,
                        device.name
                    );
                } else {
                    drop(devices);
                    self.clear_pending_start(&device.device, pane, generation);
                }
            }
            Err(PostError::BadRequest(e) | PostError::Other(e)) => {
                log::warn!("push-to-start to {} for {}: {e}", device.relay, device.name);
                self.clear_pending_start(&device.device, pane, generation);
            }
            Err(PostError::Gone) => {
                self.check(device, "live activity", Err(PostError::Gone));
            }
        }
    }

    /// After a `/v1/activity` post: an `ActivityGone` error prunes only that exact dead follow
    /// instance, keeping the device and any newer follow or registration intact.
    fn check_activity(
        &self,
        device: &Device,
        token: &str,
        generation: u64,
        result: Result<(), PostError>,
    ) {
        match result {
            Err(PostError::ActivityGone) => match self.forget_follow(device, token, generation) {
                Ok(true) => log::info!(
                    "live activity to {}: activity token unknown for {}; pruned follow",
                    device.relay,
                    device.name
                ),
                Ok(false) => {}
                Err(e) => log::warn!("prune live activity for {}: {e}", device.name),
            },
            other => self.check(device, "live activity", other),
        }
    }

    /// After a post for `device`: the relay no longer knowing it (the phone deleted it, turning
    /// notifications off) means it is gone for good, here too.
    fn check(&self, device: &Device, what: &str, result: Result<(), PostError>) {
        match result {
            Ok(()) => {}
            Err(PostError::Gone) => match self.forget_registration(device) {
                Ok(true) => log::info!(
                    "{what} to {}: the relay no longer knows {}; forgot it",
                    device.relay,
                    device.name
                ),
                Ok(false) => {}
                Err(e) => log::warn!("forget push device {}: {e}", device.name),
            },
            Err(PostError::ActivityGone) => {
                log::warn!(
                    "{what} to {} for {}: activity token unknown",
                    device.relay,
                    device.name
                );
            }
            Err(PostError::BadRequest(e) | PostError::Other(e)) => {
                log::warn!("{what} to {} for {}: {e}", device.relay, device.name);
            }
        }
    }
}

#[derive(Debug)]
enum PostError {
    /// The relay has no such device: a `404` or `410` with `X-Thurm-Device: unknown`. Any other
    /// `404`/`410` (a proxy, a route an older relay lacks) is not that.
    Gone,
    /// The relay explicitly rejected a single Live Activity token (`404` or `410` with
    /// `X-Thurm-Activity: unknown`): drop only that follow, keep the device. Any plain `404`/`410`
    /// without that header (e.g. from a proxy or an unverified relay) keeps both.
    ActivityGone,
    /// HTTP `400 Bad Request` (for example, an older relay rejecting newer optional enrichment
    /// fields on `/v1/activity`).
    BadRequest(String),
    Other(String),
}

/// Writes `value` to `path` as JSON, 0600, atomically without following temp-file symlinks.
fn save_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    if let Ok(meta) = std::fs::symlink_metadata(&tmp)
        && (meta.file_type().is_symlink() || meta.file_type().is_file())
    {
        std::fs::remove_file(&tmp).map_err(|e| e.to_string())?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string());
    let write_res = bytes.and_then(|b| {
        f.write_all(&b)
            .and_then(|()| f.sync_all())
            .map_err(|e| e.to_string())
    });
    if let Err(e) = write_res {
        drop(f);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(f);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

/// What an activity shows for the agent's `state`, and whether that ends it. An ending activity
/// keeps showing its `last` state, as ended; one that never had a state (the agent was gone when
/// it was followed) still ends.
fn shown_state(
    last: Option<&ActivityState>,
    state: Option<&ActivityState>,
) -> (ActivityState, bool) {
    match state {
        Some(s) => (s.clone(), false),
        None => {
            let mut s = last.cloned().unwrap_or_default();
            s.status = "ended".into();
            s.since = now_secs();
            s.permission = None;
            s.progress = None;
            s.progress_state = None;
            s.blocked_kind = None;
            (s, true)
        }
    }
}

/// The request body the relay gets for a Live Activity update or end.
pub fn activity_body(
    device: &Device,
    token: &str,
    pane: PaneId,
    state: &ActivityState,
    end: bool,
) -> String {
    serde_json::json!({
        "device": device.device,
        "host": device.host,
        "pane": pane,
        "token": token,
        "event": if end { "end" } else { "update" },
        "state": state,
    })
    .to_string()
}

/// The request body the relay gets to Push-to-Start a Live Activity (`event: "start"`).
pub fn start_activity_body(device: &Device, pane: PaneId, state: &ActivityState) -> String {
    serde_json::json!({
        "device": device.device,
        "host": device.host,
        "pane": pane,
        "event": "start",
        "attributes-type": "AgentActivityAttributes",
        "attributes": {
            "host": device.host,
            "pane": pane,
        },
        "state": state,
    })
    .to_string()
}

/// A pane's agent as a Live Activity shows it, or None when the pane has no agent. It counts
/// from when the agent's status began, so an activity followed twenty minutes into a turn shows
/// twenty minutes; from now when that is not known.
pub fn activity_state(info: &thurm_proto::PaneInfo) -> Option<ActivityState> {
    use thurm_proto::{AgentStatus, BlockedKind, ProgramState, ProgressState};
    let agent = info.agent.as_ref()?;
    let status = if agent.permission.is_some() {
        "permission"
    } else {
        match agent.status {
            AgentStatus::Working => "working",
            AgentStatus::NeedsInput => "needs_input",
            AgentStatus::Done => "done",
            AgentStatus::Error => "error",
            AgentStatus::Idle => "idle",
        }
    };
    // The agent's own name for the session when it has one ("Fix the sidebar"), else the title.
    let title = agent
        .topic
        .as_deref()
        .map(clean_title)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| clean_title(&info.title));
    let branch = info
        .git
        .as_ref()
        .map(|g| g.branch.trim())
        .filter(|b| !b.is_empty())
        .map(|b| b.chars().take(60).collect());
    let (added, removed) = match info.git.as_ref() {
        Some(g) if g.added > 0 || g.removed > 0 => (Some(g.added), Some(g.removed)),
        _ => (None, None),
    };
    let (progress, progress_state) = if matches!(status, "working" | "needs_input" | "permission") {
        if let Some(p) = info.progress {
            let state_str = match p.state {
                ProgressState::Normal => "normal",
                ProgressState::Error => "error",
                ProgressState::Indeterminate => "indeterminate",
                ProgressState::Paused => "paused",
            };
            (p.percent.map(|v| v.min(100)), Some(state_str.to_owned()))
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    let turn_seconds = (status == "done")
        .then_some(agent.turn_ms)
        .flatten()
        .filter(|ms| *ms >= 1000)
        .and_then(|ms| u32::try_from(ms / 1000).ok());
    let turns = (agent.turns > 0).then_some(agent.turns);
    let blocked_kind = if status == "needs_input" {
        info.programs
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.seen && r.state == ProgramState::Blocked)
            .max_by_key(|(i, _)| *i)
            .and_then(|(_, r)| r.kind)
            .map(|k| {
                match k {
                    BlockedKind::Permission => "permission",
                    BlockedKind::Question => "question",
                    BlockedKind::Auth => "auth",
                }
                .to_owned()
            })
    } else {
        None
    };
    // Never forward permission prompt text through the relay; the iOS app reads verbatim
    // permission requests directly from the daemon over SSH/Tailscale.
    let detail = if status == "permission" {
        None
    } else {
        agent
            .message
            .as_deref()
            .map(|m| clean_activity_detail(m, &agent.name))
            .filter(|d| !d.is_empty() && d != &title)
    };
    Some(ActivityState {
        agent: agent.name.clone(),
        status: status.to_owned(),
        title,
        since: agent
            .status_since_ms
            .map(|ms| ms / 1000)
            .unwrap_or_else(now_secs),
        permission: agent.permission,
        branch,
        added,
        removed,
        detail,
        progress,
        progress_state,
        turn_seconds,
        turns,
        blocked_kind,
        escalated: false,
    })
}

/// Concise single-line status detail for the Lock Screen, trimming agent-name prefixes
/// ("Claude needs your permission..." -> "Needs your permission...") and capping to 80 chars.
fn clean_activity_detail(message: &str, agent: &str) -> String {
    let collapsed: String = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let shortened = if let Some(first) = agent.split_whitespace().next() {
        let prefix = format!("{first} ");
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            let rest = rest.strip_prefix("is ").unwrap_or(rest);
            let mut chars = rest.chars();
            match chars.next() {
                Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        } else {
            trimmed.to_owned()
        }
    } else {
        trimmed.to_owned()
    };
    shortened.chars().take(80).collect()
}

/// HTTPS only, except to this machine when explicitly allowed (`allow_local_http` or exact
/// match with `[push] relay`). The host is parsed: `http://localhost.example.net` is not this
/// machine. Query strings, fragments, and userinfo are rejected on all URLs.
#[cfg_attr(not(test), allow(dead_code))]
fn validate_relay(relay: &str) -> Result<(), String> {
    validate_relay_with(relay, None, cfg!(test))
}

fn validate_relay_with(
    relay: &str,
    configured_relay: Option<&str>,
    allow_local_http: bool,
) -> Result<(), String> {
    let bad = || format!("the push relay must be an https URL: {relay}");
    if relay.contains('?') || relay.contains('#') {
        return Err(bad());
    }
    let uri: ureq::http::Uri = relay.parse().map_err(|_| bad())?;
    if uri.query().is_some() || uri.authority().is_some_and(|a| a.as_str().contains('@')) {
        return Err(bad());
    }
    let host = uri.host().ok_or_else(bad)?;
    let local =
        host.eq_ignore_ascii_case("localhost") || matches!(host, "127.0.0.1" | "[::1]" | "::1");
    let matches_configured = configured_relay
        .map(|c| c.trim().trim_end_matches('/'))
        .filter(|c| !c.is_empty())
        .is_some_and(|c| c == relay.trim_end_matches('/'));
    match uri.scheme_str() {
        Some("https") => Ok(()),
        Some("http") if local && (allow_local_http || matches_configured) => Ok(()),
        _ => Err(bad()),
    }
}

/// The request body the relay gets for `notice` (sequence number `seq`), for `device`.
pub fn body(device: &Device, notice: &Notice, seq: u64) -> String {
    let kind = notice
        .kind
        .or_else(|| notice.permission.map(|_| NoticeKind::Permission));
    let text = match kind {
        Some(NoticeKind::Permission) => "asks for permission",
        Some(NoticeKind::NeedsInput) => "is waiting for input",
        Some(NoticeKind::Done) => "finished",
        Some(NoticeKind::Error) => "failed",
        None => "needs your attention",
    };
    let mut payload = serde_json::json!({
        "device": device.device,
        "host": device.host,
        "pane": notice.pane,
        "title": notice.title,
        "body": text,
        "permission": notice.permission,
        "seq": seq,
    });
    if notice.escalated {
        payload["escalated"] = serde_json::Value::Bool(true);
    }
    payload.to_string()
}

/// The request body the relay gets when `pane` was read, up to its notice `seq`, for `device`.
pub fn read_body(device: &Device, pane: PaneId, seq: u64) -> String {
    serde_json::json!({
        "device": device.device,
        "host": device.host,
        "pane": pane,
        "seq": seq,
    })
    .to_string()
}

/// Resolved relay URL, canonical signed path, and normalized endpoint path for a push request.
struct RequestTarget<'a> {
    url: String,
    canonical_path: String,
    relative_path: &'a str,
}

/// Derives the request URL and canonical signed path together so [`post`] and
/// [`canonical_request_path`] share one source of truth.
fn request_target<'a>(relay: &str, path: &'a str) -> RequestTarget<'a> {
    let relay_clean = relay.trim().split(['?', '#']).next().unwrap_or("");
    let rel = path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_start_matches('/');
    let (origin, raw_base) = match relay_clean.parse::<ureq::http::Uri>() {
        Ok(uri)
            if (uri.scheme().is_some() && uri.authority().is_some())
                || (relay_clean.starts_with('/') && !relay_clean.starts_with("//")) =>
        {
            let origin = match (uri.scheme(), uri.authority()) {
                (Some(scheme), Some(auth)) => format!("{scheme}://{auth}"),
                _ => String::new(),
            };
            (origin, uri.path().to_owned())
        }
        _ => {
            let (scheme_prefix, rest) = match relay_clean.split_once("://") {
                Some((scheme, after)) => (format!("{scheme}://"), after),
                None => (String::new(), relay_clean),
            };
            match rest.find('/') {
                Some(idx) => (
                    format!("{scheme_prefix}{}", &rest[..idx]),
                    rest[idx..].to_owned(),
                ),
                None => (format!("{scheme_prefix}{rest}"), String::new()),
            }
        }
    };
    let base = raw_base.trim_end_matches('/');
    let canonical_path = match (base.is_empty(), rel.is_empty()) {
        (true, true) => "/".to_owned(),
        (true, false) => format!("/{rel}"),
        (false, true) => base.to_owned(),
        (false, false) => format!("{base}/{rel}"),
    };
    let url = format!("{origin}{canonical_path}");
    RequestTarget {
        url,
        canonical_path,
        relative_path: rel,
    }
}

/// Computes the canonical HTTP request path sent on the wire when posting `path` to `relay`,
/// matching `req.URL.Path` on `thurm-push-relay` and `Push.canonicalPath(for:)` in `thurm-ios`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn canonical_request_path(relay: &str, path: &str) -> String {
    request_target(relay, path).canonical_path
}

fn hmac_sha256_hex(secret: &str, parts: &[&[u8]]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any key length");
    for part in parts {
        mac.update(part);
    }
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `hex(HMAC-SHA256(secret, "<timestamp>.<body>"))`, the `X-Thurm-Signature` header.
pub fn signature(secret: &str, timestamp: u64, body: &str) -> String {
    let ts = timestamp.to_string();
    hmac_sha256_hex(secret, &[ts.as_bytes(), b".", body.as_bytes()])
}

/// `hex(HMAC-SHA256(secret, "<METHOD>\n<PATH>\n<timestamp>.<body>"))`, the
/// `X-Thurm-Signature-V2` header.
pub fn signature_v2(secret: &str, method: &str, path: &str, timestamp: u64, body: &str) -> String {
    let method = method.to_ascii_uppercase();
    let ts = timestamp.to_string();
    hmac_sha256_hex(
        secret,
        &[
            method.as_bytes(),
            b"\n",
            path.as_bytes(),
            b"\n",
            ts.as_bytes(),
            b".",
            body.as_bytes(),
        ],
    )
}

fn post(agent: &ureq::Agent, device: &Device, path: &str, body: &str) -> Result<(), PostError> {
    let ts = now_secs();
    let target = request_target(&device.relay, path);
    let v1 = signature(&device.secret, ts, body);
    let v2 = signature_v2(&device.secret, "POST", &target.canonical_path, ts, body);
    agent
        .post(&target.url)
        .header("Content-Type", "application/json")
        .header("X-Thurm-Timestamp", ts.to_string())
        .header("X-Thurm-Signature", v1)
        .header("X-Thurm-Signature-V2", v2)
        .send(body)
        .map_err(|e| PostError::Other(e.to_string()))
        .and_then(|response| {
            let status = response.status();
            let unknown_device = response
                .headers()
                .get("X-Thurm-Device")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.eq_ignore_ascii_case("unknown"));
            let unknown_activity = response
                .headers()
                .get("X-Thurm-Activity")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.eq_ignore_ascii_case("unknown"));
            match status.as_u16() {
                200..=299 => Ok(()),
                400 => Err(PostError::BadRequest(format!("http status: {status}"))),
                404 | 410 if unknown_device => Err(PostError::Gone),
                404 | 410 if target.relative_path == "v1/activity" && unknown_activity => {
                    Err(PostError::ActivityGone)
                }
                _ => Err(PostError::Other(format!("http status: {status}"))),
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_is_hmac_sha256_of_timestamp_and_body() {
        // `printf '1.body' | openssl dgst -sha256 -hmac key`
        assert_eq!(
            signature("key", 1, "body"),
            "91b5374b153842ad05b2c4eab9349b8321b14703165bd3fb8b034dfb8be98ae5"
        );
        assert_ne!(signature("key", 1, "body"), signature("key", 2, "body"));
        assert_ne!(signature("key", 1, "body"), signature("other", 1, "body"));
    }

    #[test]
    fn a_turns_notices_buzz_once_but_prompts_always() {
        let dir = std::env::temp_dir().join(format!("thurm-push-fresh-{}", std::process::id()));
        let p = Pusher::new(&dir, true);
        let n = |pane, permission| Notice {
            pane,
            title: "Claude Code".into(),
            permission,
            kind: None,
            escalated: false,
        };
        assert!(p.fresh(&n(1, None)));
        assert!(
            !p.fresh(&n(1, None)),
            "the second notice of the same moment"
        );
        assert!(p.fresh(&n(2, None)), "another pane");
        assert!(p.fresh(&n(1, Some(7))), "a permission prompt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With the push thread stuck on a relay and the queue full, a notice that could not be
    /// queued is not counted as sent, and a read waits for the thread instead of being lost.
    #[test]
    fn a_full_queue_drops_notices_but_keeps_reads() {
        let dir = std::env::temp_dir().join(format!("thurm-push-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Accepts and never answers: the thread waits out its 10 s timeout on the first post.
        let relay = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay_url = format!("http://127.0.0.1:{}", relay.local_addr().unwrap().port());
        let held = std::thread::spawn({
            let relay = relay.try_clone().unwrap();
            move || relay.accept().map(|(s, _)| s)
        });
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay: relay_url.clone(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        let n = |pane| Notice {
            pane,
            title: "Claude Code".into(),
            permission: None,
            kind: None,
            escalated: false,
        };
        p.notify(n(1), &[]);
        let _stuck = held.join().unwrap();
        p.fill_notice_queue(&relay_url);

        p.notify(n(2), &[]);
        assert!(
            !p.notified.lock().contains_key(&2),
            "a dropped notice counted"
        );
        assert!(p.fresh(&n(2)), "a dropped notice silenced the next one");
        p.read(2, &[]);
        assert!(
            p.queued_reads(&relay_url).is_empty(),
            "a read for a notice nobody got"
        );

        p.read(1, &[]);
        let reads = p.queued_reads(&relay_url);
        assert_eq!(reads.len(), 1, "the read was lost");
        assert_eq!((reads[0].0, reads[0].2[0].device.as_str()), (1, "d1"));
        p.set_enabled(false);
        drop(_stuck);
        drop(relay);
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A notice still queued when its pane is read reaches the relay before the read: the other
    /// way round, the phone would clear it and then show it.
    #[test]
    fn a_queued_notice_goes_out_before_its_read() {
        use std::io::{BufRead, BufReader, Read, Write};
        let dir = std::env::temp_dir().join(format!("thurm-push-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let relay = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = relay.local_addr().unwrap().port();
        let (got, posts) = crossbeam_channel::unbounded::<(String, serde_json::Value)>();
        let (release, held) = crossbeam_channel::bounded::<()>(0);
        // Answers one request at a time; the first only once released.
        std::thread::spawn(move || {
            for (i, stream) in relay.incoming().enumerate() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut first, mut len) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if first.is_empty() {
                        first = line.clone();
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let path = first.split(' ').nth(1).unwrap_or("").to_owned();
                let _ = got.send((path, serde_json::from_slice(&body).unwrap_or_default()));
                if i == 0 {
                    let _ = held.recv();
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay: format!("http://127.0.0.1:{port}"),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        let n = |pane| Notice {
            pane,
            title: "Claude Code".into(),
            permission: None,
            kind: None,
            escalated: false,
        };
        let wait = Duration::from_secs(10);
        p.notify(n(1), &[]);
        assert_eq!(posts.recv_timeout(wait).unwrap().0, "/v1/push");
        // The thread is held on pane 1's post: pane 2's notice waits in the queue, its read
        // beside it.
        p.notify(n(2), &[]);
        p.read(2, &[]);
        release.send(()).unwrap();
        let order: Vec<(String, serde_json::Value)> =
            (0..2).map(|_| posts.recv_timeout(wait).unwrap()).collect();
        assert_eq!(order[0].0, "/v1/push", "{order:?}");
        assert_eq!(order[0].1["pane"], 2);
        assert_eq!(order[1].0, "/v1/read", "{order:?}");
        assert_eq!(order[1].1["pane"], 2);
        assert_eq!(order[1].1["seq"], order[0].1["seq"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn titles_lose_their_spinners() {
        assert_eq!(clean_title("⠴ ⠦ | nix-config"), "nix-config");
        assert_eq!(clean_title("thurm ⠙"), "thurm");
        assert_eq!(clean_title("◐ Fix the sidebar"), "Fix the sidebar");
        assert_eq!(clean_title("✳ Translate ⠓⠑⠇⠇⠕"), "Translate");
        assert_eq!(clean_title("Test | nix-config"), "Test | nix-config");
    }

    #[test]
    fn title_changes_alone_are_not_updates() {
        let a = ActivityState {
            agent: "Codex".into(),
            status: "working".into(),
            title: "⠴ nix-config".into(),
            since: 1,
            permission: None,
            ..Default::default()
        };
        let spun = ActivityState {
            title: "⠦ nix-config".into(),
            since: 2,
            ..a.clone()
        };
        assert!(a.same_as(&spun));
        let done = ActivityState {
            status: "done".into(),
            ..a.clone()
        };
        assert!(!a.same_as(&done));
    }

    #[test]
    fn activities_count_from_when_the_status_began() {
        let mut agent: thurm_proto::AgentState =
            serde_json::from_str(r#"{"name":"Claude Code","kind":"claude","status":"Working"}"#)
                .unwrap();
        agent.status_since_ms = Some(1_800_000_000_999);
        agent.topic = Some("✳ Fix the sidebar".into());
        let mut info = thurm_proto::PaneInfo {
            id: 3,
            title: "⠴ thurm".into(),
            agent: Some(agent),
            ..Default::default()
        };
        let state = activity_state(&info).unwrap();
        assert_eq!(state.since, 1_800_000_000);
        assert_eq!(state.status, "working");
        assert_eq!(state.title, "Fix the sidebar");

        // Without a known start (an agent state from before it was kept), from now.
        let agent = info.agent.as_mut().unwrap();
        agent.status_since_ms = None;
        agent.topic = None;
        agent.permission = Some(9);
        let before = now_secs();
        let state = activity_state(&info).unwrap();
        assert!(state.since >= before && state.since <= now_secs());
        assert_eq!(state.status, "permission");
        assert_eq!(state.title, "thurm");
    }

    #[test]
    fn bodies_carry_no_terminal_text() {
        let d = Device {
            device: "d1".into(),
            relay: "https://r".into(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        };
        let b: serde_json::Value = serde_json::from_str(&body(
            &d,
            &Notice {
                pane: 3,
                title: "Claude Code".into(),
                permission: Some(9),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            42,
        ))
        .unwrap();
        assert_eq!(b["body"], "asks for permission");
        assert!(
            b.get("topic").is_none(),
            "relay notices must not carry session topics"
        );
        assert!(
            b.get("kind").is_none(),
            "relay payload stays on agreed wire schema"
        );
        assert!(
            b.get("thread_id").is_none(),
            "relay payload stays on agreed wire schema"
        );
        assert_eq!(b["seq"], 42);
        assert_eq!(b["host"], "studio");
        assert_eq!(b["permission"], 9);

        for (kind, expected_body) in [
            (NoticeKind::NeedsInput, "is waiting for input"),
            (NoticeKind::Done, "finished"),
            (NoticeKind::Error, "failed"),
        ] {
            let b: serde_json::Value = serde_json::from_str(&body(
                &d,
                &Notice {
                    pane: 5,
                    title: "Codex".into(),
                    permission: None,
                    kind: Some(kind),
                    escalated: false,
                },
                99,
            ))
            .unwrap();
            assert_eq!(b["body"], expected_body);
            assert!(b.get("topic").is_none());
            assert!(b.get("kind").is_none());
            assert!(b.get("thread_id").is_none());
        }
    }

    #[test]
    fn registrations_persist_privately_and_need_https() {
        let dir = std::env::temp_dir().join(format!("thurm-push-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);
        let mut d = Device {
            device: "d1".into(),
            relay: "http://example.net".into(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        };
        assert!(p.register(d.clone()).is_err());
        d.relay = "https://push.example.net".into();
        p.register(d.clone()).unwrap();
        p.register(d.clone()).unwrap();
        let again = Pusher::new(&dir, true);
        assert_eq!(*again.devices.lock(), vec![d.clone()]);
        // Same device id through another relay replaces it; a second iPhone with a distinct
        // device id stays registered alongside it, even with the same display name.
        let moved = Device {
            relay: "https://other.example.net".into(),
            ..d.clone()
        };
        p.register(moved.clone()).unwrap();
        let second_iphone = Device {
            device: "d2".into(),
            name: "iPhone-9c04".into(),
            ..d.clone()
        };
        p.register(second_iphone.clone()).unwrap();
        let ipad = Device {
            device: "d3".into(),
            name: "iPad".into(),
            ..d.clone()
        };
        p.register(ipad.clone()).unwrap();
        let ids: Vec<(String, String)> = p
            .devices
            .lock()
            .iter()
            .map(|dev| (dev.device.clone(), dev.relay.clone()))
            .collect();
        assert_eq!(
            ids,
            vec![
                ("d1".into(), "https://other.example.net".into()),
                ("d2".into(), "https://push.example.net".into()),
                ("d3".into(), "https://push.example.net".into()),
            ]
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("push-devices.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        // Unregistering by device id removes only that device without touching other devices.
        p.unregister("d2").unwrap();
        assert_eq!(p.devices.lock().len(), 2);
        p.unregister("d1").unwrap();
        p.unregister("d3").unwrap();
        assert!(Pusher::new(&dir, true).devices.lock().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two independent Tailscale-paired phones with distinct device IDs, different host aliases,
    /// and the SAME normalized display name must coexist without evicting each other's push
    /// registrations or Live Activity follows.
    #[test]
    fn distinct_tailnet_phones_with_same_display_name_keep_registrations_and_follows() {
        let dir =
            std::env::temp_dir().join(format!("thurm-push-tailnet-coexist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (relay1, posts1) = capturing_relay();
        let (relay2, posts2) = capturing_relay();
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "tailnet-1".into(),
            relay: relay1,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "My iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        let asking = ActivityState {
            agent: "Claude Code".into(),
            status: "permission".into(),
            title: "private-task".into(),
            since: 1,
            permission: Some(11),
            ..Default::default()
        };
        p.follow("tailnet-1", 7, "aaaa".into(), Some(asking.clone()))
            .unwrap();

        // Second independent Tailscale phone with the same normalized display name ("My-iPhone")
        // and a different host alias registers and follows the same pane.
        p.register(Device {
            device: "tailnet-2".into(),
            relay: relay2,
            secret: "t".repeat(32),
            host: "work-mac".into(),
            name: "My-iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        p.follow("tailnet-2", 7, "bbbb".into(), Some(asking.clone()))
            .unwrap();

        assert_eq!(p.devices.lock().len(), 2);
        assert_eq!(p.follows.lock().len(), 2);

        // Both phones receive subsequent Live Activity updates and notices.
        p.agent_changed(
            7,
            Some(ActivityState {
                status: "done".into(),
                permission: None,
                ..asking
            }),
            &[],
        );
        let b1: serde_json::Value =
            serde_json::from_str(&posts1.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        let b2: serde_json::Value =
            serde_json::from_str(&posts2.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        assert_eq!(b1["device"], "tailnet-1");
        assert_eq!(b1["state"]["status"], "done");
        assert_eq!(b2["device"], "tailnet-2");
        assert_eq!(b2["state"]["status"], "done");

        let reloaded = Pusher::new(&dir, true);
        assert_eq!(reloaded.devices.lock().len(), 2);
        assert_eq!(reloaded.follows.lock().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `RevokePhone` (a phone's key revoked or replaced) forgets every registration under that
    /// name and its activities, whichever way it registered; other names stay. The phones that
    /// still hold a key register again when they reconnect.
    #[test]
    fn revoking_a_name_forgets_all_its_registrations_and_follows() {
        let dir =
            std::env::temp_dir().join(format!("thurm-push-revoke-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);
        let device = |id: &str, name: &str| Device {
            device: id.into(),
            relay: "https://push.example.net".into(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: name.into(),
            ..Default::default()
        };
        p.register(device("d-ssh", "iPhone")).unwrap();
        p.register(device("d-tailnet", "iPhone")).unwrap();
        p.register(device("d-ipad", "iPad")).unwrap();
        let asking = ActivityState {
            agent: "Claude Code".into(),
            status: "permission".into(),
            title: "t".into(),
            since: 1,
            permission: Some(1),
            ..Default::default()
        };
        for (d, token) in [("d-ssh", "aa"), ("d-tailnet", "bb"), ("d-ipad", "cc")] {
            p.follow(d, 7, token.into(), Some(asking.clone())).unwrap();
        }
        let mut gone = p.revoke_named("iPhone").unwrap();
        gone.sort();
        assert_eq!(gone, ["d-ssh", "d-tailnet"]);
        let reloaded = Pusher::new(&dir, true);
        let ids: Vec<_> = reloaded
            .devices
            .lock()
            .iter()
            .map(|d| d.device.clone())
            .collect();
        assert_eq!(ids, ["d-ipad"]);
        let follows: Vec<_> = reloaded
            .follows
            .lock()
            .iter()
            .map(|f| f.device.clone())
            .collect();
        assert_eq!(follows, ["d-ipad"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A revocation whose write fails stops delivery at once and stays retryable: the device is
    /// still on disk, and a retry (or any later write) drops it there too.
    #[test]
    fn a_revocation_that_cannot_be_saved_stays_retryable() {
        let dir = std::env::temp_dir().join(format!("thurm-push-unsaved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);
        let device = |id: &str, name: &str| Device {
            device: id.into(),
            relay: "https://push.example.net".into(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: name.into(),
            ..Default::default()
        };
        p.register(device("d1", "iPhone")).unwrap();
        // The write can't happen: a directory where its temporary file goes (which fails as
        // root too, unlike a read-only directory).
        let tmp = dir.join("push-devices.json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        let failed = p.revoke_named("iPhone");
        assert!(failed.is_err(), "{failed:?}");
        assert!(p.devices.lock().is_empty(), "nothing more is sent to it");
        assert_eq!(
            Pusher::new(&dir, true).devices.lock().len(),
            1,
            "still saved"
        );
        std::fs::remove_dir(&tmp).unwrap();
        assert_eq!(p.revoke_named("iPhone").unwrap(), ["d1"]);
        assert!(Pusher::new(&dir, true).devices.lock().is_empty());

        // Another write saves an earlier failed revocation too.
        p.register(device("d2", "iPad")).unwrap();
        std::fs::create_dir(&tmp).unwrap();
        assert!(p.revoke_named("iPad").is_err());
        std::fs::remove_dir(&tmp).unwrap();
        p.register(device("d3", "Phone")).unwrap();
        let saved: Vec<_> = Pusher::new(&dir, true)
            .devices
            .lock()
            .iter()
            .map(|d| d.device.clone())
            .collect();
        assert_eq!(saved, ["d3"]);
        assert!(p.revoke_named("iPad").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What was queued before push went off is not posted after.
    #[test]
    fn turning_push_off_drops_what_is_queued() {
        use std::io::{BufRead, BufReader, Write};
        let dir = std::env::temp_dir().join(format!("thurm-push-queued-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // A relay that holds its first answer until told to go on.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (posted, posts) = crossbeam_channel::unbounded();
        let (go, wait) = crossbeam_channel::unbounded::<()>();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 2 {
                    line.clear();
                }
                let _ = posted.send(());
                let _ = wait.recv();
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        let notice = |pane| Notice {
            pane,
            title: "Codex".into(),
            permission: None,
            kind: None,
            escalated: false,
        };
        p.notify(notice(1), &[]);
        posts
            .recv_timeout(Duration::from_secs(10))
            .expect("the first notice");
        // Queued while the relay holds the first one.
        p.notify(notice(2), &[]);
        p.set_enabled(false);
        go.send(()).unwrap();
        go.send(()).unwrap();
        assert!(
            posts.recv_timeout(Duration::from_millis(500)).is_err(),
            "posted after push went off"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What was queued for a device before it was revoked is not posted after.
    #[test]
    fn revoking_drops_what_is_queued_for_the_device() {
        use std::io::{BufRead, BufReader, Write};
        let dir = std::env::temp_dir().join(format!("thurm-push-revoked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // A relay that holds each answer until told to go on.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (posted, posts) = crossbeam_channel::unbounded();
        let (go, wait) = crossbeam_channel::unbounded::<()>();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 2 {
                    line.clear();
                }
                let _ = posted.send(());
                let _ = wait.recv();
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        let working = ActivityState {
            agent: "Codex".into(),
            status: "working".into(),
            title: "nix-config".into(),
            since: 1,
            permission: None,
            ..Default::default()
        };
        let notice = |pane| Notice {
            pane,
            title: "Codex".into(),
            permission: None,
            kind: None,
            escalated: false,
        };
        p.notify(notice(1), &[]);
        posts
            .recv_timeout(Duration::from_secs(10))
            .expect("the first notice");
        // Queued while the relay holds the first one: a notice and a Live Activity update.
        p.notify(notice(2), &[]);
        p.follow("d1", 3, "aa".into(), Some(working.clone()))
            .unwrap();
        let asking = ActivityState {
            status: "permission".into(),
            permission: Some(7),
            ..working
        };
        p.agent_changed(3, Some(asking), &[]);
        assert_eq!(p.revoke_named("iPhone").unwrap(), ["d1"]);
        // Settling waits for the post in flight, and only for it.
        let p = Arc::new(p);
        let (settled, done) = crossbeam_channel::unbounded();
        let settling = Arc::clone(&p);
        std::thread::spawn(move || {
            settling.settle();
            let _ = settled.send(());
        });
        assert!(
            done.recv_timeout(Duration::from_millis(300)).is_err(),
            "settled with a post in flight"
        );
        for _ in 0..3 {
            go.send(()).unwrap();
        }
        done.recv_timeout(Duration::from_secs(10))
            .expect("never settled");
        assert!(
            posts.recv_timeout(Duration::from_millis(500)).is_err(),
            "posted to a revoked phone"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_phones_skip_updates_but_not_ends() {
        let dir = std::env::temp_dir().join(format!("thurm-push-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);
        for (id, name) in [("d1", "iPhone"), ("d2", "iPad")] {
            p.register(Device {
                device: id.into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: name.into(),
                ..Default::default()
            })
            .unwrap();
        }
        let working = ActivityState {
            agent: "Codex".into(),
            status: "working".into(),
            title: "nix-config".into(),
            since: 1,
            permission: None,
            ..Default::default()
        };
        p.follow("d1", 4, "aa".into(), Some(working.clone()))
            .unwrap();
        p.follow("d2", 4, "bb".into(), Some(working.clone()))
            .unwrap();
        p.follow("d1", 5, "cc".into(), Some(working.clone()))
            .unwrap();
        let asking = ActivityState {
            status: "permission".into(),
            permission: Some(7),
            ..working.clone()
        };
        let open = ["d1".to_owned()];
        p.agent_changed(4, Some(asking.clone()), &open);
        let last = |device: &str, pane| {
            p.follows
                .lock()
                .iter()
                .find(|f| f.device == device && f.pane == pane)
                .map(|f| f.last.clone())
        };
        assert_eq!(
            last("d1", 4),
            Some(Some(asking.clone())),
            "the open phone updates itself: what it shows"
        );
        assert_eq!(
            last("d2", 4),
            Some(Some(asking)),
            "the other phone is sent the change"
        );
        assert_eq!(
            last("d1", 5),
            Some(Some(working)),
            "another pane's activity"
        );
        p.agent_changed(4, None, &open);
        assert_eq!(last("d1", 4), None, "the open phone's activity ends too");
        assert_eq!(last("d2", 4), None);
        assert!(last("d1", 5).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revoking_a_phone_forgets_its_devices() {
        let dir = std::env::temp_dir().join(format!("thurm-push-revoke-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Seed two legacy registrations sharing a normalized name (as older state files could
        // hold) alongside distinct devices, including one whose ID collides with the revoked name.
        let seeded = vec![
            Device {
                device: "d1".into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: "Nikola's iPhone".into(),
                ..Default::default()
            },
            Device {
                device: "d2".into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(32),
                host: "laptop".into(),
                name: "Nikola's iPhone".into(),
                ..Default::default()
            },
            Device {
                device: "d3".into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: "iPad".into(),
                ..Default::default()
            },
            // Unrelated device whose device ID happens to match the revoked phone's name.
            Device {
                device: "Nikola's-iPhone".into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: "Work Phone".into(),
                ..Default::default()
            },
        ];
        save_json(&dir.join("push-devices.json"), &seeded).unwrap();
        let p = Pusher::new(&dir, true);
        let working = ActivityState {
            agent: "Codex".into(),
            status: "working".into(),
            title: "nix-config".into(),
            since: 1,
            permission: None,
            ..Default::default()
        };
        p.follow("d1", 4, "aa".into(), Some(working.clone()))
            .unwrap();
        p.follow("Nikola's-iPhone", 5, "bb".into(), Some(working))
            .unwrap();
        assert_eq!(p.follows.lock().len(), 2);
        let mut gone = p.revoke_named("Nikola's-iPhone").unwrap();
        gone.sort();
        assert_eq!(gone, ["d1", "d2"]);
        let again = Pusher::new(&dir, true);
        let mut left: Vec<String> = again
            .devices
            .lock()
            .iter()
            .map(|d| d.device.clone())
            .collect();
        left.sort();
        assert_eq!(left, ["Nikola's-iPhone", "d3"]);
        assert_eq!(again.follows.lock().len(), 1);
        assert_eq!(again.follows.lock()[0].device, "Nikola's-iPhone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The phone deleted its device at the relay (notifications off): the next post finds it
    /// gone, and the daemon forgets it too.
    #[test]
    fn a_device_the_relay_no_longer_knows_is_forgotten() {
        use std::io::{BufRead, BufReader, Write};
        let dir = std::env::temp_dir().join(format!("thurm-push-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 2 {
                    line.clear();
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nX-Thurm-Device: unknown\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let p = Pusher::new(&dir, true);
        for (id, relay) in [("d1", relay.as_str()), ("d2", "https://push.example.net")] {
            p.register(Device {
                device: id.into(),
                relay: relay.into(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: id.into(),
                ..Default::default()
            })
            .unwrap();
        }
        p.follow("d1", 4, "aa".into(), None).unwrap();
        let start = std::time::Instant::now();
        p.notify(
            Notice {
                pane: 1,
                title: "Codex".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &["d2".to_owned()],
        );
        while p.devices.lock().len() != 1 {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "still registered"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(p.devices.lock()[0].device, "d2", "only the gone device");
        let again = Pusher::new(&dir, true);
        assert_eq!(again.devices.lock().len(), 1, "forgotten on disk too");
        assert!(again.follows.lock().iter().all(|f| f.device != "d1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A 404 that is not the relay saying it has no such device (a proxy, a route an older relay
    /// lacks) leaves the registration alone.
    #[test]
    fn a_plain_404_keeps_the_device() {
        use std::io::{BufRead, BufReader, Write};
        let dir = std::env::temp_dir().join(format!("thurm-push-404-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (answered, answers) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 2 {
                    line.clear();
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = answered.send(());
            }
        });
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        for pane in 1..=2 {
            p.notify(
                Notice {
                    pane,
                    title: "Codex".into(),
                    permission: Some(1),
                    kind: Some(NoticeKind::Permission),
                    escalated: false,
                },
                &[],
            );
            answers
                .recv_timeout(Duration::from_secs(10))
                .expect("not posted");
        }
        // Both posts were answered, the second after the first was handled.
        assert_eq!(
            p.devices.lock().len(),
            1,
            "forgot the device on a plain 404"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A 404 for a post made before the phone registered again (another relay) is about the old
    /// registration: the new one stays.
    #[test]
    fn a_stale_404_keeps_a_newer_registration() {
        let dir = std::env::temp_dir().join(format!("thurm-push-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);
        let old = Device {
            device: "d1".into(),
            relay: "https://old.example.net".into(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        };
        p.register(old.clone()).unwrap();
        let stored_old = p.devices.lock()[0].clone();
        let new = Device {
            relay: "https://new.example.net".into(),
            ..old.clone()
        };
        p.register(new).unwrap();
        let stored_new = p.devices.lock()[0].clone();
        p.store().check(&stored_old, "push", Err(PostError::Gone));
        assert_eq!(*p.devices.lock(), vec![stored_new.clone()]);
        p.store().check(&stored_new, "push", Err(PostError::Gone));
        assert!(p.devices.lock().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A relay answering 200 to every post, handing over each one's body.
    fn capturing_relay() -> (String, crossbeam_channel::Receiver<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (tx, rx) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) <= 2 {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = tx.send(String::from_utf8_lossy(&body).into_owned());
            }
        });
        (url, rx)
    }

    /// Every activity ends with what the phone last showed: updates the open app made itself
    /// included, and one followed after its agent was gone too.
    #[test]
    fn every_activity_ends_with_what_it_showed() {
        let dir = std::env::temp_dir().join(format!("thurm-push-end-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (relay, posts) = capturing_relay();
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        let next = || -> serde_json::Value {
            serde_json::from_str(&posts.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap()
        };
        let working = ActivityState {
            agent: "Codex".into(),
            status: "working".into(),
            title: "nix-config".into(),
            since: 1,
            permission: None,
            ..Default::default()
        };
        // Following a non-permission state immediately pushes it so a resolved permission prompt
        // or stale Lock Screen state is cleared right away.
        p.follow("d1", 4, "aa".into(), Some(working.clone()))
            .unwrap();
        let initial = next();
        assert_eq!(initial["event"], "update");
        assert_eq!(initial["state"]["status"], "working");

        // Following while a permission prompt is active seeds `last` without posting a
        // request-less overwrite that would wipe the phone's verbatim request and Allow button.
        let active_perm = ActivityState {
            status: "permission".into(),
            title: "Fix the sidebar".into(),
            permission: Some(6),
            ..working.clone()
        };
        p.follow("d1", 4, "ab".into(), Some(active_perm)).unwrap();
        assert!(
            posts.recv_timeout(Duration::from_millis(250)).is_err(),
            "follow with active permission prompt must not post a request-less overwrite"
        );

        // A real state transition after following an active permission prompt does post.
        let done = ActivityState {
            status: "done".into(),
            ..working.clone()
        };
        p.agent_changed(4, Some(done), &[]);
        assert_eq!(next()["state"]["status"], "done");
        // The app is open and shows the prompt itself.
        let asking = ActivityState {
            status: "permission".into(),
            title: "Fix the sidebar".into(),
            permission: Some(7),
            ..working
        };
        p.agent_changed(4, Some(asking), &["d1".to_owned()]);
        p.agent_changed(4, None, &["d1".to_owned()]);
        let end = next();
        assert_eq!(end["event"], "end");
        assert_eq!(end["state"]["status"], "ended");
        assert_eq!(end["state"]["title"], "Fix the sidebar");

        // Followed with no agent left: ends at once.
        p.follow("d1", 5, "bb".into(), None).unwrap();
        let end = next();
        assert_eq!(end["event"], "end");
        assert_eq!(end["token"], "bb");
        assert!(p.follows.lock().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dead_activity_token_prunes_only_that_follow_and_keeps_device() {
        use std::io::{BufRead, BufReader, Read, Write};
        for response in [
            "HTTP/1.1 410 Gone\r\nX-Thurm-Activity: unknown\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 404 Not Found\r\nX-Thurm-Activity: unknown\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ] {
            let tag = if response.contains("410") {
                "410"
            } else {
                "hdr"
            };
            let dir = std::env::temp_dir()
                .join(format!("thurm-push-actgone-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let resp = response.to_owned();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut len = 0usize;
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 2 {
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                        line.clear();
                    }
                    let mut body = vec![0u8; len];
                    let _ = reader.read_exact(&mut body);
                    let body_str = String::from_utf8_lossy(&body);
                    // Only token `"aaaa"` is unknown at the relay; `"bbbb"` is still live.
                    if body_str.contains("\"aaaa\"") {
                        let _ = stream.write_all(resp.as_bytes());
                    } else {
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
            });
            let p = Pusher::new(&dir, true);
            p.register(Device {
                device: "d1".into(),
                relay,
                secret: "s".repeat(32),
                host: "studio".into(),
                name: "iPhone".into(),
                ..Default::default()
            })
            .unwrap();
            let working = ActivityState {
                agent: "Codex".into(),
                status: "working".into(),
                title: "proj".into(),
                since: 1,
                permission: None,
                ..Default::default()
            };
            p.follow("d1", 1, "aaaa".into(), Some(working.clone()))
                .unwrap();
            p.follow("d1", 2, "bbbb".into(), Some(working.clone()))
                .unwrap();
            let done = ActivityState {
                status: "done".into(),
                ..working
            };
            p.agent_changed(1, Some(done), &[]);
            let start = std::time::Instant::now();
            while p.follows.lock().len() != 1 {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "dead activity token was not pruned ({tag})"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(
                p.devices.lock().len(),
                1,
                "device must stay registered ({tag})"
            );
            assert_eq!(
                p.follows.lock()[0].token,
                "bbbb",
                "other follow must stay ({tag})"
            );
            let again = Pusher::new(&dir, true);
            assert_eq!(again.devices.lock().len(), 1);
            assert_eq!(again.follows.lock().len(), 1);
            assert_eq!(again.follows.lock()[0].token, "bbbb");
            let _ = std::fs::remove_dir_all(&dir);
        }

        // A plain 410 without `X-Thurm-Activity: unknown` keeps both the device and follow.
        let dir = std::env::temp_dir().join(format!("thurm-push-plain410-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (answered, answers) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 2 {
                    line.clear();
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 410 Gone\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = answered.send(());
            }
        });
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        let working = ActivityState {
            agent: "Codex".into(),
            status: "working".into(),
            title: "proj".into(),
            since: 1,
            permission: None,
            ..Default::default()
        };
        p.follow("d1", 1, "aaaa".into(), Some(working.clone()))
            .unwrap();
        answers
            .recv_timeout(Duration::from_secs(10))
            .expect("initial activity post");
        p.agent_changed(
            1,
            Some(ActivityState {
                status: "done".into(),
                ..working
            }),
            &[],
        );
        answers
            .recv_timeout(Duration::from_secs(10))
            .expect("activity post");
        p.settle();
        assert_eq!(p.devices.lock().len(), 1);
        assert_eq!(p.follows.lock().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Re-registering a device and re-following the same pane and token while an older
    /// `/v1/activity` request is still in flight must not let the old request's
    /// `X-Thurm-Activity: unknown` response prune the replacement follow.
    #[test]
    fn stale_unknown_activity_response_does_not_prune_replacement_follow() {
        use std::io::{BufRead, BufReader, Write};
        for new_secret in [true, false] {
            let tag = if new_secret { "re-reg" } else { "same-dev" };
            let dir = std::env::temp_dir()
                .join(format!("thurm-push-stale-act-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let (in_flight_tx, in_flight_rx) = crossbeam_channel::unbounded();
            let (release_tx, release_rx) = crossbeam_channel::unbounded::<()>();
            std::thread::spawn(move || {
                for (i, stream) in listener.incoming().enumerate() {
                    let Ok(mut stream) = stream else { return };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 2 {
                        line.clear();
                    }
                    if i == 0 {
                        let _ = in_flight_tx.send(());
                        let _ = release_rx.recv();
                        let _ = stream.write_all(
                            b"HTTP/1.1 410 Gone\r\nX-Thurm-Activity: unknown\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    } else {
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
            });
            let p = Pusher::new(&dir, true);
            let dev1 = Device {
                device: "d1".into(),
                relay: relay.clone(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: "iPhone".into(),
                ..Default::default()
            };
            p.register(dev1.clone()).unwrap();
            let working = ActivityState {
                agent: "Codex".into(),
                status: "working".into(),
                title: "proj".into(),
                since: 1,
                permission: None,
                ..Default::default()
            };
            // Following `"working"` starts the first `/v1/activity` request immediately.
            p.follow("d1", 1, "aaaa".into(), Some(working.clone()))
                .unwrap();
            // Wait until the first `/v1/activity` request is held at the relay.
            in_flight_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("activity request in flight");

            // While the old request is still held, re-register (either with rotated secret or same
            // Device) and re-follow the same pane with the exact same token.
            let dev2 = if new_secret {
                Device {
                    secret: "t".repeat(32),
                    ..dev1.clone()
                }
            } else {
                dev1.clone()
            };
            p.register(dev2).unwrap();
            p.follow("d1", 1, "aaaa".into(), Some(working)).unwrap();
            let replacement_gen = p.follows.lock()[0].generation;

            // Now release the old 410 `X-Thurm-Activity: unknown` response and wait for processing.
            release_tx.send(()).unwrap();
            p.settle();

            let follows = p.follows.lock();
            assert_eq!(
                follows.len(),
                1,
                "replacement follow must survive stale unknown-activity response ({tag})"
            );
            assert_eq!(follows[0].token, "aaaa");
            assert_eq!(follows[0].generation, replacement_gen);
            drop(follows);

            let reloaded = Pusher::new(&dir, true);
            assert_eq!(reloaded.follows.lock().len(), 1);
            assert_eq!(reloaded.follows.lock()[0].generation, replacement_gen);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn sequence_numbers_stay_monotonic_across_restarts_and_backward_clock_steps() {
        let dir = std::env::temp_dir().join(format!("thurm-push-seq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (relay, posts) = capturing_relay();
        // Simulate a previously persisted seq far in the future (clock stepped backward).
        let future_seq: u64 = 9_999_999_999_000;
        save_json(&dir.join("push-seq.json"), &future_seq).unwrap();

        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay: relay.clone(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        let first: serde_json::Value =
            serde_json::from_str(&posts.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        let seq1 = first["seq"].as_u64().unwrap();
        assert_eq!(seq1, future_seq + 1);

        // Restart Pusher: next seq must continue strictly above seq1.
        let p2 = Pusher::new(&dir, true);
        p2.notify(
            Notice {
                pane: 2,
                title: "Claude Code".into(),
                permission: Some(2),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        let second: serde_json::Value =
            serde_json::from_str(&posts.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        let seq2 = second["seq"].as_u64().unwrap();
        assert_eq!(seq2, seq1 + 1);

        // If `push-seq.json` cannot be persisted (e.g. replaced by a directory), notify drops the
        // push without enqueueing, advancing `next_seq`, or marking the pane notified.
        let _ = std::fs::remove_file(dir.join("push-seq.json"));
        std::fs::create_dir_all(dir.join("push-seq.json")).unwrap();
        let seq_before = p2.next_seq.load(Ordering::Relaxed);
        p2.notify(
            Notice {
                pane: 3,
                title: "Claude Code".into(),
                permission: Some(3),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        assert_eq!(p2.next_seq.load(Ordering::Relaxed), seq_before);
        assert!(!p2.notified.lock().contains_key(&3));
        assert!(
            posts.recv_timeout(Duration::from_millis(250)).is_err(),
            "notice must not be published when seq persistence fails"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_http_only_to_this_machine() {
        for ok in [
            "https://push.example.net",
            "http://127.0.0.1:8080",
            "http://localhost",
            "http://[::1]:9000/",
        ] {
            assert!(validate_relay(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://localhost.example.net",
            "http://127.0.0.1.example.net",
            "http://example.net",
            "ftp://localhost",
            "localhost",
            "",
        ] {
            assert!(validate_relay(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_empty_relay_turns_push_off() {
        let dir = std::env::temp_dir().join(format!("thurm-push-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);
        let d = Device {
            device: "d1".into(),
            relay: "https://push.example.net".into(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        };
        p.register(d.clone()).unwrap();
        let working = ActivityState {
            agent: "Codex".into(),
            status: "working".into(),
            title: "nix-config".into(),
            since: 1,
            permission: None,
            ..Default::default()
        };
        p.follow("d1", 4, "ab12".into(), Some(working.clone()))
            .unwrap();
        p.set_enabled(false);
        assert!(p.register(d).is_err(), "registered while off");
        assert!(
            p.follow("d1", 5, "bb".into(), None).is_err(),
            "followed while off"
        );
        p.agent_changed(4, None, &[]);
        let follows = p.follows.lock();
        assert_eq!(follows.len(), 1, "ended while off");
        assert_eq!(follows[0].last, Some(working));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn follow_save_failure_leaves_memory_and_relay_untouched() {
        let dir =
            std::env::temp_dir().join(format!("thurm-push-follow-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (relay, posts) = capturing_relay();
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay: relay.clone(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        let state = ActivityState {
            agent: "Claude Code".into(),
            status: "working".into(),
            title: "t".into(),
            since: 1,
            permission: None,
            ..Default::default()
        };
        let tmp = dir.join("push-activities.json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(p.follow("d1", 1, "ab12".into(), Some(state)).is_err());
        assert!(p.follows.lock().is_empty());
        assert_eq!(p.queued_activities_len(&relay), 0);
        assert!(posts.recv_timeout(Duration::from_millis(200)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redirects_are_not_followed_and_never_leak_hmac_headers() {
        use std::io::{BufRead, BufReader, Write};
        let dir = std::env::temp_dir().join(format!("thurm-push-redir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target_url = format!("http://127.0.0.1:{}", target.local_addr().unwrap().port());
        let (leak_tx, leak_rx) = crossbeam_channel::bounded::<String>(1);
        std::thread::spawn(move || {
            if let Ok((stream, _)) = target.accept() {
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                let _ = leak_tx.send(head);
            }
        });

        let relay = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay_url = format!("http://127.0.0.1:{}", relay.local_addr().unwrap().port());
        let (hit_tx, hit_rx) = crossbeam_channel::bounded::<()>(1);
        std::thread::spawn(move || {
            for stream in relay.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target_url}/v1/push\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = hit_tx.send(());
            }
        });

        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay: relay_url,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("relay hit");
        p.settle();
        assert!(
            leak_rx.recv_timeout(Duration::from_millis(250)).is_err(),
            "HMAC headers leaked across redirect"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_relay_with_enforces_url_and_local_http_policy() {
        for bad in [
            "https://push.example.net?q=1",
            "https://push.example.net#frag",
            "https://user:pass@push.example.net",
            "https://user@push.example.net",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            assert!(
                validate_relay_with(bad, None, false).is_err(),
                "expected reject for {bad}"
            );
        }
        assert!(
            validate_relay_with(
                "http://127.0.0.1:8080/",
                Some("http://127.0.0.1:8080"),
                false
            )
            .is_ok()
        );
        assert!(
            validate_relay_with(
                "http://127.0.0.1:8081",
                Some("http://127.0.0.1:8080"),
                false
            )
            .is_err()
        );
        assert!(validate_relay_with("http://127.0.0.1:8080", None, true).is_ok());
        assert!(validate_relay_with("https://push.example.net", None, false).is_ok());
    }

    #[test]
    fn http_410_with_unknown_device_header_forgets_device_plain_410_keeps_it() {
        use std::io::{BufRead, BufReader, Read, Write};
        let dir = std::env::temp_dir().join(format!("thurm-push-410-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let start_server = |headers: &'static str| -> String {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0; len];
                    let _ = reader.read_exact(&mut body);
                    let _ = stream.write_all(headers.as_bytes());
                }
            });
            url
        };

        let plain_410 = start_server("HTTP/1.1 410 Gone\r\nContent-Length: 0\r\n\r\n");
        let unknown_410 = start_server(
            "HTTP/1.1 410 Gone\r\nX-Thurm-Device: unknown\r\nContent-Length: 0\r\n\r\n",
        );

        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "keep".into(),
            relay: plain_410,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "Keep".into(),
            ..Default::default()
        })
        .unwrap();
        p.register(Device {
            device: "drop".into(),
            relay: unknown_410,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "Drop".into(),
            ..Default::default()
        })
        .unwrap();

        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while p.devices.lock().iter().any(|d| d.device == "drop") {
            assert!(
                std::time::Instant::now() < deadline,
                "410 X-Thurm-Device: unknown did not forget device"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        p.settle();
        let remaining: Vec<_> = p.devices.lock().iter().map(|d| d.device.clone()).collect();
        assert_eq!(remaining, vec!["keep"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_reads_coalesce_by_pane_and_device_and_respect_cap() {
        let dev = |id: &str, host: &str| Device {
            device: id.into(),
            relay: "https://push.example.net".into(),
            secret: "s".repeat(32),
            host: host.into(),
            name: "iPhone".into(),
            ..Default::default()
        };

        let mut reads = Vec::new();
        coalesce_reads(&mut reads, 1, 10, vec![dev("d1", "h1")]);
        coalesce_reads(&mut reads, 1, 5, vec![dev("d1", "h2")]);
        coalesce_reads(&mut reads, 1, 20, vec![dev("d1", "h3")]);
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].seq, 20);
        assert_eq!(reads[0].devices[0].host, "h3");

        reads.clear();
        for i in 1..=(MAX_PENDING_READS as u64 + 10) {
            coalesce_reads(&mut reads, i, i, vec![dev("d1", "h1")]);
        }
        assert_eq!(reads.len(), MAX_PENDING_READS);
        assert_eq!(reads.first().unwrap().pane, 11);
        assert_eq!(reads.last().unwrap().pane, MAX_PENDING_READS as u64 + 10);
    }

    #[test]
    fn registered_devices_are_capped_while_updates_to_existing_succeed() {
        let dir = std::env::temp_dir().join(format!("thurm-push-dev-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);
        for i in 0..MAX_DEVICES {
            p.register(Device {
                device: format!("d-{i}"),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: format!("Phone {i}"),
                ..Default::default()
            })
            .unwrap();
        }
        assert!(
            p.register(Device {
                device: "d-extra".into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: "Extra".into(),
                ..Default::default()
            })
            .is_err()
        );
        // Updating an existing device ID stays allowed at cap.
        p.register(Device {
            device: "d-0".into(),
            relay: "https://push.example.net".into(),
            secret: "n".repeat(32),
            host: "studio-2".into(),
            name: "Phone 0".into(),
            ..Default::default()
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stalled_relay_does_not_block_healthy_relay() {
        use std::io::{BufRead, BufReader, Read, Write};
        let dir = std::env::temp_dir().join(format!("thurm-push-hol-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // Relay A accepts connection and stalls forever without sending response.
        let stalled_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay_a = format!(
            "http://127.0.0.1:{}",
            stalled_listener.local_addr().unwrap().port()
        );
        let (stalled_accepted_tx, stalled_accepted_rx) = crossbeam_channel::bounded(1);
        let stalled_accept_thread = std::thread::spawn(move || {
            if let Ok((stream, _)) = stalled_listener.accept() {
                let _ = stalled_accepted_tx.send(stream);
            }
        });

        // Relay B responds promptly and records (path, body).
        let healthy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay_b = format!(
            "http://127.0.0.1:{}",
            healthy_listener.local_addr().unwrap().port()
        );
        let (b_tx, b_rx) = crossbeam_channel::unbounded::<(String, serde_json::Value)>();
        std::thread::spawn(move || {
            for stream in healthy_listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if first.is_empty() {
                        first = line.clone();
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let path = first.split(' ').nth(1).unwrap_or("").to_owned();
                let _ = b_tx.send((path, serde_json::from_slice(&body).unwrap_or_default()));
            }
        });

        let p = Pusher::new(&dir, true);
        assert_eq!(p.worker_count(), 0, "workers must spawn lazily");
        p.register(Device {
            device: "dev-a".into(),
            relay: relay_a,
            secret: "a".repeat(32),
            host: "studio".into(),
            name: "PhoneA".into(),
            ..Default::default()
        })
        .unwrap();
        p.register(Device {
            device: "dev-b".into(),
            relay: relay_b,
            secret: "b".repeat(32),
            host: "studio".into(),
            name: "PhoneB".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(p.has_active_devices());

        // Trigger initial notice so Relay A stalls its worker mid-post.
        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        let stalled_stream = stalled_accepted_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("relay A connected");
        let (path, _) = b_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("relay B received initial notice despite stalled relay A");
        assert_eq!(path, "/v1/push");

        // Relay B also receives subsequent notice, read, and Live Activity updates promptly (<1s).
        p.notify(
            Notice {
                pane: 2,
                title: "Codex".into(),
                permission: Some(2),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        let (path, val) = b_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("relay B received second notice");
        assert_eq!(path, "/v1/push");
        assert_eq!(val["pane"], 2);

        p.read(2, &[]);
        let (path, val) = b_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("relay B received read");
        assert_eq!(path, "/v1/read");
        assert_eq!(val["pane"], 2);

        let state = ActivityState {
            agent: "Claude Code".into(),
            status: "working".into(),
            title: "task".into(),
            since: 100,
            permission: None,
            ..Default::default()
        };
        p.follow("dev-b", 3, "aabb".into(), Some(state)).unwrap();
        let (path, val) = b_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("relay B received live activity");
        assert_eq!(path, "/v1/activity");
        assert_eq!(val["pane"], 3);

        // Drop stalled TcpStream before dropping Pusher so Relay A's worker unblocks and joins.
        p.set_enabled(false);
        drop(stalled_stream);
        let _ = stalled_accept_thread.join();
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_relay_key_collapses_equivalent_urls() {
        assert_eq!(
            normalize_relay_key("  HTTPS://Push.Example.NET/  "),
            "https://push.example.net"
        );
        assert_eq!(
            normalize_relay_key("https://push.example.net:8443/Relay/V1///"),
            "https://push.example.net:8443/Relay/V1"
        );
        assert_eq!(
            normalize_relay_key("HTTP://[::1]:8080/"),
            "http://[::1]:8080"
        );
        assert_eq!(
            normalize_relay_key("HTTPS://[2001:DB8::1]:8443/api/"),
            "https://[2001:db8::1]:8443/api"
        );

        let dir = std::env::temp_dir().join(format!("thurm-push-norm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (relay, posts) = capturing_relay();
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay: format!("{relay}/"),
            secret: "a".repeat(32),
            host: "studio".into(),
            name: "P1".into(),
            ..Default::default()
        })
        .unwrap();
        let upper = relay.replacen("http://", "HTTP://", 1);
        p.register(Device {
            device: "d2".into(),
            relay: format!("{upper}///"),
            secret: "b".repeat(32),
            host: "studio".into(),
            name: "P2".into(),
            ..Default::default()
        })
        .unwrap();
        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        for _ in 0..2 {
            posts.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        assert_eq!(
            p.worker_count(),
            1,
            "equivalent relay URLs must share one worker"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn distinct_relays_capped_and_idle_worker_evicted_on_unregister() {
        let dir = std::env::temp_dir().join(format!("thurm-push-relay-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);

        let mut relays = Vec::new();
        let mut receivers = Vec::new();
        for i in 0..MAX_RELAY_WORKERS {
            let (relay, rx) = capturing_relay();
            p.register(Device {
                device: format!("d-{i}"),
                relay: relay.clone(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: format!("Phone {i}"),
                ..Default::default()
            })
            .unwrap();
            relays.push(relay);
            receivers.push(rx);
        }

        // Multiple devices sharing an already registered relay remain allowed.
        p.register(Device {
            device: "d-shared".into(),
            relay: format!("{}/", relays[0]),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "Shared".into(),
            ..Default::default()
        })
        .unwrap();

        // A 17th distinct relay is rejected.
        let (extra_relay, extra_rx) = capturing_relay();
        assert!(
            p.register(Device {
                device: "d-17".into(),
                relay: extra_relay.clone(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: "Extra".into(),
                ..Default::default()
            })
            .is_err()
        );

        // Spawn all 16 relay workers via notify.
        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        for rx in &receivers {
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        p.settle();
        assert_eq!(p.worker_count(), MAX_RELAY_WORKERS);

        // Unregistering the sole device on relay[15] allows registering extra_relay and evicts
        // relay[15]'s idle worker without exceeding MAX_RELAY_WORKERS.
        p.unregister("d-15").unwrap();
        p.register(Device {
            device: "d-17".into(),
            relay: extra_relay.clone(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "Extra".into(),
            ..Default::default()
        })
        .unwrap();

        p.notify(
            Notice {
                pane: 2,
                title: "Claude Code".into(),
                permission: Some(2),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        extra_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        p.settle();
        assert_eq!(p.worker_count(), MAX_RELAY_WORKERS);
        assert!(p.has_worker(&extra_relay));
        assert!(!p.has_worker(&relays[15]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_joins_all_relay_workers_cleanly() {
        let dir = std::env::temp_dir().join(format!("thurm-push-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (r1, rx1) = capturing_relay();
        let (r2, rx2) = capturing_relay();
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay: r1,
            secret: "a".repeat(32),
            host: "studio".into(),
            name: "P1".into(),
            ..Default::default()
        })
        .unwrap();
        p.register(Device {
            device: "d2".into(),
            relay: r2,
            secret: "b".repeat(32),
            host: "studio".into(),
            name: "P2".into(),
            ..Default::default()
        })
        .unwrap();
        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        rx1.recv_timeout(Duration::from_secs(2)).unwrap();
        rx2.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(p.worker_count(), 2);

        let started = std::time::Instant::now();
        drop(p);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "Pusher::drop took too long"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreferenced_worker_with_in_flight_post_is_not_evicted_from_under_settle() {
        use std::io::{BufRead, BufReader, Read, Write};
        let dir =
            std::env::temp_dir().join(format!("thurm-push-evict-settle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (in_flight_tx, in_flight_rx) = crossbeam_channel::bounded::<()>(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
        let slow_thread = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; len];
            let _ = reader.read_exact(&mut body);
            let _ = in_flight_tx.send(());
            let _ = release_rx.recv();
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });

        let p = Arc::new(Pusher::new(&dir, true));
        p.register(Device {
            device: "d-0".into(),
            relay: slow_relay.clone(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "Slow".into(),
            ..Default::default()
        })
        .unwrap();

        let mut relays = Vec::new();
        let mut receivers = Vec::new();
        for i in 1..MAX_RELAY_WORKERS {
            let (relay, rx) = capturing_relay();
            p.register(Device {
                device: format!("d-{i}"),
                relay: relay.clone(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: format!("Phone {i}"),
                ..Default::default()
            })
            .unwrap();
            relays.push(relay);
            receivers.push(rx);
        }

        // Spawn all MAX_RELAY_WORKERS workers; d-0 holds `sending` mid-HTTP-POST.
        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        in_flight_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("slow relay HTTP POST in flight");
        for rx in &receivers {
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        assert_eq!(p.worker_count(), MAX_RELAY_WORKERS);

        // Unregister d-0 so slow_relay's worker is now unreferenced, and register a new relay.
        p.unregister("d-0").unwrap();
        let (extra_relay, extra_rx) = capturing_relay();
        p.register(Device {
            device: "d-extra".into(),
            relay: extra_relay.clone(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "Extra".into(),
            ..Default::default()
        })
        .unwrap();

        // ensure_worker must NOT evict slow_relay while its HTTP POST is still in flight.
        let (q_opt, evicted) = p.ensure_worker(&normalize_relay_key(&extra_relay));
        assert!(q_opt.is_none());
        assert!(evicted.is_empty());
        assert!(p.has_worker(&slow_relay));
        assert!(!p.has_worker(&extra_relay));
        assert_eq!(p.worker_count(), MAX_RELAY_WORKERS);

        // Therefore settle() still sees slow_relay and blocks until its in-flight POST finishes.
        let (settled_tx, settled_rx) = crossbeam_channel::bounded::<()>(1);
        let p_settle = Arc::clone(&p);
        std::thread::spawn(move || {
            p_settle.settle();
            let _ = settled_tx.send(());
        });
        assert!(
            settled_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "settle() returned while unreferenced worker still had an HTTP POST in flight"
        );

        release_tx.send(()).unwrap();
        settled_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("settle() did not complete after in-flight POST finished");
        let _ = slow_thread.join();

        // Once slow_relay is idle, ensure_worker evicts it cleanly and serves extra_relay.
        p.notify(
            Notice {
                pane: 2,
                title: "Claude Code".into(),
                permission: Some(2),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        extra_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        p.settle();
        assert!(!p.has_worker(&slow_relay));
        assert!(p.has_worker(&extra_relay));
        assert_eq!(p.worker_count(), MAX_RELAY_WORKERS);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saturated_relay_workers_retain_follow_and_retry_when_slot_frees() {
        use std::io::{BufRead, BufReader, Read, Write};
        struct BusyRelays {
            release_txs: Vec<crossbeam_channel::Sender<()>>,
            threads: Vec<std::thread::JoinHandle<()>>,
        }
        impl Drop for BusyRelays {
            fn drop(&mut self) {
                for tx in self.release_txs.drain(..) {
                    let _ = tx.send(());
                }
                for handle in self.threads.drain(..) {
                    let _ = handle.join();
                }
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "thurm-push-saturated-activity-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let p = Pusher::new(&dir, true);
        let mut busy_relays = Vec::with_capacity(MAX_RELAY_WORKERS);
        let mut in_flight_rxs = Vec::with_capacity(MAX_RELAY_WORKERS);
        let mut release_txs = Vec::with_capacity(MAX_RELAY_WORKERS);
        let mut busy_threads = Vec::with_capacity(MAX_RELAY_WORKERS);

        for i in 0..MAX_RELAY_WORKERS {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let (in_flight_tx, in_flight_rx) = crossbeam_channel::bounded::<()>(1);
            let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
            let handle = std::thread::spawn(move || {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let _ = in_flight_tx.send(());
                let _ = release_rx.recv();
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            });
            p.register(Device {
                device: format!("busy-{i}"),
                relay: relay.clone(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: format!("Busy {i}"),
                ..Default::default()
            })
            .unwrap();
            busy_relays.push(relay);
            in_flight_rxs.push(in_flight_rx);
            release_txs.push(release_tx);
            busy_threads.push(handle);
        }

        // Saturate all MAX_RELAY_WORKERS relay workers mid-HTTP-POST, then unregister their devices
        // so every worker is unreferenced yet non-evictable (`sending` held).
        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        for (i, rx) in in_flight_rxs.iter().enumerate() {
            rx.recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|e| panic!("busy relay {i} POST did not enter flight: {e}"));
        }
        let mut busy = BusyRelays {
            release_txs,
            threads: busy_threads,
        };
        assert_eq!(p.worker_count(), MAX_RELAY_WORKERS);
        for i in 0..MAX_RELAY_WORKERS {
            p.unregister(&format!("busy-{i}")).unwrap();
        }
        assert!(p.devices.lock().is_empty());

        // Register a 17th device on a fresh relay and seed a follow without spawning its worker
        // (active permission prompt sets `post = false`).
        let (target_relay, target_posts) = capturing_relay();
        p.register(Device {
            device: "d-target".into(),
            relay: target_relay.clone(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "Target".into(),
            ..Default::default()
        })
        .unwrap();
        let asking = ActivityState {
            agent: "Claude Code".into(),
            status: "permission".into(),
            title: "Fix the sidebar".into(),
            since: 1,
            permission: Some(7),
            ..Default::default()
        };
        p.follow("d-target", 9, "aa11".into(), Some(asking.clone()))
            .unwrap();
        assert!(!p.has_worker(&target_relay));

        // Follow calls under saturation: ending an already-exited agent returns Err, and starting
        // a non-permission follow leaves `last` as `None` so a later update retries it.
        let working = ActivityState {
            status: "working".into(),
            permission: None,
            ..asking.clone()
        };
        let end_err = p
            .follow("d-target", 10, "bb22".into(), None)
            .expect_err("follow with None must fail when relay worker limit is saturated");
        assert!(
            end_err.contains("push relay worker limit reached"),
            "{end_err}"
        );
        p.follow("d-target", 11, "cc33".into(), Some(working.clone()))
            .unwrap();

        // Ending pane 9 while all 16 workers are busy fails to queue the end job and must retain
        // the follow with `f.last` intact instead of dropping it.
        p.agent_changed(9, None, &[]);
        assert!(!p.has_worker(&target_relay));
        assert!(
            target_posts
                .recv_timeout(Duration::from_millis(100))
                .is_err()
        );
        {
            let follows = p.follows.lock();
            assert_eq!(follows.len(), 2);
            let f9 = follows.iter().find(|f| f.pane == 9).unwrap();
            assert_eq!(f9.device, "d-target");
            assert_eq!(f9.token, "aa11");
            assert_eq!(f9.last, Some(asking.clone()));
            let f11 = follows.iter().find(|f| f.pane == 11).unwrap();
            assert_eq!(f11.last, None);
        }
        {
            let persisted = Pusher::new(&dir, true).follows.lock().clone();
            assert_eq!(persisted.len(), 2);
            assert_eq!(
                persisted.iter().find(|f| f.pane == 9).unwrap().last,
                Some(asking)
            );
            assert_eq!(persisted.iter().find(|f| f.pane == 11).unwrap().last, None);
        }

        // Release busy relay 0 and wait until its worker releases `sending`, freeing one slot.
        let q0 = {
            let workers = p.workers.lock();
            Arc::clone(
                &workers
                    .get(&normalize_relay_key(&busy_relays[0]))
                    .unwrap()
                    .queue,
            )
        };
        busy.release_txs.remove(0).send(()).unwrap();
        busy.threads.remove(0).join().unwrap();
        drop(q0.sending.lock());

        // Retrying `agent_changed(9, None, &[])` now evicts the idle unreferenced worker, queues
        // and delivers the end job, and removes the follow cleanly.
        p.agent_changed(9, None, &[]);
        let end: serde_json::Value = serde_json::from_str(
            &target_posts
                .recv_timeout(Duration::from_secs(5))
                .expect("end job after slot freed"),
        )
        .unwrap();
        assert_eq!(end["event"], "end");
        assert_eq!(end["token"], "aa11");
        assert_eq!(end["state"]["status"], "ended");
        assert_eq!(end["state"]["title"], "Fix the sidebar");

        // Pane 11's follow had `last: None`, so sending `working` again delivers it now.
        p.agent_changed(11, Some(working), &[]);
        let upd: serde_json::Value = serde_json::from_str(
            &target_posts
                .recv_timeout(Duration::from_secs(5))
                .expect("retried working update after slot freed"),
        )
        .unwrap();
        assert_eq!(upd["event"], "update");
        assert_eq!(upd["token"], "cc33");
        assert_eq!(upd["state"]["status"], "working");

        assert!(!p.has_worker(&busy_relays[0]));
        assert!(p.has_worker(&target_relay));
        assert_eq!(p.worker_count(), MAX_RELAY_WORKERS);
        {
            let follows = p.follows.lock();
            assert_eq!(follows.len(), 1);
            assert_eq!(follows[0].pane, 11);
            assert_eq!(
                follows[0].last.as_ref().map(|s| s.status.as_str()),
                Some("working")
            );
        }

        // Unblock and join all remaining stalled relay threads/streams before dropping `Pusher`.
        drop(busy);
        p.settle();
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn canonical_request_path_handles_prefixes_slashes_ports_ipv6_and_edge_cases() {
        let cases = [
            ("https://relay.example.com", "/v1/push", "/v1/push"),
            ("https://relay.example.com/", "/v1/push", "/v1/push"),
            ("https://relay.example.com///", "/v1/push", "/v1/push"),
            ("https://example.com/relay", "/v1/push", "/relay/v1/push"),
            ("https://example.com/relay/", "/v1/push", "/relay/v1/push"),
            (
                "https://example.com/a/b///",
                "v1/activity",
                "/a/b/v1/activity",
            ),
            ("http://127.0.0.1:8080/relay", "/v1/read", "/relay/v1/read"),
            ("http://[::1]:8080/relay/", "/v1/push", "/relay/v1/push"),
            ("http://[::1]:8080", "/v1/push", "/v1/push"),
            ("https://example.com/relay/", "", "/relay"),
            ("https://example.com/relay/", "/", "/relay"),
            ("https://example.com", "", "/"),
            ("https://example.com", "/", "/"),
            // Explicit port, whitespace, uppercase scheme/host (preserving path case)
            ("https://relay.example.com:8443", "v1/push", "/v1/push"),
            (
                "  HTTPS://Relay.Example.COM:8443/Relay/  ",
                "/v1/push",
                "/Relay/v1/push",
            ),
            // Defensive stripping of query and fragment on both relay and path
            (
                "https://example.com/relay/?token=1#frag",
                "/v1/push?x=2#y",
                "/relay/v1/push",
            ),
            (
                "https://example.com?q=1",
                "/v1/read#section?ignored=1",
                "/v1/read",
            ),
            (
                "https://example.com/relay/#frag?q=1",
                "/?ignored=1",
                "/relay",
            ),
            // Clean fallback when relay fails URI parsing or parses as scheme-only host:port
            ("https://bad host/relay/", "/v1/push", "/relay/v1/push"),
            ("https://bad host", "/v1/push", "/v1/push"),
            ("example.com/relay/", "v1/read", "/relay/v1/read"),
            ("localhost:8080/relay/", "/v1/push", "/relay/v1/push"),
            ("example.com:8443/relay/", "/v1/read", "/relay/v1/read"),
            ("localhost:8080", "/v1/push", "/v1/push"),
            ("[::1]:8080/relay/", "/v1/push", "/relay/v1/push"),
            ("/relay/", "/v1/push", "/relay/v1/push"),
            ("", "/v1/push", "/v1/push"),
            ("", "", "/"),
        ];
        for (relay, path, expected) in cases {
            let target = request_target(relay, path);
            assert_eq!(
                target.canonical_path, expected,
                "relay={relay:?} path={path:?}"
            );
            assert_eq!(
                canonical_request_path(relay, path),
                expected,
                "relay={relay:?} path={path:?}"
            );
            let relay_clean = relay.trim().split(['?', '#']).next().unwrap_or("");
            if let Ok(relay_uri) = relay_clean.parse::<ureq::http::Uri>()
                && relay_uri.scheme().is_some()
                && relay_uri.authority().is_some()
            {
                let parsed: ureq::http::Uri = target.url.parse().unwrap_or_else(|e| {
                    panic!(
                        "target.url {:?} must parse as Uri for relay={relay:?} path={path:?}: {e}",
                        target.url
                    )
                });
                assert_eq!(
                    parsed.path(),
                    target.canonical_path,
                    "relay={relay:?} path={path:?} url={:?}",
                    target.url
                );
                assert_eq!(
                    parsed.path(),
                    canonical_request_path(relay, path),
                    "relay={relay:?} path={path:?} url={:?}",
                    target.url
                );
                assert!(
                    parsed.query().is_none(),
                    "relay={relay:?} path={path:?} url={:?}",
                    target.url
                );
            }
        }
        for activity_path in ["/v1/activity", "v1/activity", "/v1/activity?foo=1"] {
            let target = request_target("https://example.com/relay/", activity_path);
            assert_eq!(
                target.relative_path, "v1/activity",
                "activity_path={activity_path:?}"
            );
        }
    }

    #[test]
    fn signature_v2_matches_cross_repo_golden_vectors_and_domain_separates() {
        let secret = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
        let ts = 1_700_000_000u64;

        let vectors = [
            (
                "POST",
                "/v1/push",
                r#"{"device":"dev-1","host":"studio","pane":3,"title":"Claude Code","body":"Allow tool?","permission":9,"seq":1}"#,
                Some("e9c354d941523229ad321f1d87d06b9a75b7de9e904ea8563f4b249abad27b24"),
                "f9a12c1d59f7de89838b17956eda16931719e30c4985dcfdfce372cf160c5cf4",
            ),
            (
                "POST",
                "/v1/activity",
                r#"{"device":"dev-1","host":"studio","pane":3,"token":"ab12cd","event":"update","state":{"agent":"Claude Code","status":"working","title":"thurm","since":1700000000}}"#,
                Some("f43d2c98e168ad0d313bd5fb57bd6e6e2be8bca609cd7eb4544cfb8e3287b42c"),
                "ca47924e703b2217ee336923f2890f7f3566cfd1eb978fa09e63d11a578ade2d",
            ),
            (
                "POST",
                "/v1/read",
                r#"{"device":"dev-1","host":"studio","pane":3,"seq":41}"#,
                Some("67fd47fae0ed53a2c497e76ef91efba2df16f2b2d84a5e9c7eec8f33cfda5aeb"),
                "b62d920346d9252c4c7a3dc248701c9092f623b64fbf5e244cf7a25aaab797dc",
            ),
            (
                "PUT",
                "/v1/devices/dev-1",
                r#"{"apns_token":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","sandbox":false}"#,
                Some("cd365ee8d6034d8066d7dd088103f2e61c85a90a166b9feb34b2446c8fe4afca"),
                "ed3d65bb9be0b957990ea31c717d7d3a240d24fea24c374940eca195e1822173",
            ),
            (
                "DELETE",
                "/v1/devices/dev-1",
                "dev-1",
                Some("2eb2ce2733c50d6138a7446ad625f2ff75a5badc791cb212a5d360c100811501"),
                "d0ad154d7dd794926ae6edfcecc4956e39edc0e85ee001ba312d8d812e49786b",
            ),
            (
                "POST",
                "/v1/push",
                r#"{"device":"dev-1","title":"t","body":"b"}"#,
                None,
                "cd26a45b34f1a8e4d9a23cf0cd7fd62da269e2aea5e020762ad85e0fa1c27327",
            ),
        ];

        for (method, path, body, expected_v1, expected_v2) in vectors {
            let v1 = signature(secret, ts, body);
            let v2 = signature_v2(secret, method, path, ts, body);
            assert_eq!(v2.len(), 64);
            assert!(
                v2.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "v2 must be lowercase hex: {v2}"
            );
            assert_ne!(v2, v1, "v2 must differ from v1 for {method} {path}");
            if let Some(ev1) = expected_v1 {
                assert_eq!(v1, ev1, "v1 mismatch for {method} {path}");
            }
            assert_eq!(v2, expected_v2, "v2 mismatch for {method} {path}");
        }

        // Method normalization (lowercase/mixed-case -> ASCII uppercase).
        assert_eq!(
            signature_v2(secret, "post", "/v1/push", ts, vectors[0].2),
            vectors[0].4
        );
        assert_eq!(
            signature_v2(secret, "PoSt", "/v1/push", ts, vectors[0].2),
            vectors[0].4
        );
        assert_eq!(
            signature_v2(secret, "put", "/v1/devices/dev-1", ts, vectors[3].2),
            vectors[3].4
        );
        assert_eq!(
            signature_v2(secret, "delete", "/v1/devices/dev-1", ts, "dev-1"),
            vectors[4].4
        );

        // Domain separation across method, path, timestamp, body, and secret.
        let base_body = r#"{"device":"dev-1","seq":1}"#;
        let baseline = signature_v2(secret, "POST", "/v1/push", ts, base_body);
        assert_ne!(
            baseline,
            signature_v2(secret, "PUT", "/v1/push", ts, base_body)
        );
        assert_ne!(
            baseline,
            signature_v2(secret, "POST", "/v1/activity", ts, base_body)
        );
        assert_ne!(
            baseline,
            signature_v2(secret, "POST", "/v1/read", ts, base_body)
        );
        assert_ne!(
            baseline,
            signature_v2(secret, "POST", "/relay/v1/push", ts, base_body)
        );
        assert_ne!(
            baseline,
            signature_v2(secret, "POST", "/v1/push", ts + 1, base_body)
        );
        assert_ne!(
            baseline,
            signature_v2(
                secret,
                "POST",
                "/v1/push",
                ts,
                r#"{"device":"dev-1","seq":2}"#
            )
        );
        assert_ne!(
            baseline,
            signature_v2("ff".repeat(32).as_str(), "POST", "/v1/push", ts, base_body)
        );
    }

    #[derive(Debug)]
    struct CapturedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: String,
    }

    fn start_capturing_http_server() -> (String, crossbeam_channel::Receiver<CapturedRequest>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (tx, rx) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let path = parts.next().unwrap_or("").to_owned();

                let mut headers = HashMap::new();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((name, val)) = line.split_once(':') {
                        let key = name.trim().to_ascii_lowercase();
                        let value = val.trim().to_owned();
                        if key == "content-length" {
                            content_len = value.parse().unwrap_or(0);
                        }
                        headers.insert(key, value);
                    }
                }
                let mut body = vec![0u8; content_len];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let body_str = String::from_utf8(body).expect("request body must be UTF-8");
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = tx.send(CapturedRequest {
                    method,
                    path,
                    headers,
                    body: body_str,
                });
            }
        });
        (url, rx)
    }

    fn assert_pusher_http_contracts(tag: &str, relay_suffix: &str, expected_prefix: &str) {
        let dir = std::env::temp_dir().join(format!(
            "thurm-push-http-contract-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let (base_url, rx) = start_capturing_http_server();
        let relay = format!("{base_url}{relay_suffix}");
        let secret = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff".to_owned();

        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "dev-1".into(),
            relay: relay.clone(),
            secret: secret.clone(),
            host: "studio".into(),
            name: "Phone".into(),
            ..Default::default()
        })
        .unwrap();

        let wait = Duration::from_secs(5);
        let assert_req =
            |endpoint: &str, before_ts: u64, expected_event: Option<&str>| -> CapturedRequest {
                let req = rx.recv_timeout(wait).unwrap_or_else(|e| {
                    panic!("[{tag}] missing request for {endpoint}: {e}");
                });
                let after_ts = now_secs();
                let expected_wire_path = format!("{expected_prefix}{endpoint}");
                assert_eq!(req.method, "POST", "[{tag}] method");
                assert_eq!(req.path, expected_wire_path, "[{tag}] wire path");
                assert_eq!(
                    req.path,
                    canonical_request_path(&relay, endpoint),
                    "[{tag}] canonical path parity"
                );
                assert_eq!(
                    req.headers.get("content-type").map(String::as_str),
                    Some("application/json"),
                    "[{tag}] content-type"
                );
                let ts_hdr = req
                    .headers
                    .get("x-thurm-timestamp")
                    .expect("missing x-thurm-timestamp");
                let ts: u64 = ts_hdr.parse().expect("timestamp header must parse as u64");
                assert!(
                    ts >= before_ts.saturating_sub(2) && ts <= after_ts.saturating_add(2),
                    "[{tag}] timestamp {ts} outside [{before_ts}..{after_ts}]"
                );
                assert_eq!(
                    req.headers.get("x-thurm-signature").map(String::as_str),
                    Some(signature(&secret, ts, &req.body).as_str()),
                    "[{tag}] v1 signature mismatch on {endpoint}"
                );
                let expected_v2 = signature_v2(&secret, "POST", &req.path, ts, &req.body);
                assert_eq!(
                    req.headers.get("x-thurm-signature-v2").map(String::as_str),
                    Some(expected_v2.as_str()),
                    "[{tag}] v2 signature mismatch on {endpoint}"
                );
                if !expected_prefix.is_empty() {
                    let unprefixed_v2 = signature_v2(&secret, "POST", endpoint, ts, &req.body);
                    assert_ne!(
                        expected_v2, unprefixed_v2,
                        "[{tag}] prefixed v2 signature must bind base prefix"
                    );
                }
                if let Some(ev) = expected_event {
                    let parsed: serde_json::Value = serde_json::from_str(&req.body).unwrap();
                    assert_eq!(parsed["event"], ev, "[{tag}] activity event");
                }
                req
            };

        let before = now_secs();
        p.notify(
            Notice {
                pane: 3,
                title: "Claude Code".into(),
                permission: Some(9),
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        assert_req("/v1/push", before, None);

        let before = now_secs();
        p.read(3, &[]);
        assert_req("/v1/read", before, None);

        let before = now_secs();
        p.follow(
            "dev-1",
            3,
            "ab12cd".into(),
            Some(ActivityState {
                agent: "Claude Code".into(),
                status: "working".into(),
                title: "thurm".into(),
                since: before,
                permission: None,
                ..Default::default()
            }),
        )
        .unwrap();
        assert_req("/v1/activity", before, Some("update"));

        let before = now_secs();
        p.agent_changed(3, None, &[]);
        assert_req("/v1/activity", before, Some("end"));

        p.set_rules(
            "dev-1",
            thurm_proto::PushRules {
                push_to_start: true,
                ..Default::default()
            },
        )
        .unwrap();
        let before = now_secs();
        p.agent_changed(
            4,
            Some(ActivityState {
                agent: "Claude Code".into(),
                status: "working".into(),
                title: "thurm".into(),
                since: before,
                permission: None,
                ..Default::default()
            }),
            &[],
        );
        assert_req("/v1/activity", before, Some("start"));

        p.settle();
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pusher_sends_v1_and_v2_signatures_and_canonical_paths_for_all_endpoints() {
        assert_pusher_http_contracts("root", "", "");
        assert_pusher_http_contracts("prefixed-slash", "/relay/", "/relay");
        assert_pusher_http_contracts("prefixed-noslash", "/relay", "/relay");
    }

    #[test]
    fn push_payloads_match_strict_relay_schemas() {
        use std::collections::BTreeSet;
        let device = Device {
            device: "dev-1".into(),
            relay: "https://relay.example.com".into(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "Phone".into(),
            ..Default::default()
        };

        // 1. POST /v1/push payload schema across all NoticeKind variants + None
        let expected_push_keys: BTreeSet<&str> = [
            "body",
            "device",
            "host",
            "pane",
            "permission",
            "seq",
            "title",
        ]
        .into_iter()
        .collect();
        for (kind, permission) in [
            (Some(NoticeKind::Permission), Some(9)),
            (Some(NoticeKind::NeedsInput), None),
            (Some(NoticeKind::Done), None),
            (Some(NoticeKind::Error), None),
            (None, None),
            (None, Some(9)),
        ] {
            let raw = body(
                &device,
                &Notice {
                    pane: 3,
                    title: "Claude Code".into(),
                    permission,
                    kind,
                    escalated: false,
                },
                42,
            );
            let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let obj = v.as_object().unwrap();
            let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
            assert_eq!(
                keys, expected_push_keys,
                "kind={kind:?} perm={permission:?}"
            );
            assert!(obj["device"].is_string());
            assert!(obj["host"].is_string());
            assert!(obj["pane"].is_u64());
            assert!(obj["title"].is_string());
            assert!(obj["body"].is_string());
            assert_eq!(obj["seq"].as_u64(), Some(42));
            match permission {
                Some(p) => assert_eq!(obj["permission"].as_u64(), Some(p)),
                None => assert!(obj["permission"].is_null()),
            }
        }

        // 2. POST /v1/activity payload schema for update/end and Some/None permission
        let expected_activity_keys: BTreeSet<&str> =
            ["device", "event", "host", "pane", "state", "token"]
                .into_iter()
                .collect();
        let expected_state_keys: BTreeSet<&str> =
            ["agent", "permission", "since", "status", "title"]
                .into_iter()
                .collect();
        for (end, expected_event, permission) in [
            (false, "update", Some(7)),
            (false, "update", None),
            (true, "end", None),
        ] {
            let raw = activity_body(
                &device,
                "ab12cd",
                3,
                &ActivityState {
                    agent: "Claude Code".into(),
                    status: if permission.is_some() {
                        "permission".into()
                    } else if end {
                        "ended".into()
                    } else {
                        "working".into()
                    },
                    title: "thurm".into(),
                    since: 1_700_000_000,
                    permission,
                    ..Default::default()
                },
                end,
            );
            let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let obj = v.as_object().unwrap();
            let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
            assert_eq!(keys, expected_activity_keys);
            assert!(obj["device"].is_string());
            assert!(obj["host"].is_string());
            assert_eq!(obj["pane"].as_u64(), Some(3));
            assert!(obj["token"].is_string());
            assert_eq!(obj["event"].as_str(), Some(expected_event));

            let state_obj = obj["state"].as_object().unwrap();
            let state_keys: BTreeSet<&str> = state_obj.keys().map(String::as_str).collect();
            assert_eq!(state_keys, expected_state_keys);
            assert!(state_obj["agent"].is_string());
            assert!(state_obj["status"].is_string());
            assert!(state_obj["title"].is_string());
            assert_eq!(state_obj["since"].as_u64(), Some(1_700_000_000));
            match permission {
                Some(p) => assert_eq!(state_obj["permission"].as_u64(), Some(p)),
                None => assert!(state_obj["permission"].is_null()),
            }
        }

        // 3. POST /v1/activity payload schema for Push-to-Start (event: "start", no token, no state.request)
        let expected_start_keys: BTreeSet<&str> = [
            "attributes",
            "attributes-type",
            "device",
            "event",
            "host",
            "pane",
            "state",
        ]
        .into_iter()
        .collect();
        let expected_attr_keys: BTreeSet<&str> = ["host", "pane"].into_iter().collect();
        for permission in [None, Some(7)] {
            let raw = start_activity_body(
                &device,
                3,
                &ActivityState {
                    agent: "Claude Code".into(),
                    status: if permission.is_some() {
                        "permission".into()
                    } else {
                        "working".into()
                    },
                    title: "thurm".into(),
                    since: 1_700_000_000,
                    permission,
                    ..Default::default()
                },
            );
            let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let obj = v.as_object().unwrap();
            let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
            assert_eq!(keys, expected_start_keys);
            assert_eq!(obj["device"].as_str(), Some("dev-1"));
            assert_eq!(obj["host"].as_str(), Some("studio"));
            assert_eq!(obj["pane"].as_u64(), Some(3));
            assert_eq!(obj["event"].as_str(), Some("start"));
            assert_eq!(
                obj["attributes-type"].as_str(),
                Some("AgentActivityAttributes")
            );
            let attr_obj = obj["attributes"].as_object().unwrap();
            let attr_keys: BTreeSet<&str> = attr_obj.keys().map(String::as_str).collect();
            assert_eq!(attr_keys, expected_attr_keys);
            assert_eq!(attr_obj["host"].as_str(), Some("studio"));
            assert_eq!(attr_obj["pane"].as_u64(), Some(3));
            let state_obj = obj["state"].as_object().unwrap();
            let state_keys: BTreeSet<&str> = state_obj.keys().map(String::as_str).collect();
            assert_eq!(state_keys, expected_state_keys);
            assert!(!state_obj.contains_key("request"));
        }

        // 4. POST /v1/read payload schema
        let expected_read_keys: BTreeSet<&str> =
            ["device", "host", "pane", "seq"].into_iter().collect();
        let raw = read_body(&device, 3, 41);
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let obj = v.as_object().unwrap();
        let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(keys, expected_read_keys);
        assert!(obj["device"].is_string());
        assert!(obj["host"].is_string());
        assert_eq!(obj["pane"].as_u64(), Some(3));
        assert_eq!(obj["seq"].as_u64(), Some(41));
        assert!(!obj["seq"].is_null());
    }

    #[test]
    fn post_status_and_header_contract_and_no_redirect_leak() {
        use std::io::{BufRead, BufReader, Read, Write};

        let start_fixed_server = |raw_response: &'static str| -> String {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0u8; len];
                    let _ = reader.read_exact(&mut body);
                    let _ = stream.write_all(raw_response.as_bytes());
                }
            });
            url
        };

        let agent = http_agent();
        let make_device = |relay: String| Device {
            device: "dev-1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "Phone".into(),
            ..Default::default()
        };

        // 404 & 410 with X-Thurm-Device: unknown (and uppercase UNKNOWN) -> Gone
        for resp in [
            "HTTP/1.1 404 Not Found\r\nX-Thurm-Device: unknown\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 410 Gone\r\nX-Thurm-Device: UNKNOWN\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ] {
            let dev = make_device(start_fixed_server(resp));
            for path in ["/v1/push", "/v1/read", "/v1/activity"] {
                let res = post(&agent, &dev, path, "{}");
                assert!(matches!(res, Err(PostError::Gone)), "{path}: {res:?}");
            }
        }

        // 404 & 410 without X-Thurm-Device: unknown -> Other
        for resp in [
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 410 Gone\r\nX-Thurm-Device: other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ] {
            let dev = make_device(start_fixed_server(resp));
            for path in ["/v1/push", "/v1/read", "/v1/activity"] {
                let res = post(&agent, &dev, path, "{}");
                assert!(matches!(res, Err(PostError::Other(_))), "{path}: {res:?}");
            }
        }

        // 404 & 410 with X-Thurm-Activity: unknown -> ActivityGone on /v1/activity, Other on /v1/push & /v1/read
        for resp in [
            "HTTP/1.1 404 Not Found\r\nX-Thurm-Activity: unknown\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 410 Gone\r\nX-Thurm-Activity: UNKNOWN\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ] {
            let dev = make_device(start_fixed_server(resp));
            let res = post(&agent, &dev, "/v1/activity", "{}");
            assert!(matches!(res, Err(PostError::ActivityGone)), "{res:?}");
            for path in ["/v1/push", "/v1/read"] {
                let res = post(&agent, &dev, path, "{}");
                assert!(matches!(res, Err(PostError::Other(_))), "{path}: {res:?}");
            }
        }

        // 404 with BOTH X-Thurm-Device: unknown and X-Thurm-Activity: unknown on /v1/activity -> Gone
        let both_dev = make_device(start_fixed_server(
            "HTTP/1.1 404 Not Found\r\nX-Thurm-Device: unknown\r\nX-Thurm-Activity: unknown\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ));
        let res = post(&agent, &both_dev, "/v1/activity", "{}");
        assert!(matches!(res, Err(PostError::Gone)), "{res:?}");

        // 302 redirect to a second local TCP listener -> Other, zero connections to target
        let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target_url = format!("http://127.0.0.1:{}", target.local_addr().unwrap().port());
        let (target_tx, target_rx) = crossbeam_channel::bounded::<()>(1);
        std::thread::spawn(move || {
            if target.accept().is_ok() {
                let _ = target_tx.send(());
            }
        });

        let redirect_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let redirect_url = format!(
            "http://127.0.0.1:{}",
            redirect_listener.local_addr().unwrap().port()
        );
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = redirect_listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {target_url}/v1/push\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let redir_dev = make_device(redirect_url);
        let res = post(&agent, &redir_dev, "/v1/push", "{}");
        assert!(matches!(res, Err(PostError::Other(_))), "{res:?}");
        assert!(
            target_rx.recv_timeout(Duration::from_millis(250)).is_err(),
            "redirect target must receive zero connections"
        );
    }

    #[test]
    fn push_rules_persistence_and_backward_compat() {
        let dir = std::env::temp_dir().join(format!("thurm-push-rules-compat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Legacy push-devices.json without `"rules"` field deserializes with defaults.
        let legacy_json = serde_json::json!([{
            "device": "dev-legacy",
            "relay": "https://relay.example.com",
            "secret": "s".repeat(32),
            "host": "studio",
            "name": "iPhone"
        }]);
        std::fs::write(
            dir.join("push-devices.json"),
            serde_json::to_vec(&legacy_json).unwrap(),
        )
        .unwrap();

        let p = Pusher::new(&dir, true);
        {
            let devs = p.devices.lock();
            assert_eq!(devs.len(), 1);
            assert_eq!(devs[0].rules, thurm_proto::PushRules::default());
        }

        // Missing device is rejected cleanly.
        let err = p
            .set_rules("missing", thurm_proto::PushRules::default())
            .unwrap_err();
        assert_eq!(err, "register the device for push first");

        // Disabled pusher rejects set_rules.
        p.set_enabled(false);
        assert!(
            p.set_rules("dev-legacy", thurm_proto::PushRules::default())
                .is_err()
        );
        p.set_enabled(true);

        // Existing follows stay intact; custom rules persist across Pusher::new; disabling
        // push_to_start clears pending_starts for that device.
        let perm_state = ActivityState {
            agent: "Claude Code".into(),
            status: "permission".into(),
            title: "Task".into(),
            since: 1_700_000_000,
            permission: Some(1),
            ..Default::default()
        };
        p.follow("dev-legacy", 1, "aa11".into(), Some(perm_state))
            .unwrap();
        p.pending_starts.lock().insert(
            ("dev-legacy".into(), 2),
            PendingStart {
                started_at: std::time::Instant::now(),
                generation: 99,
            },
        );
        let custom = thurm_proto::PushRules {
            enabled: true,
            permission: true,
            needs_input: false,
            done: false,
            error: true,
            push_to_start: true,
        };
        p.set_rules("dev-legacy", custom.clone()).unwrap();
        assert!(p.pending_starts.lock().contains_key(&("dev-legacy".into(), 2)));
        assert_eq!(p.follows.lock().len(), 1);

        // No-op set_rules with push_to_start: false still clears pending_starts.
        let off_pts = thurm_proto::PushRules {
            push_to_start: false,
            ..custom.clone()
        };
        p.set_rules("dev-legacy", off_pts.clone()).unwrap();
        assert!(!p.pending_starts.lock().contains_key(&("dev-legacy".into(), 2)));
        // Calling again with same off_pts and a synthetic pending_start clears it on no-op too.
        p.pending_starts.lock().insert(
            ("dev-legacy".into(), 2),
            PendingStart {
                started_at: std::time::Instant::now(),
                generation: 100,
            },
        );
        p.set_rules("dev-legacy", off_pts.clone()).unwrap();
        assert!(!p.pending_starts.lock().contains_key(&("dev-legacy".into(), 2)));
        assert_eq!(p.follows.lock().len(), 1);

        drop(p);
        let p2 = Pusher::new(&dir, true);
        assert_eq!(p2.devices.lock()[0].rules, off_pts);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_with_policy_and_store_use_identity_checks() {
        let dir = std::env::temp_dir().join(format!("thurm-push-identity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);

        let d1 = Device {
            device: "d1".into(),
            relay: "https://relay-a.example.com".into(),
            secret: "a".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        };
        p.register(d1.clone()).unwrap();

        let custom_rules = thurm_proto::PushRules {
            enabled: true,
            permission: true,
            needs_input: false,
            done: false,
            error: true,
            push_to_start: true,
        };
        let perm_state = ActivityState {
            agent: "Claude Code".into(),
            status: "permission".into(),
            title: "Task".into(),
            since: 1_700_000_000,
            permission: Some(1),
            ..Default::default()
        };
        p.set_rules("d1", custom_rules.clone()).unwrap();
        let gen_after_rules = p.devices.lock()[0].push_start_gen;
        assert!(gen_after_rules > 0);
        p.follow("d1", 1, "aa11".into(), Some(perm_state.clone()))
            .unwrap();
        p.pending_starts.lock().insert(
            ("d1".into(), 2),
            PendingStart {
                started_at: std::time::Instant::now(),
                generation: 5,
            },
        );

        // 1. Same registration (from RegisterPushDevice with default rules) preserves rules,
        // push_start_gen, follows, and pending_starts.
        p.register(d1.clone()).unwrap();
        assert_eq!(p.devices.lock()[0].rules, custom_rules);
        assert_eq!(p.devices.lock()[0].push_start_gen, gen_after_rules);
        assert_eq!(p.follows.lock().len(), 1);
        assert!(p.pending_starts.lock().contains_key(&("d1".into(), 2)));

        // 2. Same identity (device, relay, secret) with updated host/name preserves rules,
        // push_start_gen, follows, and pending_starts.
        let renamed = Device {
            host: "workstation".into(),
            name: "Work iPhone".into(),
            ..d1.clone()
        };
        p.register(renamed.clone()).unwrap();
        assert_eq!(p.devices.lock()[0].host, "workstation");
        assert_eq!(p.devices.lock()[0].name, "Work iPhone");
        assert_eq!(p.devices.lock()[0].rules, custom_rules);
        assert_eq!(p.devices.lock()[0].push_start_gen, gen_after_rules);
        assert_eq!(p.follows.lock().len(), 1);
        assert!(p.pending_starts.lock().contains_key(&("d1".into(), 2)));

        // 3. Store::{registered, forget_follow, forget_registration} match by same_identity even if rules differ on snapshot.
        let store = p.store();
        assert!(store.registered(&d1));
        assert!(store.forget_follow(&d1, "aa11", 1).unwrap());
        assert!(p.follows.lock().is_empty());

        // 4. Changed secret resets rules, resets push_start_gen, drops follows, clears pending_starts.
        p.follow("d1", 1, "bb22".into(), Some(perm_state)).unwrap();
        let rotated = Device {
            secret: "b".repeat(32),
            ..renamed
        };
        p.register(rotated.clone()).unwrap();
        assert_eq!(p.devices.lock()[0].rules, thurm_proto::PushRules::default());
        assert_eq!(p.devices.lock()[0].push_start_gen, 0);
        assert!(p.follows.lock().is_empty());
        assert!(p.pending_starts.lock().is_empty());

        // Stale identity from d1 does not match rotated registration.
        assert!(!store.registered(&d1));
        assert!(!store.forget_registration(&d1).unwrap());
        assert!(store.registered(&rotated));
        assert!(store.forget_registration(&rotated).unwrap());
        assert!(p.devices.lock().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notify_filters_by_rules_before_fresh_and_notified() {
        let dir = std::env::temp_dir().join(format!("thurm-push-filter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (relay, rx) = start_capturing_http_server();
        let p = Pusher::new(&dir, true);

        for id in ["d-muted", "d-filtered", "d-all"] {
            p.register(Device {
                device: id.into(),
                relay: relay.clone(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: id.into(),
                ..Default::default()
            })
            .unwrap();
        }
        p.set_rules(
            "d-muted",
            thurm_proto::PushRules {
                enabled: false,
                ..Default::default()
            },
        )
        .unwrap();
        p.set_rules(
            "d-filtered",
            thurm_proto::PushRules {
                enabled: true,
                permission: false,
                needs_input: true,
                done: false,
                error: true,
                push_to_start: false,
            },
        )
        .unwrap();

        // Notice with Done muted on d-muted and d-filtered -> only d-all gets /v1/push.
        p.notify(
            Notice {
                pane: 1,
                title: "Claude".into(),
                permission: None,
                kind: Some(NoticeKind::Done),
                escalated: false,
            },
            &[],
        );
        let req = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(req.path, "/v1/push");
        let parsed: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(parsed["device"], "d-all");
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
        assert_eq!(p.notified.lock().get(&1).unwrap().1, vec!["d-all"]);

        // Read only sends /v1/read to d-all (never d-muted or d-filtered).
        p.read(1, &[]);
        let read_req = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(read_req.path, "/v1/read");
        let parsed_read: serde_json::Value = serde_json::from_str(&read_req.body).unwrap();
        assert_eq!(parsed_read["device"], "d-all");
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());

        // Now mute d-all for NeedsInput too, send NeedsInput on pane 2 when ONLY d-all is offline ->
        // all offline devices mute it, so fresh() must NOT be consumed and seq must NOT advance.
        let seq_before = p.next_seq.load(Ordering::Relaxed);
        p.set_rules(
            "d-all",
            thurm_proto::PushRules {
                enabled: true,
                permission: true,
                needs_input: false,
                done: false,
                error: true,
                push_to_start: false,
            },
        )
        .unwrap();
        p.set_rules(
            "d-filtered",
            thurm_proto::PushRules {
                enabled: true,
                permission: false,
                needs_input: false,
                done: false,
                error: true,
                push_to_start: false,
            },
        )
        .unwrap();
        p.notify(
            Notice {
                pane: 2,
                title: "Claude".into(),
                permission: None,
                kind: Some(NoticeKind::NeedsInput),
                escalated: false,
            },
            &[],
        );
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
        assert_eq!(p.next_seq.load(Ordering::Relaxed), seq_before);
        assert!(!p.notified.lock().contains_key(&2));

        // Immediately sending an unmuted Error notice on pane 2 succeeds (fresh() wasn't polluted!).
        p.notify(
            Notice {
                pane: 2,
                title: "Claude".into(),
                permission: None,
                kind: Some(NoticeKind::Error),
                escalated: false,
            },
            &[],
        );
        let mut got_devices = Vec::new();
        for _ in 0..2 {
            let r = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(r.path, "/v1/push");
            let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
            got_devices.push(v["device"].as_str().unwrap().to_owned());
        }
        got_devices.sort();
        assert_eq!(got_devices, vec!["d-all", "d-filtered"]);

        // OSC 7501 permission notice with permission: None is gated by rules.permission.
        p.read(2, &[]);
        for _ in 0..2 {
            let r = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(r.path, "/v1/read");
        }
        p.notify(
            Notice {
                pane: 3,
                title: "terraform".into(),
                permission: None,
                kind: Some(NoticeKind::Permission),
                escalated: false,
            },
            &[],
        );
        let perm_req = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let perm_val: serde_json::Value = serde_json::from_str(&perm_req.body).unwrap();
        assert_eq!(perm_val["device"], "d-all");
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());

        p.settle();
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn push_to_start_lifecycle_dedup_cap_and_multi_pane() {
        let dir = std::env::temp_dir().join(format!("thurm-push-start-life-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (relay, rx) = start_capturing_http_server();
        let p = Pusher::new(&dir, true);

        p.register(Device {
            device: "d1".into(),
            relay: relay.clone(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        p.set_rules(
            "d1",
            thurm_proto::PushRules {
                push_to_start: true,
                ..Default::default()
            },
        )
        .unwrap();

        let state = |status: &str, since: u64, permission: Option<u64>| ActivityState {
            agent: "Claude Code".into(),
            status: status.into(),
            title: "Task".into(),
            since,
            permission,
            ..Default::default()
        };

        // Non-start statuses do not trigger start.
        for s in ["done", "idle", "error"] {
            p.agent_changed(1, Some(state(s, 1_000, None)), &[]);
        }
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());

        // Open device suppresses start.
        p.agent_changed(1, Some(state("working", 1_000, None)), &["d1".into()]);
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());

        // Closed device with old `since` still triggers start once, then deduplicates across
        // working -> permission -> done -> working.
        p.agent_changed(1, Some(state("working", 100, None)), &[]);
        let r1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(r1.path, "/v1/activity");
        let v1: serde_json::Value = serde_json::from_str(&r1.body).unwrap();
        assert_eq!(v1["event"], "start");
        assert_eq!(v1["pane"], 1);
        assert_eq!(v1["state"]["since"], 100);
        assert!(v1.get("token").is_none());

        p.agent_changed(1, Some(state("permission", 105, Some(7))), &[]);
        p.agent_changed(1, Some(state("done", 110, None)), &[]);
        p.agent_changed(1, Some(state("working", 120, None)), &[]);
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());

        // state == None clears pending_starts so a fresh agent on pane 1 can start again.
        p.agent_changed(1, None, &[]);
        assert!(!p.pending_starts.lock().contains_key(&("d1".into(), 1)));

        // Fill 4 slots across panes 10, 11, 12, 13; pane 14 is blocked by MAX_DEVICE_ACTIVITIES=4.
        p.follow("d1", 10, "aa10".into(), Some(state("working", 200, None)))
            .unwrap();
        let follow_req = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&follow_req.body).unwrap()["event"],
            "update"
        );
        // Simultaneous multi-pane Push-to-Start (panes 11, 12, 13) must not evict one another!
        p.agent_changed(11, Some(state("working", 201, None)), &[]);
        p.agent_changed(12, Some(state("needs_input", 202, None)), &[]);
        p.agent_changed(13, Some(state("permission", 203, Some(1))), &[]);
        p.agent_changed(14, Some(state("working", 204, None)), &[]);

        let mut started_panes = Vec::new();
        for _ in 0..3 {
            let r = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
            assert_eq!(v["event"], "start");
            started_panes.push(v["pane"].as_u64().unwrap());
        }
        started_panes.sort();
        assert_eq!(started_panes, vec![11, 12, 13]);
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());

        // Unfollow pane 10 frees one slot -> pane 14 can now Push-to-Start.
        p.unfollow("d1", 10).unwrap();
        p.agent_changed(14, Some(state("working", 205, None)), &[]);
        let r14 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let v14: serde_json::Value = serde_json::from_str(&r14.body).unwrap();
        assert_eq!(v14["event"], "start");
        assert_eq!(v14["pane"], 14);

        // Expired pending_start is pruned and frees a slot too.
        p.pending_starts
            .lock()
            .get_mut(&("d1".into(), 11))
            .unwrap()
            .started_at = std::time::Instant::now() - PENDING_START_TTL - Duration::from_secs(1);
        p.agent_changed(15, Some(state("working", 206, None)), &[]);
        let r15 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let v15: serde_json::Value = serde_json::from_str(&r15.body).unwrap();
        assert_eq!(v15["event"], "start");
        assert_eq!(v15["pane"], 15);

        // queue_activity_with_active: non-start Follow supersedes a still-queued start on same pane,
        // while concurrent start jobs for different panes do not evict one another.
        {
            use std::io::Write;
            let hold_dir = std::env::temp_dir().join(format!(
                "thurm-push-start-queue-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&hold_dir);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let hold_relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let (accepted_tx, accepted_rx) = crossbeam_channel::bounded::<()>(1);
            let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
            std::thread::spawn(move || {
                if let Ok((mut s, _)) = listener.accept() {
                    let _ = accepted_tx.send(());
                    let _ = release_rx.recv();
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                }
            });

            let qp = Pusher::new(&hold_dir, true);
            let qdev = Device {
                device: "qd1".into(),
                relay: hold_relay.clone(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: "iPhone".into(),
                ..Default::default()
            };
            qp.register(qdev.clone()).unwrap();
            // Pin the worker inside post() so subsequent queued activities remain in st.activities.
            qp.notify(
                Notice {
                    pane: 99,
                    title: "Hold".into(),
                    permission: None,
                    kind: None,
                    escalated: false,
                },
                &[],
            );
            accepted_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            qp.queue_activity_with_active(
                ActivityJob {
                    device: qdev.clone(),
                    token: String::new(),
                    pane: 20,
                    generation: 1,
                    push_start_gen: qdev.push_start_gen,
                    state: state("working", 300, None),
                    end: false,
                    start: true,
                },
                None,
            );
            qp.queue_activity_with_active(
                ActivityJob {
                    device: qdev.clone(),
                    token: String::new(),
                    pane: 21,
                    generation: 2,
                    push_start_gen: qdev.push_start_gen,
                    state: state("working", 301, None),
                    end: false,
                    start: true,
                },
                None,
            );
            let q = qp.ensure_worker(&hold_relay).0.unwrap();
            assert_eq!(q.inner.lock().activities.len(), 2);

            qp.queue_activity_with_active(
                ActivityJob {
                    device: qdev.clone(),
                    token: "ff20".into(),
                    pane: 20,
                    generation: 3,
                    push_start_gen: qdev.push_start_gen,
                    state: state("working", 302, None),
                    end: false,
                    start: false,
                },
                None,
            );
            {
                let st = q.inner.lock();
                assert_eq!(st.activities.len(), 2);
                assert!(st.activities.iter().any(|j| j.pane == 21 && j.start));
                assert!(
                    st.activities
                        .iter()
                        .any(|j| j.pane == 20 && !j.start && j.token == "ff20")
                );
            }
            let _ = release_tx.send(());
            qp.set_enabled(false);
            drop(qp);
            let _ = std::fs::remove_dir_all(&hold_dir);
        }
        p.settle();
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn push_to_start_handles_activity_gone_other_and_device_gone() {
        let dir = std::env::temp_dir().join(format!("thurm-push-start-errs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);

        let dev = Device {
            device: "d1".into(),
            relay: "https://relay.example.com".into(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        };
        p.register(dev.clone()).unwrap();
        p.set_rules(
            "d1",
            thurm_proto::PushRules {
                push_to_start: true,
                ..Default::default()
            },
        )
        .unwrap();
        p.follow(
            "d1",
            1,
            "aa11".into(),
            Some(ActivityState {
                agent: "Claude Code".into(),
                status: "permission".into(),
                title: "Task".into(),
                since: 1_700_000_000,
                permission: Some(1),
                ..Default::default()
            }),
        )
        .unwrap();

        let store = p.store();
        p.pending_starts.lock().insert(
            ("d1".into(), 2),
            PendingStart {
                started_at: std::time::Instant::now(),
                generation: 10,
            },
        );

        // PostError::Other clears matching generation only.
        let gen1 = p.devices.lock()[0].push_start_gen;
        store.check_start(&dev, 2, 9, gen1, Err(PostError::Other("503".into())));
        assert!(p.pending_starts.lock().contains_key(&("d1".into(), 2)));
        store.check_start(&dev, 2, 10, gen1, Err(PostError::Other("503".into())));
        assert!(!p.pending_starts.lock().contains_key(&("d1".into(), 2)));

        // Stale push_start_gen check_start ignores ActivityGone without disabling push_to_start.
        p.pending_starts.lock().insert(
            ("d1".into(), 2),
            PendingStart {
                started_at: std::time::Instant::now(),
                generation: 11,
            },
        );
        store.check_start(&dev, 2, 11, 0, Err(PostError::ActivityGone));
        assert!(p.devices.lock()[0].rules.push_to_start);
        assert!(!p.pending_starts.lock().contains_key(&("d1".into(), 2)));

        // PostError::ActivityGone with matching push_start_gen disables push_to_start on disk
        // while keeping device and follows.
        p.pending_starts.lock().insert(
            ("d1".into(), 2),
            PendingStart {
                started_at: std::time::Instant::now(),
                generation: 12,
            },
        );
        store.check_start(&dev, 2, 12, gen1, Err(PostError::ActivityGone));
        assert!(!p.devices.lock()[0].rules.push_to_start);
        assert!(p.pending_starts.lock().is_empty());
        assert_eq!(p.devices.lock().len(), 1);
        assert_eq!(p.follows.lock().len(), 1);
        // Re-loaded from disk still has push_to_start = false.
        assert!(!Pusher::new(&dir, true).devices.lock()[0].rules.push_to_start);

        // Stale identity check_start ignores ActivityGone if secret changed.
        p.set_rules(
            "d1",
            thurm_proto::PushRules {
                push_to_start: true,
                ..Default::default()
            },
        )
        .unwrap();
        let gen2 = p.devices.lock()[0].push_start_gen;
        let stale = Device {
            secret: "x".repeat(32),
            ..dev.clone()
        };
        store.check_start(&stale, 2, 13, gen2, Err(PostError::ActivityGone));
        assert!(p.devices.lock()[0].rules.push_to_start);

        // PostError::Gone forgets device, follows, and pending_starts.
        p.pending_starts.lock().insert(
            ("d1".into(), 3),
            PendingStart {
                started_at: std::time::Instant::now(),
                generation: 14,
            },
        );
        store.check_start(&dev, 3, 14, gen2, Err(PostError::Gone));
        assert!(p.devices.lock().is_empty());
        assert!(p.follows.lock().is_empty());
        assert!(p.pending_starts.lock().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct HeldHttpRequest {
        body: String,
        respond: crossbeam_channel::Sender<String>,
    }

    fn start_controllable_http_server() -> (String, crossbeam_channel::Receiver<HeldHttpRequest>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (tx, rx) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) <= 2 {
                        break;
                    }
                    if let Some(v) = line.strip_prefix("Content-Length:") {
                        len = v.trim().parse().unwrap_or(0);
                    } else if let Some(v) = line.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut buf = vec![0u8; len];
                let _ = reader.read_exact(&mut buf);
                let body = String::from_utf8_lossy(&buf).into_owned();
                let (resp_tx, resp_rx) = crossbeam_channel::bounded::<String>(1);
                if tx
                    .send(HeldHttpRequest {
                        body,
                        respond: resp_tx,
                    })
                    .is_err()
                {
                    return;
                }
                let resp = resp_rx
                    .recv()
                    .unwrap_or_else(|_| "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into());
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (url, rx)
    }

    #[test]
    fn follow_with_permission_prompt_cancels_queued_and_drained_start_jobs() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-push-follow-cancel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let (relay, rx) = start_controllable_http_server();
        let p = Pusher::new(&dir, true);

        p.register(Device {
            device: "d1".into(),
            relay: relay.clone(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        p.set_rules(
            "d1",
            thurm_proto::PushRules {
                push_to_start: true,
                ..Default::default()
            },
        )
        .unwrap();

        let state = |status: &str, since: u64, permission: Option<u64>| ActivityState {
            agent: "Claude Code".into(),
            status: status.into(),
            title: "Task".into(),
            since,
            permission,
            ..Default::default()
        };

        // Pin worker inside post() for pane 1.
        p.agent_changed(1, Some(state("working", 100, None)), &[]);
        let h1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&h1.body).unwrap()["pane"],
            1
        );

        // Queue start jobs for panes 2, 3, and 4 while pane 1 is pinned.
        p.agent_changed(2, Some(state("working", 101, None)), &[]);
        p.agent_changed(3, Some(state("working", 102, None)), &[]);
        p.agent_changed(4, Some(state("working", 103, None)), &[]);
        assert_eq!(p.queued_activities_len(&relay), 3);

        // FollowAgent with active permission prompt (`post == false`) cancels queued start for pane 2.
        p.follow("d1", 2, "aa22".into(), Some(state("permission", 104, Some(7))))
            .unwrap();
        assert_eq!(p.queued_activities_len(&relay), 2);

        // Release pane 1 -> worker drains [start(3), start(4)] into its local Vec and pins on pane 3.
        h1.respond
            .send("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into())
            .unwrap();
        let h3 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&h3.body).unwrap()["pane"],
            3
        );
        assert_eq!(p.queued_activities_len(&relay), 0);

        // FollowAgent with active permission prompt (`post == false`) while start(4) is ALREADY
        // drained in the worker's local Vec must still suppress posting start for pane 4.
        p.follow("d1", 4, "aa44".into(), Some(state("permission", 105, Some(8))))
            .unwrap();

        h3.respond
            .send("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into())
            .unwrap();
        p.settle();
        assert!(
            rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "neither queued pane 2 nor drained pane 4 may post event:start after FollowAgent"
        );

        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_pane_and_unfollow_cancel_queued_and_drained_start_jobs() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-push-close-unfollow-cancel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let (relay, rx) = start_controllable_http_server();
        let p = Pusher::new(&dir, true);

        p.register(Device {
            device: "d1".into(),
            relay: relay.clone(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        p.set_rules(
            "d1",
            thurm_proto::PushRules {
                push_to_start: true,
                ..Default::default()
            },
        )
        .unwrap();

        let working = |since: u64| ActivityState {
            agent: "Claude Code".into(),
            status: "working".into(),
            title: "Task".into(),
            since,
            permission: None,
            ..Default::default()
        };

        // Pin worker inside post() for pane 1.
        p.agent_changed(1, Some(working(100)), &[]);
        let h1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&h1.body).unwrap()["pane"],
            1
        );

        // Queued ClosePane (`agent_changed(None)`) and queued `unfollow` purge `st.activities`.
        p.agent_changed(2, Some(working(101)), &[]);
        assert_eq!(p.queued_activities_len(&relay), 1);
        p.agent_changed(2, None, &[]);
        assert_eq!(p.queued_activities_len(&relay), 0);

        p.agent_changed(5, Some(working(102)), &[]);
        assert_eq!(p.queued_activities_len(&relay), 1);
        p.unfollow("d1", 5).unwrap();
        assert_eq!(p.queued_activities_len(&relay), 0);

        // Queue panes 3, 4, 6; release pane 1 so worker drains [3, 4, 6] and pins on pane 3.
        p.agent_changed(3, Some(working(103)), &[]);
        p.agent_changed(4, Some(working(104)), &[]);
        p.agent_changed(6, Some(working(105)), &[]);
        h1.respond
            .send("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into())
            .unwrap();

        let h3 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&h3.body).unwrap()["pane"],
            3
        );
        assert_eq!(p.queued_activities_len(&relay), 0);

        // Cancel already-drained panes 4 (ClosePane) and 6 (unfollow) while pane 3 is pinned.
        p.agent_changed(4, None, &[]);
        p.unfollow("d1", 6).unwrap();

        h3.respond
            .send("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into())
            .unwrap();
        p.settle();
        assert!(
            rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "closed/unfollowed panes 2, 4, 5, 6 must not post event:start"
        );

        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_set_push_rules_protects_against_stale_activity_gone() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-push-rules-gen-race-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let (relay, rx) = start_controllable_http_server();
        let p = Pusher::new(&dir, true);

        p.register(Device {
            device: "d1".into(),
            relay: relay.clone(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
        p.set_rules(
            "d1",
            thurm_proto::PushRules {
                push_to_start: true,
                ..Default::default()
            },
        )
        .unwrap();

        let working = |since: u64| ActivityState {
            agent: "Claude Code".into(),
            status: "working".into(),
            title: "Task".into(),
            since,
            permission: None,
            ..Default::default()
        };

        // Start pane 1 and pin the worker inside post() before the relay responds.
        p.agent_changed(1, Some(working(100)), &[]);
        let h1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let v1: serde_json::Value = serde_json::from_str(&h1.body).unwrap();
        assert_eq!(v1["event"], "start");
        assert_eq!(v1["pane"], 1);

        // Concurrent SetPushRules(push_to_start: false -> true) while pane 1's start is in flight.
        p.set_rules(
            "d1",
            thurm_proto::PushRules {
                push_to_start: false,
                ..Default::default()
            },
        )
        .unwrap();
        p.set_rules(
            "d1",
            thurm_proto::PushRules {
                push_to_start: true,
                ..Default::default()
            },
        )
        .unwrap();

        // In-flight pane 1 post fails with 410 Gone + X-Thurm-Activity: unknown.
        h1.respond
            .send(
                "HTTP/1.1 410 Gone\r\nX-Thurm-Activity: unknown\r\nContent-Length: 0\r\n\r\n"
                    .into(),
            )
            .unwrap();
        p.settle();

        // Stale ActivityGone must NOT clobber the newly enabled push_to_start: true.
        assert!(p.devices.lock()[0].rules.push_to_start);
        assert!(Pusher::new(&dir, true).devices.lock()[0].rules.push_to_start);

        // Subsequent agent_changed on pane 2 still triggers event: "start".
        p.agent_changed(2, Some(working(200)), &[]);
        let h2 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        h2.respond
            .send("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into())
            .unwrap();
        let v2: serde_json::Value = serde_json::from_str(&h2.body).unwrap();
        assert_eq!(v2["event"], "start");
        assert_eq!(v2["pane"], 2);
        p.settle();

        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_agent_initiates_tls_handshake_with_configured_provider() {
        use std::io::{ErrorKind, Read as _};
        use std::time::Instant;

        let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        ln.set_nonblocking(true).unwrap();
        let addr = ln.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut conn = loop {
                match ln.accept() {
                    Ok((conn, _)) => break conn,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "timed out waiting for client TLS connection"
                        );
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("accept failed: {e}"),
                }
            };
            conn.set_nonblocking(false).unwrap();
            let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
            let mut header = [0u8; 2];
            let n = conn.read(&mut header).unwrap_or(0);
            (n, header)
        });

        let agent = http_agent();
        let err = agent.get(&format!("https://{addr}/")).call().unwrap_err();
        assert!(
            !matches!(err, ureq::Error::Tls(_)),
            "expected EOF/IO after ClientHello, not TLS config error: {err}"
        );

        let (n, header) = server.join().unwrap();
        assert_eq!(n, 2, "client should have sent a TLS ClientHello");
        // TLS record type 0x16 (Handshake), legacy record version 0x03 (TLS 1.x).
        assert_eq!(header, [0x16, 0x03]);
    }

    #[test]
    fn activity_state_populates_git_progress_detail_and_turn_enrichment() {
        use thurm_proto::{
            AgentState, AgentStatus, BlockedKind, GitInfo, PaneInfo, ProgramRecord, ProgramState,
            Progress, ProgressState,
        };

        let mut info = PaneInfo {
            id: 4,
            title: "✳ Fix auth".into(),
            git: Some(GitInfo {
                root: "/tmp/repo".into(),
                branch: "feat/live-activity".into(),
                added: 142,
                removed: 38,
            }),
            progress: Some(Progress {
                state: ProgressState::Normal,
                percent: Some(65),
            }),
            agent: Some(AgentState {
                updated_at_ms: None,
                status_since_ms: Some(1_800_000_000_000),
                name: "Claude Code".into(),
                kind: "claude".into(),
                status: AgentStatus::Working,
                session_id: None,
                message: Some("Claude is running cargo test".into()),
                turn_ms: None,
                turns: 3,
                hooked: true,
                topic: Some("Polish Live Activity".into()),
                permission: None,
            }),
            ..Default::default()
        };

        let working = activity_state(&info).unwrap();
        assert_eq!(working.status, "working");
        assert_eq!(working.branch.as_deref(), Some("feat/live-activity"));
        assert_eq!(working.added, Some(142));
        assert_eq!(working.removed, Some(38));
        assert_eq!(working.progress, Some(65));
        assert_eq!(working.progress_state.as_deref(), Some("normal"));
        assert_eq!(working.turns, Some(3));
        assert_eq!(working.turn_seconds, None);
        assert_eq!(working.detail.as_deref(), Some("Running cargo test"));
        assert_eq!(working.blocked_kind, None);

        // Coalescing: minor progress tick & diff count churn stay same_as; crossing a 25% bucket does not.
        let mut minor = working.clone();
        minor.progress = Some(70);
        minor.added = Some(150);
        assert!(working.same_as(&minor));
        let mut milestone = working.clone();
        milestone.progress = Some(75);
        assert!(!working.same_as(&milestone));

        // Done status carries turn_seconds and drops active progress.
        info.agent.as_mut().unwrap().status = AgentStatus::Done;
        info.agent.as_mut().unwrap().turn_ms = Some(92_400);
        let done = activity_state(&info).unwrap();
        assert_eq!(done.status, "done");
        assert_eq!(done.turn_seconds, Some(92));
        assert_eq!(done.progress, None);
        assert_eq!(done.progress_state, None);

        // NeedsInput carries OSC 7501 blocked_kind.
        info.agent.as_mut().unwrap().status = AgentStatus::NeedsInput;
        info.programs = vec![ProgramRecord {
            id: "q".into(),
            state: ProgramState::Blocked,
            kind: Some(BlockedKind::Question),
            progress: None,
            app: Some("claude".into()),
            title: None,
            message: Some("Which database?".into()),
            seen: false,
        }];
        let waiting = activity_state(&info).unwrap();
        assert_eq!(waiting.status, "needs_input");
        assert_eq!(waiting.blocked_kind.as_deref(), Some("question"));

        // Permission status never forwards agent.message as detail over the relay.
        info.agent.as_mut().unwrap().permission = Some(42);
        info.agent.as_mut().unwrap().message = Some("Bash: rm -rf /tmp/secret".into());
        let perm = activity_state(&info).unwrap();
        assert_eq!(perm.status, "permission");
        assert_eq!(perm.permission, Some(42));
        assert_eq!(perm.detail, None);
    }

    #[test]
    fn activity_post_falls_back_to_minimal_payload_on_400_and_remembers_strict_relay() {
        use std::io::{Read as _, Write as _};

        let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = ln.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<String>();

        let server = std::thread::spawn(move || {
            for attempt in 0..3 {
                let (mut conn, _) = ln.accept().unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let n = conn.read(&mut buf).unwrap();
                    if n == 0 {
                        break String::new();
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&raw[..pos]);
                        let content_len = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        let body_start = pos + 4;
                        if raw.len() >= body_start + content_len {
                            break String::from_utf8_lossy(
                                &raw[body_start..body_start + content_len],
                            )
                            .to_string();
                        }
                    }
                };
                tx.send(body).unwrap();
                let resp = if attempt == 0 {
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 11\r\nConnection: close\r\n\r\nbad request"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = conn.write_all(resp.as_bytes());
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "thurm-push-400-fallback-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let p = Pusher::new(&dir, true);
        let dev = Device {
            device: "d1".into(),
            relay: format!("http://{addr}"),
            secret: "s".repeat(32),
            host: "mac".into(),
            name: "iPhone".into(),
            ..Default::default()
        };
        p.register(dev).unwrap();
        let enriched = ActivityState {
            agent: "Claude Code".into(),
            status: "working".into(),
            title: "Build".into(),
            since: 1_800_000_000,
            permission: None,
            branch: Some("main".into()),
            added: Some(12),
            removed: Some(3),
            progress: Some(50),
            progress_state: Some("normal".into()),
            ..Default::default()
        };
        p.follow("d1", 1, "aa11".into(), Some(enriched.clone()))
            .unwrap();

        let first: serde_json::Value =
            serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        let second: serde_json::Value =
            serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();

        // Subsequent enriched update skips the 400 probe and posts minimal() directly.
        let mut next = enriched;
        next.status = "done".into();
        next.turn_seconds = Some(42);
        p.agent_changed(1, Some(next), &[]);

        let third: serde_json::Value =
            serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        server.join().unwrap();

        assert_eq!(first["state"]["branch"], "main");
        assert_eq!(first["state"]["added"], 12);
        assert!(second["state"].get("branch").is_none());
        assert!(second["state"].get("added").is_none());
        assert_eq!(second["state"]["agent"], "Claude Code");
        assert_eq!(second["state"]["status"], "working");
        assert!(third["state"].get("branch").is_none());
        assert!(third["state"].get("turn_seconds").is_none());
        assert_eq!(third["state"]["status"], "done");

        p.settle();
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escalated_omits_false_on_wire_and_triggers_strict_relay_enrichment() {
        let dev = Device {
            device: "d1".into(),
            relay: "https://relay.example.com".into(),
            secret: "s".repeat(32),
            host: "mac".into(),
            name: "iPhone".into(),
            ..Default::default()
        };
        let normal = Notice {
            pane: 1,
            title: "Claude Code".into(),
            permission: Some(7),
            kind: Some(NoticeKind::Permission),
            escalated: false,
        };
        let normal_json: serde_json::Value =
            serde_json::from_str(&body(&dev, &normal, 1)).unwrap();
        assert!(
            normal_json.get("escalated").is_none(),
            "non-escalated push body must omit `escalated` for older strict relays: {normal_json}"
        );

        let escalated = Notice {
            escalated: true,
            ..normal
        };
        let escalated_json: serde_json::Value =
            serde_json::from_str(&body(&dev, &escalated, 2)).unwrap();
        assert_eq!(escalated_json["escalated"], true);

        let mut act = ActivityState {
            agent: "Claude Code".into(),
            status: "permission".into(),
            title: "Build".into(),
            since: 1_800_000_000,
            permission: Some(7),
            ..Default::default()
        };
        assert!(!act.has_enrichment());
        let act_plain: serde_json::Value = serde_json::to_value(&act).unwrap();
        assert!(act_plain.get("escalated").is_none());

        let mut act_esc = act.clone();
        act_esc.escalated = true;
        assert!(act_esc.has_enrichment());
        assert!(!act.same_as(&act_esc));
        let act_esc_val: serde_json::Value = serde_json::to_value(&act_esc).unwrap();
        assert_eq!(act_esc_val["escalated"], true);

        let min = act_esc.minimal();
        assert!(!min.escalated);
        assert!(!min.has_enrichment());
        act.escalated = false;
        assert!(act.same_as(&min));
    }

    #[test]
    fn push_post_falls_back_without_escalated_on_400_and_remembers_strict_relay() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            for attempt in 0..3 {
                let (mut conn, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let n = conn.read(&mut buf).unwrap();
                    if n == 0 {
                        break String::new();
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&raw[..pos]);
                        let content_len = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        let body_start = pos + 4;
                        if raw.len() >= body_start + content_len {
                            break String::from_utf8_lossy(
                                &raw[body_start..body_start + content_len],
                            )
                            .to_string();
                        }
                    }
                };
                tx.send(body).unwrap();
                let resp = if attempt == 0 {
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 11\r\nConnection: close\r\n\r\nbad request"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = conn.write_all(resp.as_bytes());
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "thurm-push-escalated-400-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let p = Pusher::new(&dir, true);
        let dev = Device {
            device: "d1".into(),
            relay: format!("http://{addr}"),
            secret: "s".repeat(32),
            host: "mac".into(),
            name: "iPhone".into(),
            ..Default::default()
        };
        p.register(dev).unwrap();

        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(11),
                kind: Some(NoticeKind::Permission),
                escalated: true,
            },
            &[],
        );

        let first: serde_json::Value =
            serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        let second: serde_json::Value =
            serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();

        // Subsequent escalated notice skips the 400 probe and omits `escalated` immediately.
        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(12),
                kind: Some(NoticeKind::Permission),
                escalated: true,
            },
            &[],
        );
        let third: serde_json::Value =
            serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        server.join().unwrap();

        assert_eq!(first["escalated"], true);
        assert_eq!(first["permission"], 11);
        assert!(second.get("escalated").is_none());
        assert_eq!(second["permission"], 11);
        assert!(third.get("escalated").is_none());
        assert_eq!(third["permission"], 12);

        p.settle();
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
