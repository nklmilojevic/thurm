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

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Sender, bounded};
use hmac::{Hmac, KeyInit, Mac};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use thurm_proto::PaneId;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Device {
    pub device: String,
    pub relay: String,
    pub secret: String,
    /// What the app calls this daemon.
    pub host: String,
    pub name: String,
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

/// What a Live Activity shows: no terminal content.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ActivityState {
    /// The agent's name ("Claude Code").
    pub agent: String,
    /// working, needs_input, permission, done, error or idle.
    pub status: String,
    pub title: String,
    /// When the status began (Unix seconds).
    pub since: u64,
    pub permission: Option<u64>,
}

impl ActivityState {
    /// Nothing worth an update: same status, agent and prompt. Title changes ride along with
    /// the next of those (agents animate their titles, and iOS budgets activity updates).
    fn same_as(&self, other: &ActivityState) -> bool {
        self.status == other.status
            && self.agent == other.agent
            && self.permission == other.permission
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

enum Job {
    /// A notice (and its sequence number) for these devices.
    Notice(Notice, u64, Vec<Device>),
    /// Reads or Live Activity updates are waiting in `Pusher::reads` or `Pusher::activities`.
    Waiting,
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
    state: ActivityState,
    end: bool,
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

#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub pane: PaneId,
    pub title: String,
    /// The permission prompt to answer, when that is what the agent wants.
    pub permission: Option<u64>,
    /// What kind of agent state triggered the notice (optional for older callers).
    pub kind: Option<NoticeKind>,
}

/// Maximum registered push devices kept by the daemon.
const MAX_DEVICES: usize = 64;
/// Maximum coalesced `(pane, device_id)` read notifications queued while the relay is busy.
const MAX_PENDING_READS: usize = 256;

/// Locks: `devices` before `follows`, never the other way round.
pub struct Pusher {
    /// `[push] relay` is set: off, nothing is registered or sent. The push thread checks it
    /// before each post, so what was queued before push went off is dropped.
    enabled: Arc<AtomicBool>,
    /// Explicitly configured `[push] relay` URL from config (trusted even if plain loopback HTTP).
    configured_relay: Mutex<String>,
    /// When each pane last sent a notice (see `notify`).
    last_notice: Mutex<std::collections::HashMap<PaneId, std::time::Instant>>,
    /// Each pane's last notice since it was last read, and the devices it sent notices to (see
    /// `read`).
    notified: Mutex<std::collections::HashMap<PaneId, (u64, Vec<String>)>>,
    /// The next notice's sequence number. Initialized from `max(persisted + 1, now_ms)` and
    /// persisted on each sent notice so backward clock steps never break `seq <= upTo` read-sync.
    next_seq: std::sync::atomic::AtomicU64,
    /// Monotonic generation assigned to each new [`Follow`].
    next_follow_gen: std::sync::atomic::AtomicU64,
    /// Shared with the push thread, which forgets a device the relay no longer knows.
    devices: Arc<Mutex<Vec<Device>>>,
    /// See `Store::unsaved_gone`.
    unsaved_gone: Arc<Mutex<Vec<Device>>>,
    follows: Arc<Mutex<Vec<Follow>>>,
    /// Live Activity updates not posted yet, the latest per activity. They wait here rather
    /// than in the bounded queue, so a busy relay delays them but never loses one (an end
    /// least of all).
    activities: Arc<Mutex<Vec<ActivityJob>>>,
    /// Reads not posted yet, waiting outside the bounded queue like `activities`: a dropped
    /// one would leave a notice on a lock screen for good.
    reads: Arc<Mutex<Vec<ReadJob>>>,
    /// See `Store::sending`.
    sending: Arc<Mutex<()>>,
    path: PathBuf,
    follows_path: PathBuf,
    seq_path: PathBuf,
    tx: Sender<Job>,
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

impl Pusher {
    /// Devices are kept in `state_dir/push-devices.json`. `enabled`: see [`Pusher::set_enabled`].
    pub fn new(state_dir: &Path, enabled: bool) -> Pusher {
        let path = state_dir.join("push-devices.json");
        let follows_path = state_dir.join("push-activities.json");
        let seq_path = state_dir.join("push-seq.json");
        let devices = std::fs::read(&path)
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
        let (tx, rx) = bounded::<Job>(64);
        let pusher = Pusher {
            enabled: Arc::new(AtomicBool::new(enabled)),
            configured_relay: Mutex::new(String::new()),
            last_notice: Mutex::new(std::collections::HashMap::new()),
            notified: Mutex::new(std::collections::HashMap::new()),
            next_seq: std::sync::atomic::AtomicU64::new(initial_seq),
            next_follow_gen: std::sync::atomic::AtomicU64::new(next_follow_gen),
            devices: Arc::new(Mutex::new(devices)),
            unsaved_gone: Arc::new(Mutex::new(Vec::new())),
            follows: Arc::new(Mutex::new(follows)),
            activities: Arc::new(Mutex::new(Vec::new())),
            reads: Arc::new(Mutex::new(Vec::new())),
            sending: Arc::new(Mutex::new(())),
            path,
            follows_path,
            seq_path,
            tx,
        };
        let activities = Arc::clone(&pusher.activities);
        let reads = Arc::clone(&pusher.reads);
        let on = Arc::clone(&pusher.enabled);
        let store = pusher.store();
        std::thread::Builder::new()
            .name("thurm-push".into())
            .spawn(move || {
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(10)))
                    .max_redirects(0)
                    // `post` reads the status and headers of an error itself.
                    .http_status_as_error(false)
                    .build()
                    .into();
                let on = || on.load(Ordering::Relaxed);
                let send = |path, what, devices: &[Device], body: &dyn Fn(&Device) -> String| {
                    for d in devices.iter().take_while(|_| on()) {
                        let _sending = store.sending.lock();
                        // Queued before it was revoked or registered again: not for it now.
                        if !store.registered(d) {
                            continue;
                        }
                        let r = post(&agent, d, path, &body(d));
                        store.check(d, what, r);
                    }
                };
                while let Ok(job) = rx.recv() {
                    let mut job = Some(job);
                    loop {
                        // Reads first taken, then every notice queued: a read exists only once its
                        // notice is queued, so each read taken goes out after its notice. One the
                        // other way round would leave a stale notice on the lock screen.
                        let pending = std::mem::take(&mut *reads.lock());
                        for j in job.take().into_iter().chain(rx.try_iter()) {
                            if let Job::Notice(notice, seq, devices) = &j {
                                send("/v1/push", "push", devices, &|d| body(d, notice, *seq));
                            }
                        }
                        for r in pending {
                            send("/v1/read", "read", &r.devices, &|d| {
                                read_body(d, r.pane, r.seq)
                            });
                        }
                        let waiting = std::mem::take(&mut *activities.lock());
                        for job in waiting.into_iter().take_while(|_| on()) {
                            let _sending = store.sending.lock();
                            if !store.registered(&job.device) {
                                continue;
                            }
                            let body = activity_body(
                                &job.device,
                                &job.token,
                                job.pane,
                                &job.state,
                                job.end,
                            );
                            let r = post(&agent, &job.device, "/v1/activity", &body);
                            store.check_activity(&job.device, &job.token, job.generation, r);
                        }
                        // Draining the queue may have taken the wake-up of what waits now.
                        if reads.lock().is_empty() && activities.lock().is_empty() {
                            break;
                        }
                    }
                }
            })
            .expect("push thread");
        pusher
    }

    /// `[push] relay` is set. While it is empty, push is off: registrations are refused and
    /// devices registered earlier get nothing.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Records the explicitly configured `[push] relay` URL so `http://` loopback relays are
    /// accepted when explicitly configured in `[push] relay`.
    pub fn set_configured_relay(&self, relay: &str) {
        *self.configured_relay.lock() = relay.trim().to_owned();
    }

    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn register(&self, device: Device) -> Result<(), String> {
        self.register_with_policy(device, cfg!(test))
    }

    pub fn register_with_policy(
        &self,
        device: Device,
        allow_local_http: bool,
    ) -> Result<(), String> {
        if !self.enabled() {
            return Err("push notifications are off on this host ([push] relay is empty)".into());
        }
        let configured = self.configured_relay.lock().clone();
        validate_relay_with(&device.relay, Some(&configured), allow_local_http)?;
        if device.device.is_empty() || device.secret.len() < 32 {
            return Err("push registration needs a device id and a secret".into());
        }
        let mut devices = self.devices.lock();
        // One registration per device id: registering it with another relay or secret replaces
        // it and drops its activities (their tokens went with the old relay identity). Phones are told apart by id only: two phones may share
        // a name (two "iPhone"s over the tailnet), and a name says nothing about which SSH key a
        // phone holds. A phone whose key was replaced is forgotten by `revoke_named`, which the
        // Mac sends after the key edit.
        if devices.contains(&device) {
            // The app registers on every connect: the same registration again changes nothing,
            // and its activities go on.
            return Ok(());
        }
        let replaced = devices.iter().any(|d| d.device == device.device);
        if !replaced && devices.len() >= MAX_DEVICES {
            return Err(format!(
                "too many push devices registered (max {MAX_DEVICES})"
            ));
        }
        let id = device.device.clone();
        let mut next: Vec<Device> = devices.iter().filter(|d| d.device != id).cloned().collect();
        next.push(device);
        // Saved before it takes effect: a failed write leaves the registrations as they were.
        self.store().save_devices(&next)?;
        *devices = next;
        if replaced {
            let mut follows = self.follows.lock();
            let before = follows.len();
            follows.retain(|f| f.device != id);
            if follows.len() != before {
                save_json(&self.follows_path, &*follows)?;
            }
        }
        Ok(())
    }

    pub fn unregister(&self, device: &str) -> Result<(), String> {
        self.store().forget(&[device.to_owned()])
    }

    fn store(&self) -> Store {
        Store {
            devices: Arc::clone(&self.devices),
            unsaved_gone: Arc::clone(&self.unsaved_gone),
            follows: Arc::clone(&self.follows),
            path: self.path.clone(),
            follows_path: self.follows_path.clone(),
            sending: Arc::clone(&self.sending),
        }
    }

    /// Waits for the post in flight, if any: after `unregister` or `revoke_named`, nothing more
    /// reaches the devices they forgot. A post takes at most the relay timeout (10 s).
    pub fn settle(&self) {
        drop(self.sending.lock());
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
    /// open, which hear it live). Dropped when the queue is full: a stuck relay must not hold up
    /// the daemon.
    pub fn notify(&self, notice: Notice, open: &[String]) {
        if !self.enabled() {
            return;
        }
        let devices: Vec<Device> = self
            .devices
            .lock()
            .iter()
            .filter(|d| !open.contains(&d.device))
            .cloned()
            .collect();
        if devices.is_empty() || !self.fresh(&notice) {
            return;
        }
        let pane = notice.pane;
        let ids: Vec<String> = devices.iter().map(|d| d.device.clone()).collect();
        // Held across sequence persistence, enqueueing, and recording so seqs stay strictly
        // monotonic on disk even if the process exits immediately after posting and a read can't
        // race between queueing and recording.
        let mut notified = self.notified.lock();
        let seq = self.next_seq.load(Ordering::Relaxed);
        if let Err(e) = save_json(&self.seq_path, &seq) {
            log::warn!("persist push sequence: {e}");
            self.last_notice.lock().remove(&pane);
            return;
        }
        self.next_seq
            .store(seq.saturating_add(1), Ordering::Relaxed);
        if self.tx.try_send(Job::Notice(notice, seq, devices)).is_err() {
            // Dropped: no device will see it, so no device has it to take down, and the next
            // notice may buzz at once.
            self.last_notice.lock().remove(&pane);
            return;
        }
        let (last, sent) = notified.entry(pane).or_default();
        *last = seq;
        for id in ids {
            if !sent.contains(&id) {
                sent.push(id);
            }
        }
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
        if !devices.is_empty() {
            self.queue_reads(pane, seq, devices);
            // A full queue means the thread is busy: it posts what waits after its current job.
            let _ = self.tx.try_send(Job::Waiting);
        }
    }

    /// Coalesces pending read notifications by `(pane, device_id)`, keeping the maximum `seq`
    /// and latest `Device` registration while bounding the queue at [`MAX_PENDING_READS`].
    fn queue_reads(&self, pane: PaneId, seq: u64, devices: Vec<Device>) {
        let mut reads = self.reads.lock();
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
            return Err("push notifications are off on this host ([push] relay is empty)".into());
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
        if post {
            let (shown, end) = shown_state(None, state.as_ref());
            self.queue_activity(ActivityJob {
                device: registered,
                token,
                pane,
                generation,
                state: shown,
                end,
            });
        }
        drop(follows);
        drop(devices);
        Ok(())
    }

    pub fn unfollow(&self, device: &str, pane: PaneId) -> Result<(), String> {
        let mut follows = self.follows.lock();
        let mut next_follows = follows.clone();
        next_follows.retain(|f| !(f.device == device && f.pane == pane));
        save_json(&self.follows_path, &next_follows)?;
        *follows = next_follows;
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
        if !follows.iter().any(|f| f.pane == pane) {
            return;
        }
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
            self.queue_activity(ActivityJob {
                device: device.clone(),
                token: f.token.clone(),
                pane,
                generation: f.generation,
                state: shown,
                end,
            });
            changed = true;
            f.last = state.clone();
            state.is_some()
        });
        if changed {
            let _ = save_json(&self.follows_path, &*follows);
        }
    }

    /// Hands `job` to the push thread, replacing an update of the same activity still waiting.
    fn queue_activity(&self, job: ActivityJob) {
        {
            let mut waiting = self.activities.lock();
            waiting.retain(|w| !(w.device.device == job.device.device && w.token == job.token));
            waiting.push(job);
        }
        // A full queue means the thread is busy: it posts what waits after its current job.
        let _ = self.tx.try_send(Job::Waiting);
    }

}

/// The registered devices and their activities, as saved.
struct Store {
    devices: Arc<Mutex<Vec<Device>>>,
    /// Devices revoked (gone from `devices`, so nothing is sent to them) whose removal from the
    /// file has not been written yet. The next successful write of `devices` drops them there
    /// too. Locked after `devices`.
    unsaved_gone: Arc<Mutex<Vec<Device>>>,
    follows: Arc<Mutex<Vec<Follow>>>,
    path: PathBuf,
    follows_path: PathBuf,
    /// Held by the push thread from checking a post's device to the post's end: waiting for it
    /// (`Pusher::settle`) means no post decided before a revocation is still on its way.
    sending: Arc<Mutex<()>>,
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
        *devices = next;
        let mut follows = self.follows.lock();
        follows.retain(|f| !gone.contains(&f.device));
        if let Err(e) = self.save_devices(&devices) {
            let mut unsaved = self.unsaved_gone.lock();
            unsaved.retain(|d| !gone.contains(&d.device));
            unsaved.extend(removed);
            return Err(e);
        }
        save_json(&self.follows_path, &*follows)
    }

    /// `device` is registered as it is (not revoked, not registered again since).
    fn registered(&self, device: &Device) -> bool {
        self.devices.lock().contains(device)
    }

    /// Forgets `device` and its activities if it is still registered as it is: a registration
    /// made since (another relay, a new secret) stays. Returns whether it was forgotten.
    fn forget_registration(&self, device: &Device) -> Result<bool, String> {
        let mut devices = self.devices.lock();
        if !devices.contains(device) {
            return Ok(false);
        }
        let next: Vec<Device> = devices.iter().filter(|d| *d != device).cloned().collect();
        self.save_devices(&next)?;
        *devices = next;
        let mut follows = self.follows.lock();
        follows.retain(|f| f.device != device.device);
        save_json(&self.follows_path, &*follows)?;
        Ok(true)
    }

    /// Forgets a single dead Live Activity follow without removing the device registration.
    /// Verifies both that `device` is still the current registration and that the follow's
    /// generation matches, so a stale response from an earlier registration or follow cannot
    /// prune a replacement follow reusing the same token.
    fn forget_follow(
        &self,
        device: &Device,
        token: &str,
        generation: u64,
    ) -> Result<bool, String> {
        let devices = self.devices.lock();
        if !devices.contains(device) {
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
            Err(PostError::ActivityGone) => {
                match self.forget_follow(device, token, generation) {
                    Ok(true) => log::info!(
                        "live activity to {}: activity token unknown for {}; pruned follow",
                        device.relay,
                        device.name
                    ),
                    Ok(false) => {}
                    Err(e) => log::warn!("prune live activity for {}: {e}", device.name),
                }
            }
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
                log::warn!("{what} to {} for {}: activity token unknown", device.relay, device.name);
            }
            Err(PostError::Other(e)) => {
                log::warn!("{what} to {} for {}: {e}", device.relay, device.name);
            }
        }
    }
}

enum PostError {
    /// The relay has no such device: a `404` or `410` with `X-Thurm-Device: unknown`. Any other
    /// `404`/`410` (a proxy, a route an older relay lacks) is not that.
    Gone,
    /// The relay explicitly rejected a single Live Activity token (`404` or `410` with
    /// `X-Thurm-Activity: unknown`): drop only that follow, keep the device. Any plain `404`/`410`
    /// without that header (e.g. from a proxy or an unverified relay) keeps both.
    ActivityGone,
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
fn shown_state(last: Option<&ActivityState>, state: Option<&ActivityState>) -> (ActivityState, bool) {
    match state {
        Some(s) => (s.clone(), false),
        None => {
            let mut s = last.cloned().unwrap_or(ActivityState {
                agent: String::new(),
                status: String::new(),
                title: String::new(),
                since: 0,
                permission: None,
            });
            s.status = "ended".into();
            s.since = now_secs();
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

/// A pane's agent as a Live Activity shows it, or None when the pane has no agent. It counts
/// from when the agent's status began, so an activity followed twenty minutes into a turn shows
/// twenty minutes; from now when that is not known.
pub fn activity_state(info: &thurm_proto::PaneInfo) -> Option<ActivityState> {
    use thurm_proto::AgentStatus;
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
    Some(ActivityState {
        agent: agent.name.clone(),
        status: status.to_owned(),
        title,
        since: agent
            .status_since_ms
            .map(|ms| ms / 1000)
            .unwrap_or_else(now_secs),
        permission: agent.permission,
    })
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
    serde_json::json!({
        "device": device.device,
        "host": device.host,
        "pane": notice.pane,
        "title": notice.title,
        "body": text,
        "permission": notice.permission,
        "seq": seq,
    })
    .to_string()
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

/// `hex(HMAC-SHA256(secret, "<timestamp>.<body>"))`, the `X-Thurm-Signature` header.
pub fn signature(secret: &str, timestamp: u64, body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any key length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn post(agent: &ureq::Agent, device: &Device, path: &str, body: &str) -> Result<(), PostError> {
    let ts = now_secs();
    let url = format!("{}{path}", device.relay.trim_end_matches('/'));
    agent
        .post(&url)
        .header("Content-Type", "application/json")
        .header("X-Thurm-Timestamp", ts.to_string())
        .header("X-Thurm-Signature", signature(&device.secret, ts, body))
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
                404 | 410 if unknown_device => Err(PostError::Gone),
                404 | 410 if path == "/v1/activity" && unknown_activity => {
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
        let held = std::thread::spawn({
            let relay = relay.try_clone().unwrap();
            move || relay.accept().map(|(s, _)| s)
        });
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay: format!("http://127.0.0.1:{}", relay.local_addr().unwrap().port()),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
        })
        .unwrap();
        let n = |pane| Notice {
            pane,
            title: "Claude Code".into(),
            permission: None,
            kind: None,
        };
        p.notify(n(1), &[]);
        let _stuck = held.join().unwrap();
        while p.tx.try_send(Job::Waiting).is_ok() {}

        p.notify(n(2), &[]);
        assert!(
            !p.notified.lock().contains_key(&2),
            "a dropped notice counted"
        );
        assert!(p.fresh(&n(2)), "a dropped notice silenced the next one");
        p.read(2, &[]);
        assert!(p.reads.lock().is_empty(), "a read for a notice nobody got");

        p.read(1, &[]);
        let reads = p.reads.lock();
        assert_eq!(reads.len(), 1, "the read was lost");
        assert_eq!(
            (reads[0].pane, reads[0].devices[0].device.as_str()),
            (1, "d1")
        );
        drop(reads);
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
        })
        .unwrap();
        let n = |pane| Notice {
            pane,
            title: "Claude Code".into(),
            permission: None,
            kind: None,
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
        };
        let b: serde_json::Value = serde_json::from_str(&body(
            &d,
            &Notice {
                pane: 3,
                title: "Claude Code".into(),
                permission: Some(9),
                kind: Some(NoticeKind::Permission),
            },
            42,
        ))
        .unwrap();
        assert_eq!(b["body"], "asks for permission");
        assert!(b.get("topic").is_none(), "relay notices must not carry session topics");
        assert!(b.get("kind").is_none(), "relay payload stays on agreed wire schema");
        assert!(b.get("thread_id").is_none(), "relay payload stays on agreed wire schema");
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
        let dir = std::env::temp_dir().join(format!("thurm-push-tailnet-coexist-{}", std::process::id()));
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
        })
        .unwrap();
        let asking = ActivityState {
            agent: "Claude Code".into(),
            status: "permission".into(),
            title: "private-task".into(),
            since: 1,
            permission: Some(11),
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
        let dir = std::env::temp_dir().join(format!("thurm-push-revoke-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);
        let device = |id: &str, name: &str| Device {
            device: id.into(),
            relay: "https://push.example.net".into(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: name.into(),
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
        };
        for (d, token) in [("d-ssh", "aa"), ("d-tailnet", "bb"), ("d-ipad", "cc")] {
            p.follow(d, 7, token.into(), Some(asking.clone())).unwrap();
        }
        let mut gone = p.revoke_named("iPhone").unwrap();
        gone.sort();
        assert_eq!(gone, ["d-ssh", "d-tailnet"]);
        let reloaded = Pusher::new(&dir, true);
        let ids: Vec<_> = reloaded.devices.lock().iter().map(|d| d.device.clone()).collect();
        assert_eq!(ids, ["d-ipad"]);
        let follows: Vec<_> = reloaded.follows.lock().iter().map(|f| f.device.clone()).collect();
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
        };
        p.register(device("d1", "iPhone")).unwrap();
        // The write can't happen: a directory where its temporary file goes (which fails as
        // root too, unlike a read-only directory).
        let tmp = dir.join("push-devices.json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        let failed = p.revoke_named("iPhone");
        assert!(failed.is_err(), "{failed:?}");
        assert!(p.devices.lock().is_empty(), "nothing more is sent to it");
        assert_eq!(Pusher::new(&dir, true).devices.lock().len(), 1, "still saved");
        std::fs::remove_dir(&tmp).unwrap();
        assert_eq!(p.revoke_named("iPhone").unwrap(), ["d1"]);
        assert!(Pusher::new(&dir, true).devices.lock().is_empty());

        // Another write saves an earlier failed revocation too.
        p.register(device("d2", "iPad")).unwrap();
        std::fs::create_dir(&tmp).unwrap();
        assert!(p.revoke_named("iPad").is_err());
        std::fs::remove_dir(&tmp).unwrap();
        p.register(device("d3", "Phone")).unwrap();
        let saved: Vec<_> =
            Pusher::new(&dir, true).devices.lock().iter().map(|d| d.device.clone()).collect();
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
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
        })
        .unwrap();
        let notice = |pane| Notice {
            pane,
            title: "Codex".into(),
            permission: None,
            kind: None,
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
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        let p = Pusher::new(&dir, true);
        p.register(Device {
            device: "d1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
        })
        .unwrap();
        let working = ActivityState {
            agent: "Codex".into(),
            status: "working".into(),
            title: "nix-config".into(),
            since: 1,
            permission: None,
        };
        let notice = |pane| Notice {
            pane,
            title: "Codex".into(),
            permission: None,
            kind: None,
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
            })
            .unwrap();
        }
        let working = ActivityState {
            agent: "Codex".into(),
            status: "working".into(),
            title: "nix-config".into(),
            since: 1,
            permission: None,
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
            },
            Device {
                device: "d2".into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(32),
                host: "laptop".into(),
                name: "Nikola's iPhone".into(),
            },
            Device {
                device: "d3".into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: "iPad".into(),
            },
            // Unrelated device whose device ID happens to match the revoked phone's name.
            Device {
                device: "Nikola's-iPhone".into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(32),
                host: "studio".into(),
                name: "Work Phone".into(),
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
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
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
        })
        .unwrap();
        for pane in 1..=2 {
            p.notify(
                Notice {
                    pane,
                    title: "Codex".into(),
                    permission: Some(1),
                    kind: Some(NoticeKind::Permission),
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
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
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
            let tag = if response.contains("410") { "410" } else { "hdr" };
            let dir = std::env::temp_dir().join(format!(
                "thurm-push-actgone-{tag}-{}",
                std::process::id()
            ));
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
            })
            .unwrap();
            let working = ActivityState {
                agent: "Codex".into(),
                status: "working".into(),
                title: "proj".into(),
                since: 1,
                permission: None,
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
            assert_eq!(p.devices.lock().len(), 1, "device must stay registered ({tag})");
            assert_eq!(p.follows.lock()[0].token, "bbbb", "other follow must stay ({tag})");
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
        })
        .unwrap();
        let working = ActivityState {
            agent: "Codex".into(),
            status: "working".into(),
            title: "proj".into(),
            since: 1,
            permission: None,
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
            let dir = std::env::temp_dir().join(format!(
                "thurm-push-stale-act-{tag}-{}",
                std::process::id()
            ));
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
            };
            p.register(dev1.clone()).unwrap();
            let working = ActivityState {
                agent: "Codex".into(),
                status: "working".into(),
                title: "proj".into(),
                since: 1,
                permission: None,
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
        })
        .unwrap();
        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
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
        };
        p.register(d.clone()).unwrap();
        let working = ActivityState {
            agent: "Codex".into(),
            status: "working".into(),
            title: "nix-config".into(),
            since: 1,
            permission: None,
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
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
        })
        .unwrap();
        let state = ActivityState {
            agent: "Claude Code".into(),
            status: "working".into(),
            title: "t".into(),
            since: 1,
            permission: None,
        };
        let tmp = dir.join("push-activities.json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(p.follow("d1", 1, "ab12".into(), Some(state)).is_err());
        assert!(p.follows.lock().is_empty());
        assert!(p.activities.lock().is_empty());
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
        })
        .unwrap();
        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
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
        })
        .unwrap();
        p.register(Device {
            device: "drop".into(),
            relay: unknown_410,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "Drop".into(),
        })
        .unwrap();

        p.notify(
            Notice {
                pane: 1,
                title: "Claude Code".into(),
                permission: Some(1),
                kind: Some(NoticeKind::Permission),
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
        let dir = std::env::temp_dir().join(format!("thurm-push-reads-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Pusher::new(&dir, true);
        let dev = |id: &str, host: &str| Device {
            device: id.into(),
            relay: "https://push.example.net".into(),
            secret: "s".repeat(32),
            host: host.into(),
            name: "iPhone".into(),
        };

        p.queue_reads(1, 10, vec![dev("d1", "h1")]);
        p.queue_reads(1, 5, vec![dev("d1", "h2")]);
        p.queue_reads(1, 20, vec![dev("d1", "h3")]);
        {
            let reads = p.reads.lock();
            assert_eq!(reads.len(), 1);
            assert_eq!(reads[0].seq, 20);
            assert_eq!(reads[0].devices[0].host, "h3");
        }

        p.reads.lock().clear();
        for i in 1..=(MAX_PENDING_READS as u64 + 10) {
            p.queue_reads(i, i, vec![dev("d1", "h1")]);
        }
        let reads = p.reads.lock();
        assert_eq!(reads.len(), MAX_PENDING_READS);
        assert_eq!(reads.first().unwrap().pane, 11);
        assert_eq!(reads.last().unwrap().pane, MAX_PENDING_READS as u64 + 10);
        let _ = std::fs::remove_dir_all(&dir);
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
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
