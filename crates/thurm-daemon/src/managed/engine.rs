#[cfg(not(test))]
use super::drivers::{self, MAX_EVENT};
use super::storage::Storage;
use crossbeam_channel::{Receiver, Sender, bounded};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    io::Read,
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
#[cfg(test)]
use tests::drivers;

mod changes;
mod checkout;
mod handoff;
#[cfg(test)]
mod lifecycle;
mod queue;
#[cfg(test)]
mod tests;

type Reply = Result<Value, String>;
const WINDOW: u64 = 15 * 60 * 1000;
const HISTORY: usize = 128 * 1024;
const MAX_THREADS: usize = 24;
const MAX_RECEIPTS: usize = 2048;
const MAX_RUNS: usize = 8;
const MAX_VIEWS: usize = 256;
const MAX_CONTROLS: usize = 64;
const MAX_PROMPT: usize = 32 * 1024;
const MAX_INPUT: usize = 4 * 1024 * 1024;
#[cfg(test)]
const MAX_EVENT: usize = 16 * 1024;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn id() -> Result<String, String> {
    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|_| "cannot allocate chat ID")?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v[key]
        .as_str()
        .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
        .ok_or_else(|| format!("missing or invalid {key}"))
}

fn answer(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .filter(|s| s.len() <= 4096 && !s.trim().is_empty() && !s.contains('\0'))
        .ok_or_else(|| "invalid answer".into())
}

fn uuid<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    let s = field(v, key)?;
    if s.len() != 36
        || !s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return Err(format!("invalid {key}"));
    }
    Ok(s)
}

fn size(v: &Value) -> usize {
    serde_json::to_vec(v).expect("JSON value").len()
}

#[derive(Serialize, Deserialize, Clone)]
struct Session {
    id: String,
    provider: String,
    model: String,
    cwd: String,
    native_id: Option<String>,
    #[serde(default)]
    codex_full_access: bool,
    isolation: String,
}

#[derive(Serialize, Deserialize)]
struct Chat {
    id: String,
    title: String,
    pane: u64,
    session: Session,
    fallback: Option<Session>,
    turn: String,
    status: String,
    seq: u64,
    events: VecDeque<Value>,
    bytes: usize,
    #[serde(default)]
    truncated: bool,
    parent_id: Option<String>,
    task_id: Option<String>,
    task_result: Option<Value>,
    source_seq: Option<u64>,
    #[serde(default)]
    queue: queue::Queue,
    #[serde(default)]
    pin: bool,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    unread: bool,
}

impl Chat {
    fn summary(&self) -> Value {
        json!({"id":self.id,"turn_id":self.turn,"title":self.title,"pane":self.pane,"provider":self.session.provider,
            "pin":self.pin,"archived":self.archived,"unread":self.unread,"queue_count":self.queue.items.len(),
            "resumable":self.session.native_id.is_some(),"codex_full_access":self.session.codex_full_access,
            "model":self.session.model,"cwd":self.session.cwd,"status":self.status,"seq":self.seq,
            "parent_id":self.parent_id,"task_id":self.task_id,"source_seq":self.source_seq,"isolation":self.session.isolation})
    }

    fn event(&mut self, kind: &str, text: &str, data: Value) {
        self.seq += 1;
        let mut event = json!({"seq":self.seq,"session_id":self.session.id,"turn_id":self.turn,
            "kind":kind,"text":text});
        if data.is_object() {
            event["data"] = data;
        }
        self.bytes += size(&event);
        self.events.push_back(event);
        while self.bytes > HISTORY || self.events.len() > 1024 {
            let removed = self.events.pop_front().expect("nonempty journal");
            self.bytes -= size(&removed);
            if removed["turn_id"] == self.turn
                && matches!(removed["kind"].as_str(), Some("assistant" | "delta"))
            {
                self.truncated = true;
            }
        }
    }

    fn status(&mut self, status: &str) {
        self.status = status.into();
        self.event("status", status, Value::Null);
    }

    fn finish(&mut self, status: &str) {
        self.status(status);
        self.queue.restore_pending();
        if status != "completed" {
            self.queue.pause();
        }
        if self.task_id.is_some() && self.task_result.is_none() {
            self.task_result = Some(self.turn_result());
            self.unread = true;
        }
        if let Some(old) = self.fallback.take()
            && status != "completed"
        {
            self.session = old;
            self.event("notice", "Previous session restored.", Value::Null);
        }
    }

    fn turn_result(&self) -> Value {
        let text: String = self
            .events
            .iter()
            .filter(|e| {
                e["turn_id"] == self.turn
                    && matches!(e["kind"].as_str(), Some("assistant" | "delta"))
            })
            .filter_map(|e| e["text"].as_str())
            .collect();
        let mut result = json!({"thread_id":self.id,"turn_id":self.turn,"status":self.status,"text":text,"truncated":self.truncated});
        if let Some(event) = self
            .events
            .iter()
            .rev()
            .find(|e| e["turn_id"] == self.turn && e["kind"] == "error")
        {
            result["error"] = event["text"].clone();
        }
        result
    }

    fn task_summary(&self) -> Value {
        let mut summary = self.summary();
        if let Some(result) = &self.task_result {
            summary["turn_id"] = result["turn_id"].clone();
            summary["status"] = result["status"].clone();
        }
        summary
    }

    fn page(&self, req: &Value) -> Reply {
        let after = req
            .get("after")
            .map_or(Some(0), Value::as_u64)
            .ok_or("invalid cursor")?;
        let limit = req
            .get("limit")
            .map_or(Some(100), Value::as_u64)
            .filter(|n| (1..=100).contains(n))
            .ok_or("invalid page size")?;
        let reset = after > self.seq || after < self.seq - self.events.len() as u64;
        let mut events = self
            .events
            .iter()
            .filter(|e| reset || e["seq"].as_u64().unwrap() > after);
        let page: Vec<_> = events.by_ref().take(limit as usize).collect();
        Ok(
            json!({"thread":self.summary(),"queue":self.queue.items,"queue_revision":self.queue.revision,
                "queue_paused":self.queue.paused,"reset":reset,"more":events.next().is_some(),"events":page}),
        )
    }
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    digest: [u8; 32],
    issued: u64,
    scope: String,
    reply: Reply,
    preview: Option<handoff::Preview>,
}

#[derive(Default, Serialize, Deserialize)]
struct Journal {
    #[serde(skip)]
    admission: Option<queue::Admission>,
    trusted_roots: BTreeSet<PathBuf>,
    #[serde(default)]
    task_worktrees: BTreeSet<PathBuf>,
    clock: u64,
    chats: HashMap<String, Chat>,
    receipts: HashMap<String, Receipt>,
}

impl Journal {
    fn permits_full_access(&self) -> bool {
        self.admission
            .as_ref()
            .is_some_and(|a| a.policy.codex_full_access.load(Ordering::Acquire))
    }

    fn open(bytes: Option<Vec<u8>>, roots: &[PathBuf]) -> Result<Self, String> {
        let trusted_roots = roots.iter().cloned().collect();
        let Some(bytes) = bytes else {
            return Ok(Self {
                trusted_roots,
                ..Self::default()
            });
        };
        let mut journal: Self =
            serde_json::from_slice(&bytes).map_err(|_| "invalid managed chat journal")?;
        if journal.trusted_roots != trusted_roots {
            return Err("Managed chat project roots changed. Restore the original list or archive the existing journal.".into());
        }
        journal.restore_worktrees()?;
        Ok(journal)
    }

    fn recover(&mut self) -> bool {
        let mut changed = false;
        for chat in self.chats.values_mut() {
            changed |= chat.queue.pause();
            if matches!(chat.status.as_str(), "running" | "waiting") {
                let mut notice = String::from(
                    "Delivery uncertain after restart. Check the provider before retrying.",
                );
                if let Some(item) = chat.queue.uncertain.take() {
                    notice.push_str("\n\n");
                    notice.push_str(item.text());
                }
                chat.event("notice", &notice, Value::Null);
                chat.finish("interrupted");
                changed = true;
            }
        }
        changed
    }

    fn prune(&mut self, time: u64) {
        self.clock = self.clock.max(time);
        self.receipts
            .retain(|_, r| r.issued.saturating_add(WINDOW) > self.clock);
    }

    fn replay(&mut self, req: &Value, local: bool, time: u64) -> Result<Attempt, String> {
        let key = uuid(req, "operation_id")?.to_ascii_lowercase();
        let issued = req["issued_at_ms"].as_u64().ok_or("missing issued_at_ms")?;
        if time.saturating_add(1000) < self.clock
            || issued > time.saturating_add(30_000)
            || issued.saturating_add(WINDOW) <= time.max(self.clock)
        {
            return Err("Chat request expired or clock changed. Confirm before retrying with a new operation ID.".into());
        }
        self.prune(time);
        let mut body = req.clone();
        // A retry can only read a matching receipt. If the daemon restarted
        // without durable state, never turn an uncertain send into a new action.
        let receipt_only = match body.as_object_mut().and_then(|o| o.remove("receipt_only")) {
            Some(Value::Bool(value)) => value,
            Some(_) => return Err("invalid receipt_only flag".into()),
            None => false,
        };
        body.sort_all_objects();
        let digest = Sha256::digest(serde_json::to_vec(&(local, body)).unwrap()).into();
        if let Some(r) = self.receipts.get(&key) {
            return if r.digest == digest {
                Ok(Attempt::Replay(r.reply.clone()))
            } else {
                Err("operation ID reused with different input".into())
            };
        }
        if receipt_only {
            return Err("No receipt available. Check the provider and project before starting a new operation.".into());
        }
        // Always leave space for stopping all active workers.
        if self.receipts.len() >= MAX_RECEIPTS
            && !matches!(req["op"].as_str(), Some("cancel" | "interrupt"))
        {
            return Err("chat operation limit reached".into());
        }
        if self.receipts.len() >= MAX_RECEIPTS + MAX_RUNS {
            return Err("chat operation limit reached".into());
        }
        Ok(Attempt::New {
            key,
            digest,
            issued,
        })
    }

    fn chat(&self, id: &str) -> Result<&Chat, String> {
        self.chats.get(id).ok_or_else(|| "unknown thread".into())
    }

    fn task(&self, req: &Value) -> Result<&Chat, String> {
        let id = field(req, "task_id")?;
        self.chats
            .values()
            .find(|c| c.task_id.as_deref() == Some(id))
            .ok_or_else(|| "unknown task".into())
    }
}

enum Attempt {
    Replay(Reply),
    New {
        key: String,
        digest: [u8; 32],
        issued: u64,
    },
}

struct Pending {
    event: Value,
    driver_id: String,
}

struct Live {
    worker: Option<thread::JoinHandle<()>>,
    control: mpsc::Sender<Value>,
    started: Instant,
    sent: usize,
    cancelled: bool,
    pending: Option<Pending>,
}

impl Live {
    fn stop(&mut self) {
        self.cancelled = true;
        // Disconnect forces the driver out even without interrupt support.
        self.control = mpsc::channel().0;
    }
}

struct Request {
    req: Value,
    pane: Option<(u64, PathBuf)>,
    client: u64,
    local: bool,
    reply: Sender<Reply>,
}

enum Message {
    Request(Request, Weak<()>),
    Shutdown,
    Upgrade(Sender<bool>),
    Ready(String, Sender<bool>),
    Output(String, Value),
    Done(String, Result<(), String>),
}

pub(super) struct Engine {
    tx: Sender<Message>,
    lifecycle: Sender<Message>,
    owners: parking_lot::Mutex<HashMap<u64, Arc<()>>>,
    active: Arc<AtomicBool>,
    actor: parking_lot::Mutex<Option<thread::JoinHandle<()>>>,
}

impl Engine {
    #[cfg(test)]
    pub(super) fn new(storage: Storage) -> Self {
        Self::new_with_roots(storage, vec![PathBuf::from("/")])
    }
    #[cfg(test)]
    pub(super) fn new_with_roots(storage: Storage, roots: Vec<PathBuf>) -> Self {
        Self::open(
            storage,
            roots,
            Arc::new(super::Policy {
                remote: AtomicBool::new(true),
                ..Default::default()
            }),
        )
        .unwrap()
    }

    #[cfg(test)]
    pub(super) fn open(
        storage: Storage,
        roots: Vec<PathBuf>,
        policy: Arc<super::Policy>,
    ) -> Result<Self, String> {
        Self::open_at(
            storage,
            roots,
            policy,
            thurm_config::state_dir().join("managed-chat.paused"),
        )
    }

    pub(super) fn open_at(
        storage: Storage,
        roots: Vec<PathBuf>,
        policy: Arc<super::Policy>,
        marker: PathBuf,
    ) -> Result<Self, String> {
        let (tx, rx) = bounded(32);
        let (lifecycle, control) = bounded(1);
        let active = Arc::new(AtomicBool::new(false));
        let busy = active.clone();
        let mut journal = Journal::open(storage.load()?, &roots)?;
        journal.admission = Some(queue::Admission {
            policy: policy.clone(),
            marker,
        });
        let mut actor = Actor {
            roots,
            journal,
            storage,
            live: HashMap::new(),
            views: HashMap::new(),
            tx: tx.clone(),
        };
        if actor.journal.recover() {
            actor.save()?;
        }
        let handle = thread::Builder::new()
            .name("managed-journal".into())
            .spawn(move || actor.run(rx, control, &busy, &policy))
            .map_err(|_| "cannot start managed journal")?;
        Ok(Self {
            tx,
            lifecycle,
            owners: Default::default(),
            active,
            actor: parking_lot::Mutex::new(Some(handle)),
        })
    }

    pub(super) fn active(&self) -> bool {
        self.active.load(Ordering::Acquire) || !self.tx.is_empty()
    }

    // Admission is exclusive. Queue behind any request whose caller timed out.
    pub(super) fn can_upgrade(&self) -> bool {
        let (reply, rx) = bounded(1);
        self.tx.try_send(Message::Upgrade(reply)).is_ok()
            && rx.recv_timeout(Duration::from_secs(5)) == Ok(true)
    }

    pub(super) fn request(
        &self,
        req: Value,
        pane: Option<(u64, PathBuf)>,
        client: u64,
        local: bool,
    ) -> Reply {
        if size(&req) > MAX_INPUT {
            return Err("chat request too large".into());
        }
        let (reply, rx) = bounded(1);
        let request = Request {
            req,
            pane,
            client,
            local,
            reply,
        };
        if request.req["op"] == "page" && request.req.get("subscription_id").is_some() {
            // Only queued pages and admitted views retain weak references. Serialize
            // registration with disconnect, never with the wait for a reply.
            let mut owners = self.owners.lock();
            owners.retain(|_, owner| Arc::weak_count(owner) != 0);
            let owner = Arc::downgrade(owners.entry(client).or_default());
            self.tx.try_send(Message::Request(request, owner))
        } else {
            self.tx.try_send(Message::Request(request, Weak::new()))
        }
        .map_err(|_| "managed chat busy or unavailable")?;
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|_| "chat unavailable. Retry with the same operation ID.".to_owned())?
    }

    pub(super) fn disconnect(&self, client: u64) {
        self.owners.lock().remove(&client);
    }
    pub(super) fn shutdown(&self) {
        let mut actor = self.actor.lock();
        if let Some(handle) = actor.take() {
            let _ = self.lifecycle.send(Message::Shutdown);
            if handle.join().is_err() {
                log::error!("managed journal stopped unexpectedly");
            }
        }
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct View {
    thread: String,
    seen: Instant,
    owner: Weak<()>,
}

struct Actor {
    roots: Vec<PathBuf>,
    journal: Journal,
    storage: Storage,
    live: HashMap<String, Live>,
    views: HashMap<(u64, String), View>,
    tx: Sender<Message>,
}

impl Actor {
    fn save(&self) -> Result<(), String> {
        if self.storage.persistent() {
            let bytes = serde_json::to_vec(&self.journal)
                .map_err(|_| "chat journal serialization failed")?;
            self.storage.save(&bytes)?;
        }
        Ok(())
    }

    // Return the queued launch's remote authorization requirement. Until the
    // next save, a restart cannot tell whether the worker received permission.
    fn checkpoint_launch(&mut self, id: &str) -> Result<Option<bool>, String> {
        let Some(chat) = self.journal.chats.get_mut(id) else {
            return Ok(None);
        };
        let Some(item) = chat.queue.pending.take() else {
            return Ok(None);
        };
        let remote = item.remote;
        chat.queue.uncertain = Some(item);
        self.save()?;
        Ok(Some(remote))
    }

    fn run(
        mut self,
        rx: Receiver<Message>,
        control: Receiver<Message>,
        active: &AtomicBool,
        policy: &super::Policy,
    ) {
        self.serve(&rx, control, active, policy);
        // A fatal storage error also reaches this path. Release blocked sends
        // and readiness replies before joining workers still in setup or I/O.
        drop(rx);
        let workers: Vec<_> = self
            .live
            .drain()
            .filter_map(|(_, live)| live.worker)
            .collect();
        for worker in workers {
            let _ = worker.join();
        }
        active.store(false, Ordering::Release);
    }

    fn memory_in_use(&mut self) -> bool {
        if self.storage.persistent() {
            return false;
        }
        if !self.journal.chats.is_empty() {
            return true;
        }
        if !self.journal.receipts.is_empty() {
            self.journal.prune(now());
        }
        !self.journal.receipts.is_empty()
    }

    fn serve(
        &mut self,
        rx: &Receiver<Message>,
        control: Receiver<Message>,
        active: &AtomicBool,
        policy: &super::Policy,
    ) {
        let mut dirty = false;
        let mut last = Instant::now();
        loop {
            active.store(
                !self.live.is_empty() || self.memory_in_use(),
                Ordering::Release,
            );
            let message = crossbeam_channel::select_biased! {
                recv(control) -> msg=>msg.map_err(|_|crossbeam_channel::RecvTimeoutError::Disconnected),
                recv(rx) -> msg=>msg.map_err(|_|crossbeam_channel::RecvTimeoutError::Disconnected),
                default(Duration::from_millis(100))=>Err(crossbeam_channel::RecvTimeoutError::Timeout)
            };
            let queued_remote = if let Ok(Message::Ready(id, _)) = &message {
                let Ok(remote) = self.checkpoint_launch(id) else {
                    return;
                };
                remote
            } else {
                None
            };
            let paused = queued_remote.is_some() && self.journal.launch_paused();
            // Publish readiness under the same short lock as revocation.
            let mut retained = policy.retained.lock();
            if policy.codex_revoked.swap(false, Ordering::AcqRel) {
                for (id, live) in &mut self.live {
                    if self.journal.chats[id].session.codex_full_access {
                        live.stop();
                    }
                }
            }
            if let Some(roots) = retained.take() {
                for (id, live) in &mut self.live {
                    let cwd = std::path::Path::new(&self.journal.chats[id].session.cwd);
                    if !roots.iter().any(|root| cwd.starts_with(root)) {
                        live.stop();
                    }
                }
            }
            let ready = if let Ok(Message::Ready(id, ack)) = &message {
                let allowed = self.live.get(id).is_some_and(|live| !live.cancelled)
                    && self.journal.chats.get(id).is_some_and(|chat| {
                        !chat.session.codex_full_access || self.journal.permits_full_access()
                    })
                    && match queued_remote {
                        Some(remote) => !paused && self.journal.allowed(remote),
                        None => true,
                    };
                Some((id, ack.try_send(allowed).is_ok() && allowed))
            } else {
                None
            };
            drop(retained);
            if let Some((id, granted)) = ready
                && let Some(chat) = self.journal.chats.get_mut(id)
                && let Some(item) = chat.queue.uncertain.take()
            {
                if granted {
                    chat.event("user", item.text(), Value::Null);
                } else {
                    chat.queue.pending = Some(item);
                    chat.queue.restore_pending();
                }
                if self.save().is_err() {
                    return;
                }
                dirty = false;
            }
            if matches!(message, Ok(Message::Shutdown)) {
                if dirty || !self.live.is_empty() {
                    self.settle(rx);
                }
                return;
            }
            if last.elapsed() >= Duration::from_millis(100)
                || matches!(message, Ok(Message::Request(..)))
            {
                if dirty && self.save().is_err() {
                    return;
                }
                dirty = false;
                last = Instant::now();
                for live in self.live.values_mut() {
                    if !live.cancelled && live.started.elapsed() >= Duration::from_secs(3600) {
                        live.cancelled = true;
                        let _ = live.control.send(json!({"op":"interrupt"}));
                    }
                }
            }
            match message {
                Ok(Message::Request(r, owner)) => {
                    if policy.blocked.load(Ordering::Acquire)
                        || (!r.local && !policy.remote.load(Ordering::Acquire))
                    {
                        let _ = r.reply.send(Err("managed chat policy changed".into()));
                        continue;
                    }
                    active.store(true, Ordering::Release);
                    let result = self.handle(&r, owner);
                    let fatal = result.is_none();
                    let _ = r
                        .reply
                        .send(result.unwrap_or_else(|| Err("chat storage failure".into())));
                    if fatal {
                        return;
                    }
                }
                Ok(Message::Shutdown) => unreachable!(),
                Ok(Message::Upgrade(ack)) => {
                    let safe = self.live.is_empty()
                        && if self.storage.persistent() {
                            self.save().is_ok()
                        } else {
                            !self.memory_in_use()
                        };
                    let _ = ack.send(safe);
                }
                Ok(Message::Ready(..)) => {}
                Ok(Message::Output(id, event)) => {
                    self.output(&id, event);
                    dirty = true;
                }
                Ok(Message::Done(id, result)) => {
                    self.done(&id, result);
                    let next = self.advance_queue(&id);
                    if self.save().is_err() {
                        return;
                    }
                    if let Some(job) = next
                        && !self.launch(job)
                    {
                        self.done(&id, Err("cannot start worker".into()));
                        if self.save().is_err() {
                            return;
                        }
                    }
                    dirty = false;
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                Err(_) => {}
            }
        }
    }

    // The priority shutdown signal can overtake output and Done. Consume
    // exactly the queued prefix before cancelling, so a busy producer cannot
    // delay cancellation indefinitely. Done follows driver drop and reap.
    fn settle(&mut self, rx: &Receiver<Message>) {
        for _ in 0..rx.len() {
            if let Ok(message) = rx.try_recv() {
                self.drain(message);
            }
        }
        for live in self.live.values_mut() {
            live.stop();
        }
        // Driver writes time out after three seconds. If a worker is still
        // in checkout or blocked sending events after the grace period, run
        // drops the receiver and joins it. Only the driver may signal its
        // unreaped process group. Never return to process::exit on a timeout.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.live.is_empty() {
            let Ok(message) = rx.recv_deadline(deadline) else {
                break;
            };
            self.drain(message);
        }
        self.journal.recover();
        if let Err(e) = self.save() {
            log::error!("managed chat shutdown save failed: {e}");
        }
    }

    fn drain(&mut self, message: Message) {
        match message {
            Message::Output(id, event) => self.output(&id, event),
            Message::Done(id, result) => self.done(&id, result),
            Message::Ready(_, reply) => {
                let _ = reply.send(false);
            }
            Message::Request(r, _) => {
                let _ = r.reply.send(Err("managed chat shutting down".into()));
            }
            _ => {}
        }
    }

    #[cfg(test)]
    fn request(&mut self, r: &Request) -> Option<Reply> {
        self.handle(r, Weak::new())
    }

    // None is a failed durable write. Drop all control channels before another
    // request can observe or act on the uncommitted state.
    fn handle(&mut self, r: &Request, owner: Weak<()>) -> Option<Reply> {
        let req = &r.req;
        let op = req["op"].as_str().unwrap_or_default();
        if req.get("codex_full_access").is_some() && op != "start" {
            return Some(Err("Codex permissions are set when starting a chat".into()));
        }
        match op {
            "list" => {
                let full = self.journal.permits_full_access();
                let mut features = vec!["queue", "library", "catalog", "changes", "codex_access"];
                if full {
                    features.push("codex_full_access");
                }
                let mut available = providers(full);
                if full {
                    include_standard_codex(&mut available, drivers::providers());
                }
                let mut chats: Vec<_> = self.journal.chats.values().collect();
                chats.sort_by_key(|chat| (chat.archived, !chat.pin));
                return Some(Ok(json!({
                    "features":features,
                    "threads":chats.into_iter().map(Chat::summary).collect::<Vec<_>>(),
                    "providers":super::drivers::for_storage(available,self.storage.persistent()),"persistent":self.storage.persistent()
                })));
            }
            "terminal" => {
                return Some(
                    field(req, "thread_id")
                        .and_then(|id| self.journal.chat(id))
                        .and_then(|chat| {
                            checkout::verify(&chat.session.cwd, &self.roots)?;
                            Ok(json!({"thread_id":chat.id,"cwd":chat.session.cwd}))
                        }),
                );
            }
            "catalog" => return Some(self.catalog_scope(r)),
            "changes" | "page" | "unsubscribe" | "tasks" | "result" => {
                return Some(self.read(req, r.client, op, owner));
            }
            "start" | "submit" | "steer" | "respond" | "interrupt" | "delete" | "preview"
            | "commit" | "delegate" | "cancel" | "queue" | "organize" => {}
            _ => return Some(Err("unknown managed operation".into())),
        }
        let (key, digest, issued) = match self.journal.replay(req, r.local, now()) {
            Ok(Attempt::Replay(reply)) => return Some(reply),
            Err(err) => return Some(Err(err)),
            Ok(Attempt::New {
                key,
                digest,
                issued,
            }) => (key, digest, issued),
        };
        let mut receipt = Receipt {
            digest,
            issued,
            scope: String::new(),
            reply: Ok(json!({})),
            preview: None,
        };
        let mut effect = Effect::None;
        if let Err(err) = self.prepare(r, op, &mut receipt, &mut effect) {
            // Only accepted stops may occupy the emergency reserve.
            if self.journal.receipts.len() >= MAX_RECEIPTS {
                return Some(Err(err));
            }
            receipt.reply = Err(if op == "delegate" {
                format!("Delegation rejected: {err}")
            } else {
                err
            });
        }
        let reply = receipt.reply.clone();
        if op == "respond" && reply.is_ok() {
            receipt.reply = Err("Response delivery uncertain.".into());
        }
        self.journal.receipts.insert(key.clone(), receipt);
        self.save().ok()?;
        match effect {
            Effect::None => {}
            Effect::Run(job) => {
                let id = job.id.clone();
                if !self.launch(*job) {
                    self.done(&id, Err("cannot start worker".into()));
                    let failed = Ok(json!({"thread":self.journal.chats[&id].summary()}));
                    self.journal.receipts.get_mut(&key)?.reply = failed.clone();
                    self.save().ok()?;
                    return Some(failed);
                }
            }
            Effect::Control(id, msg) => {
                let live = self.live.get_mut(&id).unwrap();
                live.sent += 1;
                if live.control.send(msg).is_err() {
                    let error = "Turn ended before delivery.";
                    self.journal
                        .chats
                        .get_mut(&id)?
                        .event("notice", error, Value::Null);
                    let failed = Err(error.to_owned());
                    self.journal.receipts.get_mut(&key)?.reply = failed.clone();
                    self.save().ok()?;
                    return Some(failed);
                }
                live.cancelled = matches!(op, "interrupt" | "cancel");
                if op == "respond" {
                    live.pending = None;
                    let chat = self.journal.chats.get_mut(&id)?;
                    chat.event(
                        "notice",
                        "Response accepted",
                        json!({"decision_id":req["decision_id"]}),
                    );
                    chat.status("running");
                    self.journal.receipts.get_mut(&key)?.reply = reply.clone();
                    self.save().ok()?;
                }
            }
        }
        Some(reply)
    }

    fn read(&mut self, req: &Value, client: u64, op: &str, owner: Weak<()>) -> Reply {
        match op {
            "unsubscribe" => {
                self.views
                    .remove(&(client, uuid(req, "subscription_id")?.to_owned()));
                Ok(json!({}))
            }
            "result" => {
                let chat = self.journal.task(req)?;
                Ok(chat
                    .task_result
                    .clone()
                    .unwrap_or_else(|| chat.turn_result()))
            }
            "changes" => {
                let chat = self.journal.chat(field(req, "thread_id")?)?;
                Ok(json!(changes::snapshot(&chat.session.cwd, &self.roots)?))
            }
            "tasks" => {
                let parent = self.journal.chat(field(req, "thread_id")?)?;
                Ok(json!({"tasks":self.journal.chats.values()
                    .filter(|c|c.task_id.is_some() && c.parent_id.as_ref()==Some(&parent.id))
                    .map(Chat::task_summary).collect::<Vec<_>>()}))
            }
            _ => {
                let chat = self.journal.chat(field(req, "thread_id")?)?;
                let mut page = chat.page(req)?;
                page["pending"] = self
                    .live
                    .get(&chat.id)
                    .and_then(|live| live.pending.as_ref())
                    .map(|pending| pending.event.clone())
                    .unwrap_or_default();
                if req.get("subscription_id").is_some() {
                    let key = (client, uuid(req, "subscription_id")?.to_owned());
                    self.views.retain(|_, view| {
                        view.owner.strong_count() != 0
                            && view.seen.elapsed() < Duration::from_secs(300)
                    });
                    if self.views.len() >= MAX_VIEWS && !self.views.contains_key(&key) {
                        return Err("too many managed views".into());
                    }
                    if owner.strong_count() != 0 {
                        self.views.insert(
                            key,
                            View {
                                thread: chat.id.clone(),
                                seen: Instant::now(),
                                owner,
                            },
                        );
                    }
                }
                Ok(page)
            }
        }
    }

    fn prepare(
        &mut self,
        r: &Request,
        op: &str,
        out: &mut Receipt,
        effect: &mut Effect,
    ) -> Result<(), String> {
        let req = &r.req;
        if matches!(op, "start" | "submit" | "commit" | "delegate") {
            if std::env::var_os("THURM_MANAGED_PAUSED").is_some_and(|value| value == "1") {
                return Err("New turns are paused by the host".into());
            }
            if self.live.len() >= MAX_RUNS {
                return Err("too many active chats".into());
            }
            let job = self.begin(r, op)?;
            out.scope = job.id.clone();
            out.reply = Ok(json!({"thread":self.journal.chats[&job.id].summary()}));
            *effect = Effect::Run(Box::new(job));
            return Ok(());
        }
        let chat = if op == "cancel" {
            self.journal.task(req)?
        } else {
            self.journal.chat(field(req, "thread_id")?)?
        };
        let id = chat.id.clone();
        out.scope = id.clone();
        if matches!(op, "queue" | "organize") {
            if op == "organize" {
                self.journal.chats.get_mut(&id).unwrap().organize(req)?;
            } else {
                self.update_queue(r, &id, effect)?;
            }
            out.reply = Ok(json!({"thread":self.journal.chats[&id].summary()}));
            return Ok(());
        }
        if op == "preview" {
            let (preview, reply) = self.preview(r, chat)?;
            out.preview = Some(preview);
            out.reply = Ok(reply);
            return Ok(());
        }
        if op == "delete" {
            if self.live.contains_key(&id) {
                return Err("stop this turn before deleting".into());
            }
            if self
                .journal
                .chats
                .values()
                .any(|c| c.parent_id.as_ref() == Some(&id))
            {
                return Err("delete linked threads first".into());
            }
            self.journal.chats.remove(&id);
            self.views.retain(|_, view| view.thread != id);
            for receipt in self.journal.receipts.values_mut().filter(|r| r.scope == id) {
                receipt.preview = None;
                receipt.reply = Err("thread deleted".into());
            }
            return Ok(());
        }
        if field(req, "turn_id")? != chat.turn || (op == "cancel" && chat.task_result.is_some()) {
            return Err("stale turn".into());
        }
        let live = self.live.get_mut(&id).ok_or("no running turn")?;
        if live.cancelled {
            return Err("turn stopping".into());
        }
        let interrupt = matches!(op, "interrupt" | "cancel");
        if !interrupt && live.sent >= MAX_CONTROLS {
            return Err("turn control limit reached".into());
        }
        let chat = self.journal.chats.get_mut(&id).unwrap();
        let msg = match op {
            "interrupt" | "cancel" => {
                chat.queue.pause();
                chat.event("notice", "Stop requested", Value::Null);
                json!({"op":"interrupt"})
            }
            "steer" => {
                if live.pending.is_some() {
                    return Err("answer the pending decision first".into());
                }
                capability(
                    &provider_with_access(&chat.session.provider, chat.session.codex_full_access)?,
                    "steer",
                )?;
                let text = prompt(req)?;
                if size(&json!(text)) > MAX_PROMPT {
                    return Err("steering message too large".into());
                }
                chat.event("user", text, json!({"steer":true}));
                json!({"op":"steer","text":text})
            }
            "respond" => {
                let decision = field(req, "decision_id")?;
                let answer = answer(&req["answer"])?;
                let pending = live
                    .pending
                    .as_ref()
                    .filter(|p| p.event["data"]["decision_id"] == decision)
                    .ok_or("decision no longer pending")?;
                let data = &pending.event["data"];
                let choices = data["choices"].as_array().unwrap();
                if data["free_text"] != true
                    && !choices.is_empty()
                    && !choices.iter().any(|c| c == answer)
                {
                    return Err("invalid decision choice".into());
                }
                json!({"op":"respond","thread_id":id,"turn_id":chat.turn,"decision_id":pending.driver_id,"answer":answer})
            }
            _ => unreachable!(),
        };
        *effect = Effect::Control(id, msg);
        Ok(())
    }

    // A scoped MCP call authorizes only the task text and one local detached
    // checkout. Build and consume the plan in this actor step, so failed calls
    // leave no preview behind and the original operation ID recovers the child.
    fn scoped_task(&self, r: &Request) -> Result<(handoff::Preview, String), String> {
        let req = &r.req;
        let parent = self.journal.chat(field(req, "thread_id")?)?;
        if !r.local || req["pane"].as_u64() != Some(parent.pane) {
            return Err("scoped delegation requires the local parent pane".into());
        }
        let target = field(req, "provider")?;
        capability(&provider(target)?, "scoped_delegate")?;
        let text = prompt(req)?;
        let plan = Request {
            req: json!({"op":"delegate", "mode":"delegate", "isolation":"worktree",
                "seq":req["seq"], "provider":target, "text":text, "_caller":req["_caller"]}),
            pane: None,
            client: r.client,
            local: true,
            reply: r.reply.clone(),
        };
        let (preview, _) = self.preview(&plan, parent)?;
        if preview.checkout.is_none() || preview.mode != "delegate" {
            return Err("invalid delegated checkout".into());
        }
        Ok((preview, text.into()))
    }

    fn catalog_scope(&self, r: &Request) -> Reply {
        let req = &r.req;
        let provider = field(req, "provider")?;
        self.launch_provider(provider, false)?;
        let cwd = match (req.get("pane"), req.get("thread_id")) {
            (Some(id), None) => {
                let (pane, path) = r.pane.as_ref().ok_or("missing verified pane")?;
                if id.as_u64() != Some(*pane) {
                    return Err("pane mismatch".into());
                }
                checkout::trusted(path, &self.roots)?
            }
            (None, Some(_)) => {
                let chat = self.journal.chat(field(req, "thread_id")?)?;
                checkout::verify(&chat.session.cwd, &self.roots)?;
                chat.session.cwd.clone()
            }
            _ => return Err("catalog requires one pane or thread".into()),
        };
        Ok(json!({"provider":provider,"cwd":cwd}))
    }

    fn launch_provider(&self, name: &str, full: bool) -> Reply {
        if full && (name != "codex" || !self.journal.permits_full_access()) {
            return Err("Codex Full Access has been disabled on this host".into());
        }
        let p = provider_with_access(name, full)?;
        #[cfg(test)]
        if name == "fake" {
            return Ok(p);
        }
        super::drivers::for_storage(vec![p], self.storage.persistent())
            .into_iter()
            .find(|p| p["available"] == true)
            .ok_or_else(|| "Provider disabled by storage policy.".into())
    }

    fn begin(&mut self, r: &Request, op: &str) -> Result<Job, String> {
        let req = &r.req;
        let mut checkout = None;
        let mut source = None;
        let mut reuse = None;
        let (session, pane, text, title) = match op {
            "start" => {
                let (pane, path) = r.pane.as_ref().ok_or("missing verified pane")?;
                if req["pane"].as_u64() != Some(*pane) {
                    return Err("pane mismatch".into());
                }
                let cwd = checkout::trusted(path, &self.roots)?;
                let full = match req.get("codex_full_access") {
                    None | Some(Value::Bool(false)) => false,
                    Some(Value::Bool(true))
                        if req["provider"] == "codex" && self.journal.permits_full_access() =>
                    {
                        true
                    }
                    _ => return Err("Codex Full Access is not permitted on this host".into()),
                };
                let session = Session::with_access(req, cwd, full)?;
                let text = prompt(req)?;
                (session, *pane, text.to_owned(), text)
            }
            "submit" | "queue" => {
                let chat = self.journal.chat(field(req, "thread_id")?)?;
                if req.get("expected_turn_id").is_some()
                    && field(req, "expected_turn_id")? != chat.turn
                {
                    return Err("stale turn".into());
                }
                if req.get("after_turn_id").is_some()
                    && (field(req, "after_turn_id")? != chat.turn || chat.status != "completed")
                {
                    return Err("queued turn requires the latest completed turn".into());
                }
                if self.live.contains_key(&chat.id) {
                    return Err("turn already running".into());
                }
                reuse = Some(chat.id.clone());
                let text = prompt(req)?;
                (chat.session.clone(), chat.pane, text.to_owned(), text)
            }
            _ => {
                let (preview, content) = if op == "delegate" {
                    self.scoped_task(r)?
                } else {
                    self.commit(r)?
                };
                let chat = self.journal.chat(&preview.source)?;
                if preview.mode == "continue" {
                    reuse = Some(chat.id.clone());
                }
                checkout = preview.checkout.clone();
                source = Some((preview.source.clone(), preview.cursor, preview.mode.clone()));
                (preview.session, chat.pane, content, "Handoff")
            }
        };
        if checkout.is_none() {
            checkout::verify(&session.cwd, &self.roots)?;
        }
        let p = self.launch_provider(&session.provider, session.codex_full_access)?;
        if matches!(op, "submit" | "queue")
            && (session.native_id.is_none() || capability(&p, "resume_session").is_err())
        {
            return Err("No resumable session. Use Continue to preview a new session.".into());
        }
        let options = if matches!(op, "commit" | "delegate") {
            json!({})
        } else {
            options(req, &p)?
        };
        let turn = id()?;
        let mut input = json!({"persistent":self.storage.persistent(),"provider":session.provider,"model":session.model,"cwd":session.cwd,"text":text,"options":options});
        if session.codex_full_access {
            input["codex_full_access"] = json!(true);
        }
        if let Some(native) = &session.native_id {
            input["native_id"] = json!(native);
        }
        if checkout.is_some() {
            self.journal.reserve_worktree()?;
        }
        let chat = if let Some(key) = reuse {
            let chat = self.journal.chats.get_mut(&key).unwrap();
            // Older snapshots predate terminal task results.
            if chat.task_id.is_some() && chat.task_result.is_none() {
                chat.task_result = Some(chat.turn_result());
            }
            if op != "queue" {
                chat.queue.pause();
            }
            if op == "commit" {
                chat.fallback = Some(std::mem::replace(&mut chat.session, session));
            }
            chat.turn = turn;
            chat.truncated = false;
            chat
        } else {
            if self.journal.chats.len() >= MAX_THREADS {
                return Err("delete a thread to make room".into());
            }
            let key = id()?;
            let task_id = if source
                .as_ref()
                .is_some_and(|(_, _, mode)| mode == "delegate")
            {
                Some(id()?)
            } else {
                None
            };
            let mut name = title.chars().take(96).collect();
            if let Some((parent, _, mode)) = &source {
                name = format!(
                    "{mode} · {}",
                    self.journal.chats[parent]
                        .title
                        .chars()
                        .take(80)
                        .collect::<String>()
                );
                self.journal.chats.get_mut(parent).unwrap().event(
                    "task",
                    mode,
                    json!({"thread_id":key,"task_id":task_id}),
                );
            }
            self.journal.chats.entry(key.clone()).or_insert(Chat {
                id: key,
                title: name,
                pane,
                session,
                fallback: None,
                turn,
                status: String::new(),
                seq: 0,
                events: VecDeque::new(),
                bytes: 0,
                truncated: false,
                parent_id: source.as_ref().map(|s| s.0.clone()),
                task_id,
                task_result: None,
                source_seq: source.as_ref().map(|s| s.1),
                queue: queue::Queue::default(),
                pin: false,
                archived: false,
                unread: false,
            })
        };
        if op != "queue" {
            chat.event("user", &text, Value::Null);
        }
        if let Some(plan) = &checkout {
            self.journal
                .task_worktrees
                .insert(PathBuf::from(&plan.dest));
        }
        chat.status("running");
        Ok(Job {
            id: chat.id.clone(),
            input,
            checkout,
        })
    }

    fn launch(&mut self, job: Job) -> bool {
        let id = job.id.clone();
        let tx = self.tx.clone();
        let (control, rx) = mpsc::channel();
        self.live.insert(
            id.clone(),
            Live {
                worker: None,
                control,
                started: Instant::now(),
                sent: 0,
                cancelled: false,
                pending: None,
            },
        );
        let roots = self.roots.clone();
        #[cfg(test)]
        if tests::FAIL_SPAWN.get() {
            return false;
        }
        let spawn = thread::Builder::new()
            .name("managed-turn".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let prepared = job.checkout.map(|plan| plan.create(&roots)).transpose()?;
                    // A local worktree may take seconds. Honor a stop or shutdown
                    // received during setup before starting the provider.
                    let (ready, proceed) = bounded(1);
                    let launch = field(&job.input, "cwd")
                        .and_then(|cwd| checkout::verify(cwd, &roots))
                        .and_then(|()| {
                            if tx.send(Message::Ready(job.id.clone(), ready)).is_err()
                                || proceed.recv() != Ok(true)
                            {
                                Err("launch cancelled".into())
                            } else {
                                Ok(())
                            }
                        });
                    if let Err(err) = launch {
                        return Err(match prepared {
                            Some(worktree) => worktree.cancel(&roots, err),
                            None => err,
                        });
                    }
                    drivers::run_in_roots(
                        job.input,
                        rx,
                        |event| {
                            let _ = tx.send(Message::Output(job.id.clone(), event));
                        },
                        &roots,
                    )
                }))
                .unwrap_or_else(|_| Err("managed worker stopped unexpectedly".into()));
                let _ = tx.send(Message::Done(job.id, result));
            });
        let Ok(worker) = spawn else {
            return false;
        };
        self.live.get_mut(&id).unwrap().worker = Some(worker);
        true
    }

    fn output(&mut self, id: &str, event: Value) {
        let Some(live) = self.live.get_mut(id) else {
            return;
        };
        if live.cancelled {
            return;
        }
        let chat = self.journal.chats.get_mut(id).unwrap();
        let kind = event["kind"].as_str().unwrap_or_default();
        let Some(text) = event["text"].as_str() else {
            return;
        };
        if kind == "native_id" {
            if !text.is_empty() && text.len() <= 1024 && !text.chars().any(char::is_control) {
                if chat
                    .session
                    .native_id
                    .as_deref()
                    .is_some_and(|old| old != text)
                {
                    chat.queue.pause();
                }
                chat.session.native_id = Some(text.into());
            }
            return;
        }
        if !matches!(
            kind,
            "assistant"
                | "delta"
                | "tool"
                | "diff"
                | "plan"
                | "usage"
                | "question"
                | "approval"
                | "notice"
                | "task"
                | "error"
        ) {
            return;
        }
        if matches!(kind, "approval" | "question") {
            let data = &event["data"];
            let feature = if kind == "approval" {
                "approval"
            } else {
                "questions"
            };
            let valid =
                provider_with_access(&chat.session.provider, chat.session.codex_full_access)
                    .and_then(|p| capability(&p, feature))
                    .is_ok()
                    && field(data, "decision_id").is_ok()
                    && data["choices"].as_array().is_some_and(|a| {
                        a.len() <= 64
                            && (kind != "approval" || !a.is_empty())
                            && a.iter().all(|choice| answer(choice).is_ok())
                    });
            if live.sent >= MAX_CONTROLS
                || !valid
                || live.pending.is_some()
                || size(&event) > MAX_EVENT
            {
                live.cancelled = true;
                let _ = live.control.send(json!({"op":"interrupt"}));
                chat.event(
                    "error",
                    if live.sent >= MAX_CONTROLS {
                        "Turn control limit reached. Cannot accept another decision."
                    } else {
                        "Invalid or overlapping provider decision."
                    },
                    Value::Null,
                );
                return;
            }
            // Driver IDs can repeat within a turn. Bind answers to the event
            // actually shown on every device, then translate for the driver.
            let public_id = format!("{}-{}", chat.turn, chat.seq + 1);
            let mut public = json!({"decision_id":public_id,"choices":data["choices"]});
            if kind == "question"
                && chat.session.provider == "codex"
                && let Some(free_text) = data["free_text"].as_bool()
            {
                public["free_text"] = json!(free_text);
            }
            chat.event(kind, text, public);
            live.pending = Some(Pending {
                event: chat.events.back().unwrap().clone(),
                driver_id: data["decision_id"].as_str().unwrap().into(),
            });
            chat.status("waiting");
        } else if size(&event) <= MAX_EVENT {
            chat.event(kind, text, event["data"].clone());
        } else if matches!(kind, "delta" | "assistant") {
            let data = event["data"]["item_id"]
                .as_str()
                .map(|id| json!({"item_id":id}))
                .filter(|d| size(d) <= MAX_EVENT / 2)
                .unwrap_or_default();
            let mut rest = text;
            let mut chunk_kind = kind;
            while !rest.is_empty() {
                let (chunk, next) =
                    rest.split_at(rest.floor_char_boundary((MAX_EVENT / 12).min(rest.len())));
                chat.event(chunk_kind, chunk, data.clone());
                chunk_kind = "delta";
                rest = next;
            }
        } else {
            chat.event("notice", "Oversized provider event omitted.", Value::Null);
        }
    }

    fn done(&mut self, id: &str, result: Result<(), String>) {
        let Some(live) = self.live.remove(id) else {
            return;
        };
        let chat = self.journal.chats.get_mut(id).unwrap();
        if live.cancelled {
            chat.finish("interrupted");
        } else if let Err(err) = result {
            chat.event("error", &err[..err.floor_char_boundary(2048)], Value::Null);
            chat.finish("failed");
        } else if live.pending.is_some() {
            chat.event(
                "error",
                "Provider ended with a pending decision.",
                Value::Null,
            );
            chat.finish("failed");
        } else {
            chat.finish("completed");
        }
    }
}

struct Job {
    id: String,
    input: Value,
    checkout: Option<checkout::Plan>,
}
enum Effect {
    None,
    Run(Box<Job>),
    Control(String, Value),
}

// Legacy clients use available for standard sessions. Workspace write can
// require a separate Codex home even when full access is available.
fn include_standard_codex(list: &mut [Value], standard: Vec<Value>) {
    let Some(codex) = list.iter_mut().find(|p| p["id"] == "codex") else {
        return;
    };
    let standard = standard.into_iter().find(|p| p["id"] == "codex");
    codex["full_access_available"] = json!(codex["available"] == true);
    codex["available"] = json!(standard.as_ref().is_some_and(|p| p["available"] == true));
    if standard.is_some_and(|p| capability(&p, "approval").is_ok())
        && let Some(caps) = codex["capabilities"].as_array_mut()
        && !caps.iter().any(|c| c == "approval")
    {
        caps.push(json!("approval"));
    }
}

fn providers(full: bool) -> Vec<Value> {
    if full {
        drivers::providers_with_full_access()
    } else {
        drivers::providers()
    }
}

fn provider(id: &str) -> Reply {
    provider_with_access(id, false)
}

fn provider_with_access(id: &str, full: bool) -> Reply {
    providers(full)
        .into_iter()
        .find(|p| p["id"] == id && p["available"] == true)
        .ok_or_else(|| {
            "Provider unavailable. Check the host installation and configuration.".into()
        })
}

fn capability(provider: &Value, name: &str) -> Result<(), String> {
    if provider["capabilities"]
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v == name))
    {
        Ok(())
    } else {
        Err(format!("provider does not support {name}"))
    }
}

impl Session {
    fn new(req: &Value, cwd: String) -> Result<Self, String> {
        Self::with_access(req, cwd, false)
    }

    fn with_access(req: &Value, cwd: String, codex_full_access: bool) -> Result<Self, String> {
        let name = field(req, "provider")?;
        let p = provider_with_access(name, codex_full_access)?;
        let model = req
            .get("model")
            .filter(|v| !v.is_null())
            .map_or(Some(""), Value::as_str)
            .ok_or("invalid model")?;
        if model.len() > 256
            || model.chars().any(char::is_control)
            || (name != "acp"
                && !model.is_empty()
                && !model.split('/').all(|s| {
                    s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                }))
            || (!model.is_empty()
                && p["models"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty() && !a.iter().any(|m| m == model)))
        {
            return Err("invalid model".into());
        }
        Ok(Self {
            id: id()?,
            provider: name.into(),
            model: model.into(),
            cwd,
            native_id: None,
            codex_full_access,
            isolation: "shared".into(),
        })
    }
}

fn prompt(req: &Value) -> Result<&str, String> {
    let text = field(req, "text")?;
    if text.len() > MAX_PROMPT || size(&req["text"]) > HISTORY / 2 {
        return Err("instruction too large".into());
    }
    Ok(text)
}

pub(super) fn valid_effort(provider: &str, effort: &str) -> bool {
    matches!(effort, "low" | "medium" | "high" | "xhigh" | "max")
        || (provider != "claude" && effort == "minimal")
        || (provider == "codex" && effort == "none")
}

fn options(req: &Value, p: &Value) -> Reply {
    use base64::Engine as _;
    let Some(options) = req.get("options") else {
        return Ok(json!({}));
    };
    for (key, value) in options.as_object().ok_or("invalid chat options")? {
        match key.as_str() {
            "effort" => {
                if !valid_effort(field(p, "id")?, field(options, "effort")?) {
                    return Err("unsupported effort".into());
                }
            }
            "plan" if value.is_boolean() => {}
            "images" => {
                let images = value
                    .as_array()
                    .filter(|a| a.len() <= 4)
                    .ok_or("invalid images")?;
                for image in images {
                    let (mime, encoded) = image
                        .as_str()
                        .and_then(|s| s.split_once(','))
                        .ok_or("invalid image")?;
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .map_err(|_| "invalid image data")?;
                    if !match mime {
                        "data:image/png;base64" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                        "data:image/jpeg;base64" => bytes.starts_with(b"\xff\xd8\xff"),
                        "data:image/webp;base64" => {
                            bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP")
                        }
                        _ => false,
                    } {
                        return Err("invalid image format".into());
                    }
                }
            }
            _ => return Err("invalid chat option".into()),
        }
        capability(p, key)?;
    }
    Ok(options.clone())
}
