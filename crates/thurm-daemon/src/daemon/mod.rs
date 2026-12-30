//! Daemon state: panes, clients, frame pump, monitor loop and request handling.
//!
//! # Lock Ordering Contract
//!
//! Every mutex and read-write lock in the daemon obeys the strict partial order below.
//! Acquiring locks in the opposite order is forbidden; whenever work requires reversing an
//! edge (e.g. `clients` -> `pane.state`, or `pane.state` -> disk I/O), callers must collect
//! `Arc` handles or snapshots first, drop the lock, and re-acquire in canonical order.
//!
//! ## 1. Primary Daemon & Pane Hierarchy
//!
//! ```text
//! save_lock
//!   -> push_admission
//!     -> client.exit (ReentrantMutex)
//!       -> pane.agent_stream
//!         -> pane.wake_lock
//!           -> pane.state
//!             -> { clients, unread, focus, resume_tickets, config/agent_defs reads, ext, state_notify.epoch }
//! ```
//!
//! - `focus -> panes`: `Request::FocusHistory` locks `focus` and checks pane existence via
//!   `panes`. Callers holding `pane.state` may lock `focus`, but MUST NEVER lock `panes`
//!   while holding `pane.state`.
//! - `pending_layouts -> clients`: `apply_layout`, `commit_layout`, `layout_applied`, and
//!   `cancel_pending_layouts_for` lock `pending_layouts` before `clients`; `remove_client`
//!   drops `clients` before calling `cancel_pending_layouts_for`.
//! - `pending_clips`: acquired around `pending_clips` map edits only (never held while locking
//!   `pane.state`, `clients`, or `focus`).
//! - `undo_quarantine`: acquired around quarantine stack edits only (never held while locking
//!   `panes`, `pane.state`, `clients`, `resume_tickets`, or `todos`); expired/evicted `Arc<Pane>`
//!   handles are collected under `undo_quarantine`, the guard is dropped, and then each pane is
//!   finalized outside `undo_quarantine`.
//! - Never hold `panes` while locking `pane.state`: always clone `Arc<Pane>` handles via
//!   `Daemon::pane` / `Daemon::all_panes` and drop `panes` before locking `pane.state`.
//! - Never hold `clients` or `resume_tickets` while locking `pane.state`: `remove_client` and
//!   `drop_stale_tickets` snapshot/mutate under `clients`/`resume_tickets`, drop the guard, and
//!   then iterate panes.
//! - Never hold `config`, `engine`, `agent_defs`, or `program_defs` **write** locks while locking
//!   `pane.state`: `Daemon::apply_config` completes all `RwLock::write()` updates before calling
//!   `all_panes()` / locking `pane.state`. (Read guards on `config`/`agent_defs` may be taken
//!   briefly under `pane.state`, or cloned beforehand, and `config.read()` is never taken inside
//!   `pane.state` while a writer could wait on `pane.state` because writers never lock `pane.state`.)
//! - `just_exited`, `last_activity`, `layout`, and per-client metadata locks (`client.push_device`,
//!   `client.socket`, `client.peer_pid`, `client.plugin`, `client.principal`, `client.name`,
//!   `client.last_written`) are acquired independently without nesting into `pane.state`.
//!
//! ## 2. `Pusher` Internal Lock Hierarchy (`crate::push`)
//!
//! - Enqueue / management paths:
//!   `notified -> devices -> follows / unsaved_gone -> workers -> relay.sending (try_lock only) -> relay.inner`
//! - Relay worker delivery loop:
//!   `relay.sending -> devices -> follows` (never acquires `workers`, never acquires `relay.inner`
//!   while holding `relay.sending`).
//! - `Pusher::settle`: snapshots `Arc<RelayQueue>` handles under `workers`, drops `workers`, and
//!   then locks each `relay.sending`.
//! - `Daemon` dispatches `Pusher` notifications, reads, and Live Activity updates onto `push_pool`
//!   (never invoking `Pusher` network/disk paths synchronously while holding `pane.state` or
//!   `clients`), except `FollowAgent` which snapshots `ActivityState` under `pane.state` and submits
//!   to `push_pool`, awaiting completion only after releasing `pane.state`.
//!
//! ## 3. `Ext` & `Plugins` Lock Hierarchy (`daemon::ext`, `daemon::plugins`)
//!
//! - `ext.forward_events -> ext.forwards`
//! - `ext.registry -> ext.ports_joining`
//! - `ext.remote_ports`, `ext.widgets`, and `ext.pending` are acquired independently (never held across `pane.state`, `clients`, or `send_ext`).
//! - `plugins.config_edits`, `plugins.records`, `plugins.instances`, `plugins.processes`,
//!   `plugins.broken`, `plugins.stop_wake`, `Process::outbox`, and `Process::life` never acquire
//!   `pane.state` or `clients`.
//!
//! ## 4. PTY I/O & Leaf Synchronization Primitives
//!
//! - `ReaderGate::state` (with `ReaderGate::changed` condvar) and `ReadAhead::state` (with
//!   `ready`/`room` condvars) are leaf I/O synchronization locks; `quiesce_readers` checks
//!   `pane.state` and `pane.pipe.state` sequentially (never nested).
//! - `StateNotify::epoch` (`Daemon::state_notify`), `Daemon::shutdown_wake`,
//!   `Daemon::git_shutdown_tx`, `WorkerPool::state` (`crate::worker_pool`), and `Pane::clip_spool`
//!   are **strictly leaf locks**: no other lock may ever be acquired while holding any of them.

mod active_size;
mod agent_prompt;
mod agents;
pub mod clip;
mod dispatch;
pub mod ext;
mod focus;
mod idempotency;
mod launcher;
mod layouts;
mod monitor;
mod panes;
pub(crate) use panes::{CommitAction, CommitAndPasteOutcome};
mod persistence;
mod plugins;
mod share;
mod suspend;
mod terminal_attach;
mod todos;
mod undo;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[cfg(test)]
use crossbeam_channel::unbounded;
use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Condvar, Mutex, RwLock};

use thurm_config::{AgentDef, Config, EventHook, HookEvent, NoticeState, ProgramDef};
use thurm_proto::{
    AgentState, AgentStatus, CreatePane, Event, Layout, PROTOCOL_VERSION, PaneId, PaneInfo,
    PaneSize, ProgramRecord, Request, Response, ServerMessage, WaitCondition, WaitOutcome,
};
use thurm_term::{EngineConfig, MouseOutcome, TermEvent, Terminal};

use crate::agents::{AgentTracker, AiWant};
use crate::ai;
use crate::persist::{self, PaneSnapshot, SessionSnapshot, Store};
use crate::procinfo;
use crate::program_resume::{self, ProgramResumeState, ResumeExecSpec, TrustSubject, TrustVerdict};
use crate::pty::{self, Pty};
use crate::shell;
use crate::upgrade;
use crate::user_exec;
use crate::worker_pool::{PoolPermit, WorkerPool};

#[cfg(test)]
pub(crate) use agents::sweep_expired_agent_stream;
#[cfg(not(test))]
use agents::sweep_expired_agent_stream;
#[allow(unused_imports)]
pub(crate) use panes::interactive_qos;
#[allow(unused_imports)]
use panes::{
    claim_list, command_name, command_word, ensure_hooks, names_program, pane_title, read_groups,
    same_invocation, sanitize_size, shell_token, shell_took_the_terminal_back, spawn_writer,
    starts_command, update_carry, with_program_name,
};
#[allow(unused_imports)]
use persistence::{
    is_cli_executable, prune_old_files, resume_policy, write_temp_file, write_temp_file_with_caps,
};

/// Messages queued for a client before its subscriptions switch to re-sync (it stops getting
/// output and gets a fresh `Attach` once it caught up).
pub(super) const OUTPUT_BACKLOG: usize = 4096;
/// Bytes of output queued for a client before its subscriptions switch to re-sync (an
/// `Output` can be 256 KiB: counting messages alone let a stalled client pin a gigabyte).
pub(super) const OUTPUT_BACKLOG_BYTES: usize = 16 * 1024 * 1024;
/// Hard ceiling on non-output messages queued for a single client before evicting it.
pub(super) const MAX_CLIENT_NON_OUTPUT_BYTES: usize = 256 * 1024 * 1024;
/// Hard ceiling on non-output message count queued for a single client before evicting it.
pub(super) const MAX_CLIENT_NON_OUTPUT_MSGS: usize = 65_536;
/// Hard ceiling on total queued bytes (output + non-output) for a single client.
pub(super) const MAX_CLIENT_TOTAL_BYTES: usize = 256 * 1024 * 1024;
/// Default bounded capacity for droppable events per client before backpressure drops events
/// and emits [`Event::EventDropped`].
pub(super) const DEFAULT_MAX_QUEUED_EVENTS: usize = 4096;
/// Maximum queued bytes in a pane's PTY input outbox (`PtyOutbox`) before dropping excess.
pub(super) const MAX_PTY_OUTBOX_BYTES: usize = 16 * 1024 * 1024;

const CLIENT_HIGH_BURST_FRAMES: usize = 16;
const CLIENT_HIGH_BURST_BYTES: usize = 256 * 1024;
const CLIENT_NORMAL_BURST_FRAMES: usize = 8;
const CLIENT_NORMAL_BURST_BYTES: usize = 512 * 1024;
const CLIENT_BULK_BURST_BYTES: usize = 256 * 1024;

fn default_max_client_queue_bytes() -> (usize, usize) {
    match std::env::var("THURM_MAX_CLIENT_QUEUE_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        Some(n) => (n, n),
        None => (MAX_CLIENT_NON_OUTPUT_BYTES, MAX_CLIENT_TOTAL_BYTES),
    }
}
/// The most record bytes one [`Request::ResumeRecords`] answer holds: every pane's records
/// fit when a pane is named, a list of all panes past it is refused.
pub(super) const RESUME_LIST_BYTES: usize = 8 * 1024 * 1024;

/// PTY output read ahead of the parser. A macOS PTY buffers only a few KiB, so a program that
/// writes faster than we parse would stall on every chunk; with the read-ahead it keeps
/// writing while the parser catches up, and still blocks once this much is pending.
pub(super) const READ_AHEAD: usize = 8 * 1024 * 1024;
/// Low-watermark hysteresis for `ReadAhead` so `reader_loop` stays parked until unparsed
/// bytes drop to <= 2 MiB instead of bouncing around 8 MiB.
pub(super) const READ_AHEAD_LOW: usize = 2 * 1024 * 1024;
/// Read-ahead buffer capacity kept between bursts.
pub(super) const KEEP_BUFFER: usize = 256 * 1024;
/// Most output parsed (and forwarded) under one pane lock.
pub(super) const PARSE_SLICE: usize = 256 * 1024;
/// Minimum coalesced burst read target (above `codec::DEFLATE_MIN`) and max wait window.
pub(super) const COALESCE_MIN: usize = 4 * 1024;
pub(super) const COALESCE_WINDOW: Duration = Duration::from_millis(1);
/// A read this long after the previous one is interactive output (an echo), which the reader
/// parses itself instead of handing it to the parser thread; bulk output reads back to back.
pub(super) const QUIET: Duration = Duration::from_millis(2);

/// Screen lines the model reads for titles, requests and turn summaries.
pub(super) const AI_SCREEN_LINES: usize = 60;

/// Notifications program status reports may cause per pane within `PROGRAM_ALERT_WINDOW`.
pub(super) const PROGRAM_ALERTS: usize = 3;
pub(super) const PROGRAM_ALERT_WINDOW: Duration = Duration::from_secs(10);

/// How long before the daemon notices a SIGTERM a pane whose shell died still counts for the
/// session save. Quitting the app signals the daemon and the shells at once, and the reader
/// can see the shell go before the signal handler has run (and the main thread notices the
/// signal up to 100ms after that).
pub(super) const TEARDOWN_GRACE: Duration = Duration::from_millis(500);

/// Work for the on-device model (`[ai]`), done one at a time by `ai_worker`.
pub(super) enum AiJob {
    Title {
        pane: PaneId,
        agent: String,
        prompt: Option<String>,
        screen: String,
    },
    Status {
        pane: PaneId,
        hash: u64,
        agent: String,
        screen: String,
    },
    /// What the agent asks for (or, `done`, what its turn did), for `episode` of its status;
    /// then the notification that waited for it (title, body without the detail).
    Detail {
        pane: PaneId,
        episode: u64,
        done: bool,
        agent: String,
        hint: Option<String>,
        screen: String,
        notify: (String, String),
        sound: String,
        push_kind: Option<crate::push::NoticeKind>,
        escalated: bool,
        policy_rule: Option<String>,
    },
}

/// An event queued for broadcast, with optional push-relay metadata computed while the pane lock
/// was held (preserving pane-lock-before-client-lock order).
pub(super) struct Outgoing {
    event: Event,
    push_kind: Option<crate::push::NoticeKind>,
    shell_title: Option<String>,
    pane_uid: Option<String>,
    escalated: bool,
}

impl From<Event> for Outgoing {
    fn from(event: Event) -> Self {
        let escalated = matches!(
            &event,
            Event::NotifyPromptV2 {
                escalated: true,
                ..
            }
        );
        Self {
            event,
            push_kind: None,
            shell_title: None,
            pane_uid: None,
            escalated,
        }
    }
}

impl Outgoing {
    pub(super) fn pane_info(st: &mut PaneState) -> Self {
        st.last_broadcast_shell_title = st.shell_title.clone();
        Self {
            event: Event::PaneInfo(st.info.clone()),
            push_kind: None,
            shell_title: st.shell_title.clone(),
            pane_uid: st.uid.clone(),
            escalated: st.agent.is_permission_escalated(),
        }
    }

    pub(super) fn pane_titles(st: &mut PaneState) -> Self {
        st.last_broadcast_shell_title = st.shell_title.clone();
        Self {
            event: Event::PaneTitles(thurm_proto::PaneTitles::from_info(
                st.info.clone(),
                st.shell_title.clone(),
            )),
            push_kind: None,
            shell_title: None,
            pane_uid: st.uid.clone(),
            escalated: st.agent.is_permission_escalated(),
        }
    }
}

/// Most of an unterminated escape sequence (or UTF-8 character) kept to replay after an
/// in-place upgrade (see `PaneState::carry`).
pub(super) const MAX_CARRY: usize = 256 * 1024;

/// The most panes one `OwnPanes` or `DisownPanes` may name: a tab has a handful, and each one
/// costs a pane lock and a log line.
pub(super) const MAX_CLAIMED_PANES: usize = 1024;

/// Stops every pane's reader between two reads, for an in-place upgrade: what the old image
/// read is then parsed (and serialized) completely, and the rest stays in the kernel for the
/// new image.
pub struct ReaderGate {
    paused: AtomicBool,
    /// Readable while paused, so readers blocked in `poll` wake up.
    wake_r: std::os::fd::OwnedFd,
    wake_w: std::os::fd::OwnedFd,
    state: Mutex<GateState>,
    changed: parking_lot::Condvar,
}

#[derive(Default)]
struct GateState {
    readers: usize,
    parked: usize,
}

impl ReaderGate {
    pub(super) fn new() -> std::io::Result<ReaderGate> {
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for fd in fds {
            pty::set_cloexec(fd, true)?;
            unsafe {
                libc::fcntl(
                    fd,
                    libc::F_SETFL,
                    libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK,
                )
            };
        }
        Ok(ReaderGate {
            paused: AtomicBool::new(false),
            wake_r: unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) },
            wake_w: unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) },
            state: Mutex::new(GateState::default()),
            changed: parking_lot::Condvar::new(),
        })
    }

    pub(super) fn wake_fd(&self) -> RawFd {
        use std::os::fd::AsRawFd;
        self.wake_r.as_raw_fd()
    }

    /// A reader starts (`leave` when it ends).
    pub(super) fn enter(&self) {
        self.state.lock().readers += 1;
    }

    pub(super) fn leave(&self) {
        self.state.lock().readers -= 1;
        self.changed.notify_all();
    }

    /// Called by a reader before each read: waits while the gate is closed.
    pub(super) fn park_if_paused(&self) {
        if !self.paused.load(Ordering::Acquire) {
            return;
        }
        let mut st = self.state.lock();
        st.parked += 1;
        self.changed.notify_all();
        while self.paused.load(Ordering::Acquire) {
            self.changed.wait(&mut st);
        }
        st.parked -= 1;
    }

    /// Closes the gate; true once every reader is parked, false after `timeout`.
    pub(super) fn pause(&self, timeout: Duration) -> bool {
        use std::os::fd::AsRawFd;
        self.paused.store(true, Ordering::Release);
        unsafe { libc::write(self.wake_w.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock();
        while st.parked < st.readers {
            if self.changed.wait_until(&mut st, deadline).timed_out() {
                return st.parked >= st.readers;
            }
        }
        true
    }

    pub(super) fn resume(&self) {
        use std::os::fd::AsRawFd;
        let _st = self.state.lock();
        self.paused.store(false, Ordering::Release);
        let mut buf = [0u8; 64];
        while unsafe { libc::read(self.wake_r.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0
        {
        }
        self.changed.notify_all();
    }
}

/// Bytes read from a pane's PTY that its parser hasn't taken yet.
#[derive(Default)]
pub(super) struct ReadAhead {
    pub(super) state: Mutex<ReadAheadState>,
    /// The parser has data (or EOF) waiting.
    pub(super) ready: parking_lot::Condvar,
    /// The reader has room again.
    pub(super) room: parking_lot::Condvar,
    /// Bytes currently swapped out into `parser_loop`'s active batch.
    pub(super) in_flight: AtomicUsize,
    /// Whether `reader_loop` is parked waiting for `READ_AHEAD_LOW`.
    pub(super) parked: AtomicBool,
}

#[derive(Default)]
pub(super) struct ReadAheadState {
    pub(super) data: Vec<u8>,
    /// The terminal's foreground process group when each part of `data` was read: from each
    /// offset on, until the next.
    pub(super) groups: Vec<(usize, Option<u32>)>,
    pub(super) eof: bool,
    /// The parser is working through a batch it took.
    pub(super) parsing: bool,
    pub(super) parked: bool,
}

impl ReadAhead {
    /// Returns whether `reader_loop` should park given `queued_len` plus in-flight bytes.
    pub(super) fn should_park_for_len(&self, queued_len: usize) -> bool {
        queued_len.saturating_add(self.in_flight.load(Ordering::Acquire)) >= READ_AHEAD
    }

    /// Unparks `reader_loop` under `self.state` once buffered plus remaining in-flight bytes
    /// fall to `<= READ_AHEAD_LOW`.
    pub(super) fn maybe_unpark_locked(
        &self,
        st: &mut ReadAheadState,
        in_flight_rem: usize,
    ) -> bool {
        if st.parked && st.data.len().saturating_add(in_flight_rem) <= READ_AHEAD_LOW {
            st.parked = false;
            self.parked.store(false, Ordering::Release);
            self.room.notify_one();
            true
        } else {
            false
        }
    }

    /// Subtracts `consumed` bytes from `in_flight` after a parse slice and unparks the reader
    /// once buffered plus remaining in-flight bytes fall to `<= READ_AHEAD_LOW`.
    pub(super) fn finish_slice(&self, consumed: usize) -> usize {
        let prev = self
            .in_flight
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some(cur.saturating_sub(consumed))
            })
            .unwrap_or(0);
        let rem = prev.saturating_sub(consumed);
        if self.parked.load(Ordering::Acquire) && rem <= READ_AHEAD_LOW {
            let mut st = self.state.lock();
            self.maybe_unpark_locked(&mut st, rem);
        }
        rem
    }
}

/// Follows program reports (OSC 7501 status, OSC 7577 resume) through PTY reads, which split
/// them anywhere: a read with one is looked at behind PTY proxies, where the reporter runs.
pub(super) struct ReportScan {
    /// The report's OSC marker ([`ReportScan::STATUS`], [`ReportScan::RESUME`]).
    marker: &'static [u8],
    /// The last read's last bytes: the start of a marker the next read may finish.
    tail: Vec<u8>,
    /// Inside a report: its end is still to come.
    open: bool,
    /// The last read ended on the ESC of a report's ST (`ESC \`): the report is complete (and
    /// parsed) on the next read, with the backslash, so that read counts as the report's too.
    esc_pending: bool,
}

impl ReportScan {
    const STATUS: &[u8] = b"]7501;";
    const RESUME: &[u8] = b"]7577;";

    pub(super) fn new(marker: &'static [u8]) -> Self {
        Self {
            marker,
            tail: Vec::new(),
            open: false,
            esc_pending: false,
        }
    }

    /// Whether this read has a part of a report from its marker on.
    pub(super) fn read(&mut self, data: &[u8]) -> bool {
        let mut touched = self.open || (self.esc_pending && !data.is_empty());
        if !data.is_empty() {
            self.esc_pending = false;
        }
        let mut at = 0;
        let mut joined = std::mem::take(&mut self.tail);
        let kept = joined.len();
        joined.extend_from_slice(&data[..data.len().min(self.marker.len() - 1)]);
        if let Some(i) = memchr::memmem::find(&joined, self.marker) {
            // Too short to hold a marker on either side: it spans the two reads.
            touched = true;
            self.open = true;
            at = i + self.marker.len() - kept;
        }
        loop {
            if self.open {
                // A report has neither ESC nor BEL: the first one ends it.
                let Some(i) = memchr::memchr2(0x1b, 0x07, &data[at..]) else {
                    break;
                };
                self.open = false;
                // An ESC as the read's last byte: its backslash, and so the report's end, is
                // in the next read.
                self.esc_pending = data[at + i] == 0x1b && at + i + 1 == data.len();
                at += i + 1;
            }
            let Some(i) = memchr::memmem::find(&data[at..], self.marker) else {
                break;
            };
            touched = true;
            self.open = true;
            at += i + self.marker.len();
        }
        let keep = self.marker.len() - 1;
        self.tail = if data.len() >= keep {
            data[data.len() - keep..].to_vec()
        } else {
            joined[joined.len().saturating_sub(keep)..].to_vec()
        };
        touched
    }
}

/// A client subscribed to a pane's output.
#[derive(Default)]
pub struct Subscriber {
    pub(super) state: SubState,
    pub(super) pending_size_owner: bool,
}

#[derive(Default)]
pub(super) enum SubState {
    #[default]
    Active,
    /// Fell behind (or resized mid-attach): waiting to be re-attached.
    Resync,
    /// Snapshot captured under `pane.state`; serializing off-lock while buffering live output.
    Attaching {
        generation: u64,
        pending: VecDeque<Vec<u8>>,
        pending_bytes: usize,
    },
}

pub(super) struct AttachTarget {
    pub(super) client: Arc<Client>,
    pub(super) generation: u64,
    pub(super) send_size_owner: bool,
}

pub(super) struct PendingAttach {
    pub(super) pane: Arc<Pane>,
    pub(super) snap: thurm_term::AttachSnapshot,
    pub(super) carry: Vec<u8>,
    pub(super) size: PaneSize,
    pub(super) attach_seq: u64,
    pub(super) targets: Vec<AttachTarget>,
}

impl PendingAttach {
    /// Serializes `self.snap` completely off `pane.state`, then briefly re-acquires `pane.state`
    /// to deliver `Event::Attach` (or `Event::AttachChunk`s) plus any output buffered while
    /// serializing, discarding targets whose generation changed (e.g. `Unsubscribe`, `Resize`, or
    /// `pending` overflow). If a target was bumped to `Resync` by a concurrent `Resize`, retries
    /// up to a small bounded number of attempts so `Subscribe` returns with an up-to-date attach.
    pub(super) fn commit(self) {
        self.commit_with_hook(|_| {});
    }

    pub(super) fn commit_with_hook(self, mut after_serialize: impl FnMut(usize)) {
        let mut current = self;
        for attempt in 0..4usize {
            let max_snap_bytes =
                thurm_proto::codec::MAX_ATTACH_BYTES.saturating_sub(current.carry.len());
            let mut need_owner = false;
            let mut need_share = false;
            for t in &current.targets {
                if t.client.is_share_or_pending() {
                    need_share = true;
                } else {
                    need_owner = true;
                }
            }
            let (mut owner_state, mut share_state) =
                current
                    .snap
                    .serialize_for_targets(max_snap_bytes, need_owner, need_share);
            if let Some(ref mut s) = owner_state {
                s.extend_from_slice(&current.carry);
            }
            if let Some(ref mut s) = share_state {
                s.extend_from_slice(&current.carry);
            }
            after_serialize(attempt);
            let mut st = current.pane.state.lock();
            if st.is_hidden() {
                return;
            }
            let mut retry = Vec::new();
            for target in current.targets {
                let client = target.client;
                let retry_target = {
                    let _share_guard = client.share_transition_lock.lock();
                    if client.gone.load(Ordering::Acquire)
                        || !client.share_permits_pane_cached(current.pane.id)
                    {
                        st.subscribers.remove(&client.id);
                        continue;
                    }
                    let is_share = client.is_share_or_pending();
                    let Some(sub) = st.subscribers.get_mut(&client.id) else {
                        continue;
                    };
                    'arm: {
                        match &mut sub.state {
                            SubState::Attaching {
                                generation,
                                pending,
                                ..
                            } if *generation == target.generation => {
                                let attach_bytes = if is_share {
                                    // Fail closed: never deliver an owner snapshot to a share client,
                                    // even if its share flag flipped after serialization.
                                    share_state.as_deref()
                                } else {
                                    owner_state.as_deref()
                                };
                                let Some(bytes) = attach_bytes else {
                                    // Role changed during off-lock serialization and the matching
                                    // variant was not prepared: keep state in Resync and retry with a
                                    // fresh snapshot before going Active or consuming buffered output.
                                    let emit_size_owner =
                                        target.send_size_owner || sub.pending_size_owner;
                                    sub.state = SubState::Resync;
                                    break 'arm (attempt < 3 && client.caught_up())
                                        .then_some(emit_size_owner);
                                };
                                let buffered = std::mem::take(pending);
                                let emit_size_owner = std::mem::take(&mut sub.pending_size_owner);
                                sub.state = SubState::Active;
                                Daemon::send_attach_event(
                                    &client,
                                    current.pane.id,
                                    current.size,
                                    bytes.to_vec(),
                                );
                                if client.delta_attach.load(Ordering::Relaxed) {
                                    client.send(ServerMessage::Event(Event::AttachDelta {
                                        pane: current.pane.id,
                                        seq: current.attach_seq,
                                        data: Vec::new(),
                                    }));
                                }
                                if emit_size_owner && client.pane_owner.load(Ordering::Relaxed) {
                                    client.send(ServerMessage::Event(Event::SizeOwner {
                                        pane: current.pane.id,
                                        yours: st.size_owner == Some(client.id),
                                    }));
                                }
                                for chunk in buffered {
                                    client.send(ServerMessage::Event(Event::Output {
                                        pane: current.pane.id,
                                        data: chunk,
                                    }));
                                }
                                None
                            }
                            SubState::Resync
                                if attempt < 3
                                    && (target.send_size_owner || sub.pending_size_owner)
                                    && client.caught_up() =>
                            {
                                Some(target.send_size_owner || sub.pending_size_owner)
                            }
                            _ => None,
                        }
                    }
                };
                if let Some(emit_size_owner) = retry_target {
                    retry.push((client, emit_size_owner));
                }
            }
            if retry.is_empty() {
                return;
            }
            let Some(next) = st.prepare_attach(&current.pane, retry) else {
                return;
            };
            drop(st);
            current = next;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lane {
    High,
    Normal,
    Bulk,
}

#[derive(Default)]
pub(super) struct ActivePanes {
    focused: Option<PaneId>,
    owned: HashSet<PaneId>,
    attached: HashSet<PaneId>,
    subscribed: HashSet<PaneId>,
}

struct QueuedMsg {
    msg: ServerMessage,
    is_output: bool,
    is_droppable_event: bool,
    weight: usize,
    bulk_pane: Option<PaneId>,
}

#[derive(Default)]
struct SendLanes {
    high: VecDeque<QueuedMsg>,
    normal: VecDeque<QueuedMsg>,
    bulk: VecDeque<QueuedMsg>,
    bulk_pane_counts: HashMap<PaneId, usize>,
    output_bytes: usize,
    output_msgs: usize,
    non_output_bytes: usize,
    non_output_msgs: usize,
    queued_droppable_events: usize,
    dropped_events: u64,
    has_queued_event_dropped: bool,
    high_run_frames: usize,
    high_run_bytes: usize,
    normal_run_frames: usize,
    normal_run_bytes: usize,
    bulk_run_bytes: usize,
    closed: bool,
}

impl SendLanes {
    fn is_empty(&self) -> bool {
        self.high.is_empty() && self.normal.is_empty() && self.bulk.is_empty()
    }

    fn clear_all(&mut self) -> Vec<QueuedMsg> {
        let mut drained = Vec::with_capacity(self.high.len() + self.normal.len() + self.bulk.len());
        drained.extend(self.high.drain(..));
        drained.extend(self.normal.drain(..));
        drained.extend(self.bulk.drain(..));
        self.bulk_pane_counts.clear();
        self.output_bytes = 0;
        self.output_msgs = 0;
        self.non_output_bytes = 0;
        self.non_output_msgs = 0;
        self.queued_droppable_events = 0;
        self.dropped_events = 0;
        self.has_queued_event_dropped = false;
        self.high_run_frames = 0;
        self.high_run_bytes = 0;
        self.normal_run_frames = 0;
        self.normal_run_bytes = 0;
        self.bulk_run_bytes = 0;
        self.closed = true;
        drained
    }

    fn push(&mut self, mut lane: Lane, item: QueuedMsg) {
        let pane_in_bulk = stream_pane_id(&item.msg);
        if lane == Lane::Normal
            && let Some(pane) = pane_in_bulk
            && self.bulk_pane_counts.get(&pane).copied().unwrap_or(0) > 0
        {
            lane = Lane::Bulk;
        }
        if item.is_output {
            self.output_bytes = self.output_bytes.saturating_add(item.weight);
            self.output_msgs = self.output_msgs.saturating_add(1);
        } else {
            self.non_output_bytes = self.non_output_bytes.saturating_add(item.weight);
            self.non_output_msgs = self.non_output_msgs.saturating_add(1);
        }
        if item.is_droppable_event {
            self.queued_droppable_events = self.queued_droppable_events.saturating_add(1);
        }
        match lane {
            Lane::High => self.high.push_back(item),
            Lane::Normal => self.normal.push_back(item),
            Lane::Bulk => {
                let mut item = item;
                if let Some(pane) = pane_in_bulk {
                    *self.bulk_pane_counts.entry(pane).or_insert(0) += 1;
                    item.bulk_pane = Some(pane);
                }
                self.bulk.push_back(item);
            }
        }
    }

    /// Removes any still-queued `Event::PaneClosed` for `panes` before an `UndoClose` reply
    /// leaves on `Lane::High`, returning `(removed_non_output_msgs, removed_non_output_bytes)`.
    fn cancel_pane_closed(&mut self, panes: &HashSet<PaneId>) -> (usize, usize) {
        let mut removed_msgs = 0usize;
        let mut removed_bytes = 0usize;
        let mut prune = |queue: &mut VecDeque<QueuedMsg>| {
            let mut i = 0;
            while i < queue.len() {
                let is_match = matches!(
                    &queue[i].msg,
                    ServerMessage::Event(Event::PaneClosed { pane }) if panes.contains(pane)
                );
                if !is_match {
                    i += 1;
                    continue;
                }
                if let Some(item) = queue.remove(i) {
                    if item.is_output {
                        self.output_bytes = self.output_bytes.saturating_sub(item.weight);
                        self.output_msgs = self.output_msgs.saturating_sub(1);
                    } else {
                        self.non_output_bytes = self.non_output_bytes.saturating_sub(item.weight);
                        self.non_output_msgs = self.non_output_msgs.saturating_sub(1);
                        removed_msgs += 1;
                        removed_bytes = removed_bytes.saturating_add(item.weight);
                    }
                    if item.is_droppable_event {
                        self.queued_droppable_events =
                            self.queued_droppable_events.saturating_sub(1);
                    }
                    if let Some(p) = item.bulk_pane
                        && let Some(count) = self.bulk_pane_counts.get_mut(&p)
                    {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            self.bulk_pane_counts.remove(&p);
                        }
                    }
                }
            }
        };
        prune(&mut self.normal);
        prune(&mut self.bulk);
        (removed_msgs, removed_bytes)
    }

    fn next_lane(&self) -> Option<Lane> {
        let has_high = !self.high.is_empty();
        let has_normal = !self.normal.is_empty();
        let has_bulk = !self.bulk.is_empty();
        if has_high
            && ((!has_normal && !has_bulk)
                || (self.high_run_frames < CLIENT_HIGH_BURST_FRAMES
                    && self.high_run_bytes < CLIENT_HIGH_BURST_BYTES))
        {
            Some(Lane::High)
        } else if has_normal
            && (!has_bulk
                || (self.normal_run_frames < CLIENT_NORMAL_BURST_FRAMES
                    && self.normal_run_bytes < CLIENT_NORMAL_BURST_BYTES))
        {
            Some(Lane::Normal)
        } else if has_bulk {
            Some(Lane::Bulk)
        } else {
            None
        }
    }

    fn pop_next_tracked(&mut self) -> Option<(Lane, usize, ServerMessage)> {
        let lane = self.next_lane()?;
        let has_high = !self.high.is_empty();
        let has_normal = !self.normal.is_empty();
        let has_bulk = !self.bulk.is_empty();
        let item = match lane {
            Lane::High => {
                let has_other = has_normal || has_bulk;
                let item = self.high.pop_front()?;
                if has_other {
                    self.high_run_frames += 1;
                    self.high_run_bytes += item.weight;
                } else {
                    self.high_run_frames = 0;
                    self.high_run_bytes = 0;
                }
                item
            }
            Lane::Normal => {
                let item = self.normal.pop_front()?;
                if !has_bulk && !has_high {
                    self.high_run_frames = 0;
                    self.high_run_bytes = 0;
                    self.normal_run_frames = 0;
                    self.normal_run_bytes = 0;
                } else {
                    self.normal_run_frames += 1;
                    self.normal_run_bytes += item.weight;
                    if !has_bulk
                        && (self.normal.is_empty()
                            || self.normal_run_frames >= CLIENT_NORMAL_BURST_FRAMES
                            || self.normal_run_bytes >= CLIENT_NORMAL_BURST_BYTES)
                    {
                        self.high_run_frames = 0;
                        self.high_run_bytes = 0;
                        self.normal_run_frames = 0;
                        self.normal_run_bytes = 0;
                    }
                }
                item
            }
            Lane::Bulk => {
                let item = self.bulk.pop_front()?;
                self.bulk_run_bytes += item.weight;
                if self.bulk.is_empty()
                    || self.bulk_run_bytes >= CLIENT_BULK_BURST_BYTES
                    || !self.high.is_empty()
                    || !self.normal.is_empty()
                {
                    self.high_run_frames = 0;
                    self.high_run_bytes = 0;
                    self.normal_run_frames = 0;
                    self.normal_run_bytes = 0;
                    self.bulk_run_bytes = 0;
                }
                item
            }
        };

        let weight = item.weight;
        if item.is_output {
            self.output_bytes = self.output_bytes.saturating_sub(weight);
            self.output_msgs = self.output_msgs.saturating_sub(1);
        } else {
            self.non_output_bytes = self.non_output_bytes.saturating_sub(weight);
            self.non_output_msgs = self.non_output_msgs.saturating_sub(1);
        }
        if item.is_droppable_event {
            self.queued_droppable_events = self.queued_droppable_events.saturating_sub(1);
        }
        if matches!(item.msg, ServerMessage::Event(Event::EventDropped { .. })) {
            self.has_queued_event_dropped = false;
        }
        if let Some(pane) = item.bulk_pane
            && let Some(count) = self.bulk_pane_counts.get_mut(&pane)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.bulk_pane_counts.remove(&pane);
            }
        }
        Some((lane, weight, item.msg))
    }
}

const EVENT_DROPPED_WEIGHT: usize = 256;

pub(super) struct ClientSendQueue {
    lanes: Mutex<SendLanes>,
    cv: Condvar,
    non_output_queued: Arc<AtomicUsize>,
    non_output_msgs: Arc<AtomicUsize>,
    unflushed: Arc<AtomicUsize>,
    max_queued_events: Arc<AtomicUsize>,
    supports_event_dropped: AtomicBool,
    #[cfg(test)]
    test_paused_flag: AtomicBool,
    #[cfg(test)]
    test_paused: (Mutex<bool>, Condvar),
}

impl ClientSendQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            lanes: Mutex::new(SendLanes::default()),
            cv: Condvar::new(),
            non_output_queued: Arc::new(AtomicUsize::new(0)),
            non_output_msgs: Arc::new(AtomicUsize::new(0)),
            unflushed: Arc::new(AtomicUsize::new(0)),
            max_queued_events: Arc::new(AtomicUsize::new(DEFAULT_MAX_QUEUED_EVENTS)),
            supports_event_dropped: AtomicBool::new(false),
            #[cfg(test)]
            test_paused_flag: AtomicBool::new(false),
            #[cfg(test)]
            test_paused: (Mutex::new(false), Condvar::new()),
        })
    }

    fn enqueue_dropped_locked(&self, lanes: &mut SendLanes) {
        if lanes.has_queued_event_dropped {
            return;
        }
        if !self.supports_event_dropped.load(Ordering::Acquire) {
            lanes.dropped_events = 0;
            return;
        }
        let count = std::mem::take(&mut lanes.dropped_events);
        if count == 0 {
            return;
        }
        self.non_output_queued
            .fetch_add(EVENT_DROPPED_WEIGHT, Ordering::Relaxed);
        self.non_output_msgs.fetch_add(1, Ordering::Relaxed);
        self.unflushed.fetch_add(1, Ordering::AcqRel);
        lanes.has_queued_event_dropped = true;
        lanes.push(
            Lane::Normal,
            QueuedMsg {
                msg: ServerMessage::Event(Event::EventDropped { count }),
                is_output: false,
                is_droppable_event: false,
                weight: EVENT_DROPPED_WEIGHT,
                bulk_pane: None,
            },
        );
    }

    fn pop_next_tracked(&self, lanes: &mut SendLanes) -> Option<(Lane, usize, ServerMessage)> {
        let popped = lanes.pop_next_tracked();
        if popped.is_some() {
            if lanes.dropped_events > 0
                && lanes.queued_droppable_events == 0
                && !lanes.has_queued_event_dropped
            {
                self.enqueue_dropped_locked(lanes);
            }
            return popped;
        }
        if lanes.dropped_events > 0 && !lanes.has_queued_event_dropped {
            self.enqueue_dropped_locked(lanes);
            return lanes.pop_next_tracked();
        }
        None
    }

    #[cfg(test)]
    fn wait_while_paused(&self, lanes: &mut parking_lot::MutexGuard<'_, SendLanes>) {
        if !self.test_paused_flag.load(Ordering::Acquire) {
            return;
        }
        parking_lot::MutexGuard::unlocked(lanes, || {
            let mut paused = self.test_paused.0.lock();
            while *paused {
                self.test_paused.1.wait(&mut paused);
            }
        });
    }

    fn close_graceful(&self) {
        let mut lanes = self.lanes.lock();
        lanes.closed = true;
        self.cv.notify_all();
    }

    fn close(&self) -> Vec<QueuedMsg> {
        let mut lanes = self.lanes.lock();
        let drained = lanes.clear_all();
        self.cv.notify_all();
        drained
    }
}

pub struct ClientReceiver {
    queue: Arc<ClientSendQueue>,
}

#[derive(Debug)]
pub struct RecvError;

impl std::fmt::Display for RecvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("receiving on a closed channel")
    }
}

impl std::error::Error for RecvError {}

#[cfg(test)]
#[derive(Debug)]
pub enum TryRecvError {
    Empty,
    Disconnected,
}

#[cfg(test)]
impl std::fmt::Display for TryRecvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("channel is empty"),
            Self::Disconnected => f.write_str("receiving on a closed channel"),
        }
    }
}

#[cfg(test)]
impl std::error::Error for TryRecvError {}

#[cfg(test)]
#[derive(Debug)]
pub enum RecvTimeoutError {
    Timeout,
    Disconnected,
}

#[cfg(test)]
impl std::fmt::Display for RecvTimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => f.write_str("timed out waiting on channel"),
            Self::Disconnected => f.write_str("receiving on a closed channel"),
        }
    }
}

#[cfg(test)]
impl std::error::Error for RecvTimeoutError {}

impl ClientReceiver {
    pub fn recv(&self) -> Result<ServerMessage, RecvError> {
        let mut lanes = self.queue.lanes.lock();
        loop {
            if let Some((_, _, msg)) = self.queue.pop_next_tracked(&mut lanes) {
                return Ok(msg);
            }
            if lanes.closed {
                return Err(RecvError);
            }
            self.queue.cv.wait(&mut lanes);
        }
    }

    #[cfg(test)]
    pub fn recv_timeout(&self, timeout: Duration) -> Result<ServerMessage, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut lanes = self.queue.lanes.lock();
        loop {
            if let Some((_, _, msg)) = self.queue.pop_next_tracked(&mut lanes) {
                return Ok(msg);
            }
            if lanes.closed {
                return Err(RecvTimeoutError::Disconnected);
            }
            if self.queue.cv.wait_until(&mut lanes, deadline).timed_out()
                && lanes.is_empty()
                && lanes.dropped_events == 0
            {
                return if lanes.closed {
                    Err(RecvTimeoutError::Disconnected)
                } else {
                    Err(RecvTimeoutError::Timeout)
                };
            }
        }
    }

    #[cfg(test)]
    pub fn try_recv(&self) -> Result<ServerMessage, TryRecvError> {
        let mut lanes = self.queue.lanes.lock();
        if let Some((_, _, msg)) = self.queue.pop_next_tracked(&mut lanes) {
            return Ok(msg);
        }
        if lanes.closed {
            Err(TryRecvError::Disconnected)
        } else {
            Err(TryRecvError::Empty)
        }
    }

    /// Blocks for at least one message, then pops up to `max` messages total in priority order,
    /// capping `Lane::Bulk` bytes per batch at `~CLIENT_BULK_BURST_BYTES` (allowing at least the
    /// first `Bulk` item so oversized single frames still make progress).
    pub fn pop_batch(&self, out: &mut Vec<ServerMessage>, max: usize) -> bool {
        out.clear();
        let mut lanes = self.queue.lanes.lock();
        loop {
            #[cfg(test)]
            self.queue.wait_while_paused(&mut lanes);
            if let Some((lane, weight, first)) = self.queue.pop_next_tracked(&mut lanes) {
                let mut bulk_bytes = if lane == Lane::Bulk { weight } else { 0 };
                out.push(first);
                while out.len() < max
                    && !(bulk_bytes >= CLIENT_BULK_BURST_BYTES
                        && lanes.next_lane() == Some(Lane::Bulk))
                    && let Some((lane, weight, next)) = self.queue.pop_next_tracked(&mut lanes)
                {
                    if lane == Lane::Bulk {
                        bulk_bytes = bulk_bytes.saturating_add(weight);
                    }
                    out.push(next);
                }
                return true;
            }
            if lanes.closed {
                return false;
            }
            self.queue.cv.wait(&mut lanes);
        }
    }
}

impl Iterator for ClientReceiver {
    type Item = ServerMessage;

    fn next(&mut self) -> Option<Self::Item> {
        self.recv().ok()
    }
}

impl Drop for ClientReceiver {
    fn drop(&mut self) {
        let drained = self.queue.close();
        drop(drained);
    }
}

/// Handle to an active remote transport stream, stored on [`Client`] so slow-reader eviction,
/// share revocation, and `RevokePhone` shut down every remote transport through one owner while
/// keeping [`Client::socket`] strictly for local OS Unix peers.
pub enum RemoteStreamHandle {
    WireGuard(thurm_wg::WgTcpStream),
    Iroh(thurm_iroh::IrohStream),
}

impl RemoteStreamHandle {
    pub fn shutdown(&self, how: std::net::Shutdown) -> std::io::Result<()> {
        match self {
            Self::WireGuard(s) => s.shutdown(how),
            Self::Iroh(s) => s.shutdown(how),
        }
    }
}

pub struct Client {
    pub id: u64,
    pub(super) queue: Arc<ClientSendQueue>,
    pub ui: AtomicBool,
    /// Passive remote monitor tunnel ([`thurm_proto::CAP_PASSIVE_UI`]): receives UI events
    /// (`PaneInfo`, `Notify`, `ClipboardStore`, `PortsChanged`, etc.) without owning layouts.
    pub passive_ui: AtomicBool,
    /// Whether an active desktop UI currently has at least one regular open window
    /// ([`thurm_proto::CAP_UI_WINDOW`]). Defaults to `true` for older desktop clients.
    pub ui_window: AtomicBool,
    /// The iOS app ([`thurm_proto::CAP_MOBILE`]).
    pub mobile: AtomicBool,
    /// The push device the iOS app registered over this connection: while it is connected,
    /// that phone hears notices live instead of on its lock screen.
    pub push_device: Mutex<Option<String>>,
    /// The connection, to drop it from outside its reader (a revoked phone).
    /// Strictly local OS Unix peers; never populated for WireGuard or Iroh streams.
    pub socket: Mutex<Option<std::os::unix::net::UnixStream>>,
    /// The remote transport stream (WireGuard or Iroh), to drop from outside its reader.
    pub remote_stream: Mutex<Option<RemoteStreamHandle>>,
    /// Generation of the [`crate::iroh::IrohServer`] listener that accepted this Iroh client
    /// (`0` for non-Iroh clients). Used to sweep retired listeners without touching replacement
    /// listener sessions.
    pub iroh_generation: AtomicU64,
    /// The connecting process, for a local peer (see [`Client::is_local_cli`]).
    pub peer_pid: Mutex<Option<u32>>,
    /// Dropped by `RevokePhone`: it may no longer register for push or follow an agent.
    pub revoked: AtomicBool,
    /// Its panes follow the active client's size ([`thurm_proto::CAP_ACTIVE_SIZE`]).
    pub active_size: AtomicBool,
    /// Shows one pane at a time and holds the size of the one it shows
    /// ([`thurm_proto::CAP_PANE_PAGER`]).
    pub pane_pager: AtomicBool,
    /// Claims panes with `OwnPanes` and hears whose size they have
    /// ([`thurm_proto::CAP_PANE_OWNER`]).
    pub pane_owner: AtomicBool,
    /// `thurm events` ([`thurm_proto::CAP_STATE_EVENTS`]): gets every `PaneInfo`.
    pub state_events: AtomicBool,
    /// Accepts pane snapshots with activity times.
    pub agent_activity: AtomicBool,
    /// Accepts `PaneTitles` snapshots with preserved `shell_title` alongside `agent.topic`
    /// ([`thurm_proto::CAP_PANE_TITLES`]).
    pub pane_titles: AtomicBool,
    /// Accepts `PaneIdentity` snapshots with non-reused per-pane `uid` alongside `updated_at_ms`
    /// and `shell_title` ([`thurm_proto::CAP_PANE_UID`]).
    pub pane_uid: AtomicBool,
    /// Accepts `PaneStatus` snapshots with `status_since_ms` alongside `updated_at_ms`,
    /// `shell_title`, and optional per-pane `uid` ([`thurm_proto::CAP_AGENT_STATUS_SINCE`]).
    pub pane_status_since: AtomicBool,
    /// Accepts `Event::NotifyPrompt` (carrying optional verbatim permission request) in place of
    /// `Event::Notify` ([`thurm_proto::CAP_PENDING_PROMPT`]).
    pub pending_prompt: AtomicBool,
    /// Accepts [`Event::NotifyPromptV2`], [`Event::PolicyAuditAdded`], and policy audit RPCs
    /// ([`thurm_proto::CAP_AGENT_POLICY`]).
    pub agent_policy: AtomicBool,
    /// Accepts [`Event::AgentStream`] deltas for panes subscribed via `SubscribeAgent`
    /// ([`thurm_proto::CAP_AGENT_STREAM`]).
    pub agent_stream: AtomicBool,
    /// Accepts sequence-numbered delta attach replays ([`thurm_proto::CAP_DELTA_ATTACH`]).
    pub delta_attach: AtomicBool,
    /// A UI that carries out the newer UI commands ([`thurm_proto::CAP_UI_LAYOUT`]).
    pub ui_layout: AtomicBool,
    /// A UI that gathers agents into a wall ([`thurm_proto::CAP_AGENT_WALL`]).
    pub agent_wall: AtomicBool,
    /// A UI that floats panes ([`thurm_proto::CAP_FLOATING`]).
    pub floating: AtomicBool,
    /// A UI that opens new floating panes ([`thurm_proto::CAP_FLOATING_NEW`]).
    pub floating_new: AtomicBool,
    /// A UI that places floating panes ([`thurm_proto::CAP_FLOATING_PLACE`]).
    pub floating_place: AtomicBool,
    /// A UI that minimizes floating panes ([`thurm_proto::CAP_FLOATING_MINIMIZE`]).
    pub floating_minimize: AtomicBool,
    /// Uses the extension API and hears its notices ([`thurm_proto::CAP_EXT`]).
    pub ext: AtomicBool,
    /// Shows what plugins ask the user ([`thurm_proto::CAP_EXT_UI`]).
    pub ext_ui: AtomicBool,
    /// True only when the peer executable was positively verified against this daemon's app
    /// bundle (`ext::peer_is_verified_bundle_app`), never via `THURM_TRUST_UI_CLIENTS=1`.
    pub verified_local_app: AtomicBool,
    /// Opens forwards for plugins and reports its own ([`thurm_proto::CAP_EXT_FORWARDS`]).
    pub ext_forwards: AtomicBool,
    /// Trusted remote desktop UI opted into remote extension actions and UI prompts
    /// ([`thurm_proto::CAP_REMOTE_EXT_UI`]).
    pub remote_ext_ui: AtomicBool,
    /// When this remote desktop app last sent pane input, on the daemon's `remote_ui_uses`
    /// clock (0: never): among several, the one the user is at.
    pub(super) remote_ui_used: AtomicU64,
    /// Trusted client opted into declarative widget action invocations and live widget notices
    /// ([`thurm_proto::CAP_WIDGET_ACTIONS`]).
    pub widget_actions: AtomicBool,
    /// Trusted mobile client opted into UI prompts and replies
    /// ([`thurm_proto::CAP_MOBILE_EXT_UI`]).
    pub mobile_ext_ui: AtomicBool,
    /// Trusted mobile client opted into port forwarding requests and reports
    /// ([`thurm_proto::CAP_MOBILE_EXT_FORWARDS`]).
    pub mobile_ext_forwards: AtomicBool,
    /// Hears which ports panes listen on ([`thurm_proto::CAP_PORT_EVENTS`]).
    pub port_events: AtomicBool,
    /// Hears v2 port events with wildcard reachability ([`thurm_proto::CAP_PORT_EVENTS_V2`]).
    pub port_events_v2: AtomicBool,
    /// Understands native todo checklists (`Event::TodoChanged`, `UiCommand::TodoInspector`,
    /// [`thurm_proto::CAP_TODO`]).
    pub todo: AtomicBool,
    /// Desktop UI capable of browser preview surfaces ([`thurm_proto::CAP_BROWSER`]).
    pub browser: AtomicBool,
    /// Desktop UI capable of `ui.open` with an `app` target ([`thurm_proto::CAP_EXT_OPEN_APP`]).
    pub ext_open_app: AtomicBool,
    /// Subscribed to synchronized host-book updates ([`thurm_proto::CAP_HOST_BOOK_SYNC`]).
    pub host_book_sync: AtomicBool,
    /// Tailnet caller is the tailnet's own owner (only set true by authenticated
    /// `thurm-tailnet` helper ingress; fails closed to `false`).
    pub tailnet_owner: AtomicBool,
    /// Desktop UI capable of Neovim layout sync commands ([`thurm_proto::CAP_NVIM_LAYOUT`]).
    pub nvim_layout: AtomicBool,
    /// Client supports `thurm-nvim` session registration / split & open routing
    /// ([`thurm_proto::CAP_NVIM_OPEN`]).
    pub nvim_open: AtomicBool,
    /// Entered via tailnet share ingress (`share_id` present) and still awaiting
    /// [`Request::AuthenticateShare`].
    pub share_pending: AtomicBool,
    /// Authenticated ephemeral share guest session (`Request::AuthenticateShare` succeeded).
    pub share_authenticated: AtomicBool,
    /// Whether this share peer currently has keyboard/input control.
    pub share_interactive: AtomicBool,
    /// Client advertised [`thurm_proto::CAP_SHARE`].
    pub share_cap: AtomicBool,
    /// Client advertised [`thurm_proto::CAP_PRESENCE`].
    pub presence_cap: AtomicBool,
    /// Share ID expected from the tailnet ingress preamble before `AuthenticateShare`.
    pub expected_share_id: Mutex<Option<String>>,
    /// Active authenticated share ID for this connection.
    pub share_id: Mutex<Option<String>>,
    /// Active authenticated share scope for this connection.
    pub share_scope: Mutex<Option<thurm_proto::ShareScope>>,
    /// Wall-clock expiration timestamp (ms) for this share session.
    pub share_expires_at_ms: Mutex<Option<u64>>,
    /// Serializes share role publication (`authenticate_share`) with `PendingAttach::commit`
    /// scope/role checks and attach enqueueing. Never acquire `pane.state`, `panes`, `layout`,
    /// `clients`, `shares`, or `presence` while holding this lock.
    pub(super) share_transition_lock: Mutex<()>,
    /// Leaf-locked cache of pane IDs currently permitted for this share client.
    pub share_allowed_panes: Mutex<HashSet<PaneId>>,
    /// The plugin this client is the daemon's connection for.
    pub plugin: Mutex<Option<String>>,
    /// Immutable marker set at creation for one-shot script clients (`run_script`).
    /// Never cleared during teardown, so in-flight host calls cannot be reclassified as a named
    /// plugin even after the `Instance` record is removed.
    pub is_script: AtomicBool,
    /// Client advertised [`thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT`] and understands `plugin_block`
    /// layout nodes and floating plugin blocks.
    pub plugin_block_layout: AtomicBool,
    /// Client advertised [`thurm_proto::CAP_OPAQUE_LAYOUT_NODES`] and preserves unrecognized
    /// future layout nodes and `floating_order` references losslessly.
    pub opaque_layout_nodes: AtomicBool,
    /// Removed from the daemon: nothing it asks takes effect any more.
    pub gone: AtomicBool,
    /// Some while a request worker drains this connection's agent launches in order.
    pending_launches: Mutex<Option<VecDeque<(u64, Request, PoolPermit)>>>,
    /// Held while the client is taken out of the daemon, and while files are pasted for it
    /// (`paste_for`): a client that went away never has paths typed after it left. Its own, so
    /// one client's paste holds up no other's leaving; reentrant, as what a paste sets off may
    /// end a plugin's client on the same thread.
    pub exit: parking_lot::ReentrantMutex<()>,
    /// A remote client that takes deflated events ([`thurm_proto::CAP_DEFLATE`]). Shared with the
    /// client's writer thread, which encodes what it sends.
    pub deflate: Arc<AtomicBool>,
    /// A remote client supporting v2 compression ([`thurm_proto::CAP_DEFLATE_V2`]).
    pub deflate_v2: Arc<AtomicBool>,
    /// Who connected: a local peer, or a tailnet caller the Tailscale helper admitted.
    pub principal: Mutex<Option<thurm_proto::Principal>>,
    pub name: Mutex<String>,
    /// Output bytes queued (`Event::Output`, `Event::Attach`, `Event::AttachChunk`).
    pub queued: AtomicUsize,
    /// Output messages queued (`Event::Output`, `Event::Attach`, `Event::AttachChunk`).
    pub output_msgs: AtomicUsize,
    /// Non-output bytes queued (everything except `Output`/`Attach`/`AttachChunk`).
    pub non_output_queued: Arc<AtomicUsize>,
    /// Non-output messages queued.
    pub non_output_msgs: Arc<AtomicUsize>,
    /// Messages sent but not yet flushed to the socket; the writer subtracts them after a flush.
    pub unflushed: Arc<AtomicUsize>,
    /// When the socket last took bytes from the writer: a client it still takes output on is not
    /// gone, though it says nothing (see `mobile_silence`).
    pub last_written: Arc<Mutex<Instant>>,
    /// Answers clipboard tools' pastes ([`thurm_proto::CAP_CLIP_QUERY`]).
    pub clip_query: AtomicBool,
    /// Accepts spooled clipboard notifications and reads chunks via
    /// [`thurm_proto::Request::ClipboardReadChunk`] ([`thurm_proto::CAP_CLIP_SPOOL`]).
    pub clip_spool: AtomicBool,
    /// That client is this daemon's own app (see `ext::peer_is_our_app`), or a desktop app that
    /// came in over the tailnet through this daemon's own helper (see
    /// [`Client::came_through_tailnet_helper_with`]): asked before others.
    pub clip_verified: AtomicBool,
    /// Trusted mobile client opted into clipboard copies and queries
    /// ([`thurm_proto::CAP_MOBILE_CLIPBOARD`]).
    pub mobile_clipboard: AtomicBool,
    /// Clipboard bytes queued in `queue` (see [`clip::clip_weight`]); the writer subtracts what
    /// it wrote. Counted against the clipboard data the daemon holds at once.
    pub clip_queued: AtomicUsize,
    /// Set once when the client is evicted for exceeding its queue ceiling.
    pub evicted: AtomicBool,
    pub(super) active_panes: Mutex<ActivePanes>,
    max_non_output_bytes: AtomicUsize,
    max_total_bytes: AtomicUsize,
    max_queued_events: Arc<AtomicUsize>,
}

impl Client {
    pub(super) fn new_with_queue(id: u64, queue: Arc<ClientSendQueue>) -> Self {
        let (max_non_out, max_total) = default_max_client_queue_bytes();
        let non_output_queued = Arc::clone(&queue.non_output_queued);
        let non_output_msgs = Arc::clone(&queue.non_output_msgs);
        let unflushed = Arc::clone(&queue.unflushed);
        let max_queued_events = Arc::clone(&queue.max_queued_events);
        Self {
            id,
            queue,
            ui: AtomicBool::new(false),
            passive_ui: AtomicBool::new(false),
            ui_window: AtomicBool::new(true),
            mobile: AtomicBool::new(false),
            push_device: Mutex::new(None),
            socket: Mutex::new(None),
            remote_stream: Mutex::new(None),
            iroh_generation: AtomicU64::new(0),
            revoked: AtomicBool::new(false),
            active_size: AtomicBool::new(false),
            pane_pager: AtomicBool::new(false),
            pane_owner: AtomicBool::new(false),
            state_events: AtomicBool::new(false),
            agent_activity: AtomicBool::new(false),
            pane_titles: AtomicBool::new(false),
            pane_uid: AtomicBool::new(false),
            pane_status_since: AtomicBool::new(false),
            pending_prompt: AtomicBool::new(false),
            agent_policy: AtomicBool::new(false),
            agent_stream: AtomicBool::new(false),
            delta_attach: AtomicBool::new(false),
            ui_layout: AtomicBool::new(false),
            agent_wall: AtomicBool::new(false),
            floating: AtomicBool::new(false),
            floating_new: AtomicBool::new(false),
            floating_place: AtomicBool::new(false),
            floating_minimize: AtomicBool::new(false),
            ext: AtomicBool::new(false),
            ext_ui: AtomicBool::new(false),
            verified_local_app: AtomicBool::new(false),
            ext_forwards: AtomicBool::new(false),
            remote_ext_ui: AtomicBool::new(false),
            remote_ui_used: AtomicU64::new(0),
            widget_actions: AtomicBool::new(false),
            mobile_ext_ui: AtomicBool::new(false),
            mobile_ext_forwards: AtomicBool::new(false),
            port_events: AtomicBool::new(false),
            port_events_v2: AtomicBool::new(false),
            todo: AtomicBool::new(false),
            browser: AtomicBool::new(false),
            ext_open_app: AtomicBool::new(false),
            host_book_sync: AtomicBool::new(false),
            tailnet_owner: AtomicBool::new(false),
            nvim_layout: AtomicBool::new(false),
            nvim_open: AtomicBool::new(false),
            share_pending: AtomicBool::new(false),
            share_authenticated: AtomicBool::new(false),
            share_interactive: AtomicBool::new(false),
            share_cap: AtomicBool::new(false),
            presence_cap: AtomicBool::new(false),
            expected_share_id: Mutex::new(None),
            share_id: Mutex::new(None),
            share_scope: Mutex::new(None),
            share_expires_at_ms: Mutex::new(None),
            share_transition_lock: Mutex::new(()),
            share_allowed_panes: Mutex::new(HashSet::new()),
            plugin: Mutex::new(None),
            is_script: AtomicBool::new(false),
            plugin_block_layout: AtomicBool::new(false),
            opaque_layout_nodes: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            pending_launches: Mutex::new(None),
            exit: parking_lot::ReentrantMutex::new(()),
            deflate: Arc::new(AtomicBool::new(false)),
            deflate_v2: Arc::new(AtomicBool::new(false)),
            principal: Mutex::new(None),
            peer_pid: Mutex::new(None),
            name: Mutex::new(String::new()),
            queued: AtomicUsize::new(0),
            output_msgs: AtomicUsize::new(0),
            non_output_queued,
            non_output_msgs,
            unflushed,
            last_written: Arc::new(Mutex::new(Instant::now())),
            clip_query: AtomicBool::new(false),
            clip_spool: AtomicBool::new(false),
            clip_verified: AtomicBool::new(false),
            mobile_clipboard: AtomicBool::new(false),
            clip_queued: AtomicUsize::new(0),
            evicted: AtomicBool::new(false),
            active_panes: Mutex::new(ActivePanes::default()),
            max_non_output_bytes: AtomicUsize::new(max_non_out),
            max_total_bytes: AtomicUsize::new(max_total),
            max_queued_events,
        }
    }

    pub fn is_share_or_pending(&self) -> bool {
        self.share_pending.load(Ordering::Acquire) || self.share_authenticated.load(Ordering::Acquire)
    }

    pub fn is_share_authenticated(&self) -> bool {
        self.share_authenticated.load(Ordering::Acquire)
            && !self.share_pending.load(Ordering::Acquire)
    }

    pub fn share_is_interactive(&self) -> bool {
        self.share_interactive.load(Ordering::Acquire)
    }

    pub fn share_permits_pane_cached(&self, pane: PaneId) -> bool {
        if self.share_pending.load(Ordering::Acquire) {
            return false;
        }
        if !self.share_authenticated.load(Ordering::Acquire) {
            return true;
        }
        self.share_allowed_panes.lock().contains(&pane)
    }

    pub fn remove_share_allowed_pane(&self, pane: PaneId) {
        self.share_allowed_panes.lock().remove(&pane);
    }

    pub fn matches_share(&self, id: &str) -> bool {
        self.is_share_authenticated() && self.share_id.lock().as_deref() == Some(id)
    }

    pub fn is_workspace_share(&self) -> bool {
        self.is_share_authenticated()
            && matches!(
                *self.share_scope.lock(),
                Some(thurm_proto::ShareScope::Workspace(_))
            )
    }

    pub(super) fn is_layout_ui(&self) -> bool {
        !self.is_share_or_pending()
            && self.ui.load(Ordering::Relaxed)
            && !self.mobile.load(Ordering::Relaxed)
            && !self.passive_ui.load(Ordering::Relaxed)
            && self.ui_window.load(Ordering::Relaxed)
    }

    /// A trusted remote desktop app showing this host ([`thurm_proto::CAP_REMOTE_EXT_UI`]). It
    /// carries out UI commands only while no app on this machine has a window open.
    pub(super) fn is_remote_command_ui(&self) -> bool {
        !self.is_share_or_pending()
            && !self.gone.load(Ordering::Relaxed)
            && self.remote_ext_ui.load(Ordering::Relaxed)
    }

    pub fn total_queued_bytes(&self) -> usize {
        self.queued
            .load(Ordering::Relaxed)
            .saturating_add(self.non_output_queued.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    #[doc(hidden)]
    pub fn set_max_non_output_bytes(&self, bytes: usize) {
        self.max_non_output_bytes.store(bytes, Ordering::Relaxed);
        self.max_total_bytes.store(bytes, Ordering::Relaxed);
    }

    pub fn set_supports_event_dropped(&self, supported: bool) {
        self.queue
            .supports_event_dropped
            .store(supported, Ordering::Release);
    }

    #[cfg(test)]
    #[doc(hidden)]
    pub fn set_max_queued_events(&self, max: usize) {
        self.max_queued_events.store(max.max(1), Ordering::Relaxed);
    }

    #[cfg(test)]
    #[doc(hidden)]
    pub fn set_writer_paused_for_test(&self, paused: bool) {
        self.queue.test_paused_flag.store(paused, Ordering::Release);
        let mut guard = self.queue.test_paused.0.lock();
        *guard = paused;
        if !paused {
            self.queue.test_paused.1.notify_all();
        }
    }

    pub(super) fn set_focus(&self, pane: PaneId, focused: bool) {
        let mut ap = self.active_panes.lock();
        if focused {
            ap.focused = Some(pane);
        } else if ap.focused == Some(pane) {
            ap.focused = None;
        }
    }

    pub(super) fn add_owned(&self, panes: &[PaneId]) {
        let mut ap = self.active_panes.lock();
        ap.owned.extend(panes.iter().copied());
    }

    pub(super) fn remove_owned(&self, panes: &[PaneId]) {
        let mut ap = self.active_panes.lock();
        if panes.is_empty() {
            ap.owned.clear();
        } else {
            for p in panes {
                ap.owned.remove(p);
            }
        }
    }

    pub(super) fn add_attached(&self, pane: PaneId) {
        self.active_panes.lock().attached.insert(pane);
    }

    pub(super) fn remove_attached(&self, pane: PaneId) {
        self.active_panes.lock().attached.remove(&pane);
    }

    pub(super) fn add_subscribed(&self, pane: PaneId) {
        self.active_panes.lock().subscribed.insert(pane);
    }

    pub(super) fn remove_pane(&self, pane: PaneId) {
        let mut ap = self.active_panes.lock();
        if ap.focused == Some(pane) {
            ap.focused = None;
        }
        ap.owned.remove(&pane);
        ap.attached.remove(&pane);
        ap.subscribed.remove(&pane);
    }

    pub(super) fn active_flags(&self, pane: PaneId) -> (bool, bool) {
        let ap = self.active_panes.lock();
        let has_foreground =
            ap.focused.is_some() || !ap.owned.is_empty() || !ap.attached.is_empty();
        let active = ap.focused == Some(pane)
            || ap.owned.contains(&pane)
            || ap.attached.contains(&pane)
            || (!has_foreground && ap.subscribed.contains(&pane));
        let empty = !has_foreground && ap.subscribed.is_empty();
        (active, empty)
    }

    /// Shuts down this client's remote transport stream (WireGuard or Iroh), if any.
    pub fn shutdown_remote(&self) {
        if let Some(s) = self.remote_stream.lock().as_ref() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    fn evict_slow_reader(&self, drained: Vec<QueuedMsg>) {
        drop(drained);
        if !self.evicted.swap(true, Ordering::AcqRel) {
            log::warn!(
                "client {} queue exceeded ceiling; evicting slow reader",
                self.id
            );
        }
        self.queued.store(0, Ordering::Relaxed);
        self.output_msgs.store(0, Ordering::Relaxed);
        self.non_output_queued.store(0, Ordering::Relaxed);
        self.non_output_msgs.store(0, Ordering::Relaxed);
        self.unflushed.store(0, Ordering::Release);
        self.clip_queued.store(0, Ordering::SeqCst);
        if let Some(s) = self.socket.lock().as_ref() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        self.shutdown_remote();
    }

    fn permits_outbound(&self, msg: &ServerMessage) -> bool {
        if self.share_pending.load(Ordering::Acquire) {
            return matches!(msg, ServerMessage::Response { .. });
        }
        if self.is_share_authenticated() {
            return match msg {
                ServerMessage::Response { .. } => true,
                ServerMessage::Event(ev) => match ev {
                    Event::ShareControlUpdated {
                        share_id, peer_id, ..
                    } => self.matches_share(share_id) && self.id == *peer_id,
                    Event::ShareRevoked { share_id, .. } => self.matches_share(share_id),
                    Event::LayoutChanged => self.is_workspace_share(),
                    Event::PanePresence { pane, .. } => {
                        self.presence_cap.load(Ordering::Relaxed)
                            && self.share_permits_pane_cached(*pane)
                    }
                    _ => event_pane_id(ev)
                        .is_some_and(|pane| self.share_permits_pane_cached(pane)),
                },
            };
        }
        match msg {
            ServerMessage::Event(Event::ShareControlRequested(_)) => self.is_verified_local_peer(),
            ServerMessage::Event(
                Event::ShareControlUpdated { .. } | Event::ShareRevoked { .. },
            ) => self.is_verified_local_peer(),
            ServerMessage::Event(Event::PanePresence { .. }) => {
                self.presence_cap.load(Ordering::Relaxed)
            }
            _ => true,
        }
    }

    pub fn send(&self, msg: ServerMessage) {
        if self.evicted.load(Ordering::Acquire) || self.gone.load(Ordering::Acquire) {
            return;
        }
        if !self.permits_outbound(&msg) {
            return;
        }
        // Policy audit stream is strictly for local desktop UI clients with CAP_AGENT_POLICY.
        if matches!(&msg, ServerMessage::Event(Event::PolicyAuditAdded(_)))
            && (!self.agent_policy.load(Ordering::Relaxed)
                || !self.ui.load(Ordering::Relaxed)
                || self.mobile.load(Ordering::Relaxed)
                || !self.is_verified_local_peer())
        {
            return;
        }
        // Host book updates are restricted to owner-authorized clients that advertised CAP_HOST_BOOK_SYNC.
        if matches!(&msg, ServerMessage::Event(Event::HostBookUpdated(_)))
            && (!self.host_book_sync.load(Ordering::Relaxed)
                || (!self.is_verified_local_peer()
                    && !(self
                        .principal
                        .lock()
                        .as_ref()
                        .is_some_and(|p| p.kind == thurm_proto::PrincipalKind::Tailscale)
                        && self.tailnet_owner.load(Ordering::Acquire))))
        {
            return;
        }
        let msg = match msg {
            ServerMessage::Event(Event::NotifyPromptV2 {
                pane,
                title,
                body,
                permission,
                sound,
                request,
                ..
            }) if !self.agent_policy.load(Ordering::Relaxed) => {
                if self.pending_prompt.load(Ordering::Relaxed) {
                    ServerMessage::Event(Event::NotifyPrompt {
                        pane,
                        title,
                        body,
                        permission,
                        sound,
                        request,
                    })
                } else {
                    ServerMessage::Event(Event::Notify {
                        pane,
                        title,
                        body,
                        permission,
                        sound,
                    })
                }
            }
            ServerMessage::Event(Event::NotifyPrompt {
                pane,
                title,
                body,
                permission,
                sound,
                ..
            }) if !self.pending_prompt.load(Ordering::Relaxed) => {
                ServerMessage::Event(Event::Notify {
                    pane,
                    title,
                    body,
                    permission,
                    sound,
                })
            }
            other => other,
        };
        let msg = if self.agent_activity.load(Ordering::Relaxed) {
            match msg {
                ServerMessage::Event(Event::PaneInfo(info)) => {
                    ServerMessage::Event(Event::PaneActivity(info.into()))
                }
                ServerMessage::Response {
                    id,
                    result: Ok(Response::PaneInfo(info)),
                } => ServerMessage::Response {
                    id,
                    result: Ok(Response::PaneActivity(info.into())),
                },
                ServerMessage::Response {
                    id,
                    result: Ok(Response::Panes(panes)),
                } => ServerMessage::Response {
                    id,
                    result: Ok(Response::PanesWithActivity(
                        panes.into_iter().map(Into::into).collect(),
                    )),
                },
                other => other,
            }
        } else {
            msg
        };

        let (is_output, weight) = message_weights(&msg);
        let is_droppable_event = is_droppable_event(&msg);
        let lane = classify_outbound(self, &msg, is_output, weight);
        let clip = clip::clip_weight(&msg);

        let drained_on_evict = {
            let mut lanes = self.queue.lanes.lock();
            if lanes.closed {
                return;
            }
            let max_non_out = self.max_non_output_bytes.load(Ordering::Relaxed);
            let max_total = self.max_total_bytes.load(Ordering::Relaxed);
            let max_events = self.max_queued_events.load(Ordering::Relaxed).max(1);
            if is_droppable_event
                && (lanes.queued_droppable_events >= max_events
                    || (lanes.dropped_events > 0 && lanes.queued_droppable_events > 0))
            {
                if self.queue.supports_event_dropped.load(Ordering::Acquire) {
                    lanes.dropped_events = lanes.dropped_events.saturating_add(1);
                    if lanes.queued_droppable_events == 0 && !lanes.has_queued_event_dropped {
                        self.queue.cv.notify_one();
                    }
                }
                None
            } else {
                let (drop_bytes, drop_msgs) =
                    if lanes.dropped_events > 0 && !lanes.has_queued_event_dropped {
                        (EVENT_DROPPED_WEIGHT, 1usize)
                    } else {
                        (0, 0)
                    };
                let exceeded = (!is_output
                    && (lanes
                        .non_output_bytes
                        .saturating_add(weight)
                        .saturating_add(drop_bytes)
                        > max_non_out
                        || lanes.non_output_msgs.saturating_add(drop_msgs)
                            >= MAX_CLIENT_NON_OUTPUT_MSGS))
                    || lanes
                        .output_bytes
                        .saturating_add(lanes.non_output_bytes)
                        .saturating_add(weight)
                        .saturating_add(drop_bytes)
                        > max_total;
                if exceeded {
                    let drained = lanes.clear_all();
                    self.queue.cv.notify_all();
                    Some(drained)
                } else {
                    let was_empty = lanes.is_empty();
                    if lanes.dropped_events > 0
                        && lanes.queued_droppable_events == 0
                        && !lanes.has_queued_event_dropped
                    {
                        self.queue.enqueue_dropped_locked(&mut lanes);
                    }
                    if is_output {
                        self.queued.fetch_add(weight, Ordering::Relaxed);
                        self.output_msgs.fetch_add(1, Ordering::Relaxed);
                    } else {
                        self.non_output_queued.fetch_add(weight, Ordering::Relaxed);
                        self.non_output_msgs.fetch_add(1, Ordering::Relaxed);
                    }
                    self.clip_queued.fetch_add(clip, Ordering::SeqCst);
                    self.unflushed.fetch_add(1, Ordering::AcqRel);
                    lanes.push(
                        lane,
                        QueuedMsg {
                            msg,
                            is_output,
                            is_droppable_event,
                            weight,
                            bulk_pane: None,
                        },
                    );
                    if was_empty {
                        self.queue.cv.notify_one();
                    }
                    None
                }
            }
        };

        if let Some(drained) = drained_on_evict {
            self.evict_slow_reader(drained);
        }
    }

    /// A process of this daemon's user on this machine: not a tailnet caller, nor another user.
    pub fn is_local_peer(&self) -> bool {
        !self.is_share_or_pending()
            && self.principal.lock().as_ref().is_none_or(|p| {
                p.kind == thurm_proto::PrincipalKind::Peer
                    && p.uid == Some(unsafe { libc::getuid() })
            })
    }

    /// Strict fail-closed local-peer check requiring an authenticated local UID principal (`None`
    /// fails closed).
    pub fn is_verified_local_peer(&self) -> bool {
        !self.is_share_or_pending()
            && self.principal.lock().as_ref().is_some_and(|p| {
                p.kind == thurm_proto::PrincipalKind::Peer
                    && p.uid == Some(unsafe { libc::getuid() })
            })
    }

    /// Strict fail-closed check for a verified local desktop Thurm app UI client.
    pub fn is_local_desktop_app(&self) -> bool {
        self.principal.lock().as_ref().is_some_and(|p| {
            p.kind == thurm_proto::PrincipalKind::Peer && p.uid == Some(unsafe { libc::getuid() })
        }) && self.ui.load(Ordering::Relaxed)
            && !self.mobile.load(Ordering::Relaxed)
            && !self.passive_ui.load(Ordering::Relaxed)
            && self.ext_ui.load(Ordering::Relaxed)
    }

    /// Like [`Client::is_local_desktop_app`], additionally requiring actual bundle-executable
    /// verification (`verified_local_app`, never `THURM_TRUST_UI_CLIENTS=1`).
    pub fn is_verified_local_desktop_app(&self) -> bool {
        !self.is_share_or_pending()
            && self.is_local_desktop_app()
            && self.verified_local_app.load(Ordering::Relaxed)
    }

    /// Strict fail-closed authorization for reading or syncing the shared Host Book:
    /// - authenticated local peer / same-user SSH daemon tunnel (`is_verified_local_peer()`), OR
    /// - tailnet connection admitted by this daemon's `thurm-tailnet` helper whose Tailscale
    ///   user is the tailnet owner (`self.tailnet_owner.load(Ordering::Acquire)`).
    ///
    /// Non-owner tailnet members (`allow_tailnet_members = true` / `AllowAll`), unverified
    /// ingress harnesses without helper PID, and `None` principals all fail closed.
    pub(super) fn is_host_book_authorized(
        &self,
        is_tailnet_helper: impl FnOnce(u32) -> bool,
    ) -> bool {
        if self.is_verified_local_peer() {
            return true;
        }
        self.came_through_tailnet_helper_with(is_tailnet_helper)
            && self.tailnet_owner.load(Ordering::Acquire)
    }

    /// Whether this is the `thurm` CLI of this user on this machine: a local peer whose
    /// executable is named `thurm`. What only the CLI asks for and carries programs' arguments
    /// ([`Request::ResumeRecords`]) is for it alone: a same-user socket forward over SSH comes
    /// from `sshd`, whose caller may have no shell here. (A process of the user here could pose
    /// as the CLI, but it can already type into the panes.) Unknown: not the CLI. No setting
    /// opens this up (the tests ask through a copy of their binary named `thurm`).
    pub fn is_local_cli(&self) -> bool {
        if !self.is_local_peer() {
            return false;
        }
        let pid = *self.peer_pid.lock();
        pid.and_then(crate::procinfo::exe_path)
            .is_some_and(|exe| is_cli_executable(&exe))
    }

    /// Whether the connecting process runs on one of `ttys` (slave devices: a pane's, and the
    /// one a verified PTY proxy in it runs its shell on): its controlling terminal is one of
    /// them. Unknown: no. The helper that redeems a pane's resume ticket runs in the pane's
    /// shell; a same-user socket forward over SSH has no such terminal, so a ticket seen
    /// elsewhere (the typed line shows in the pane) can only be redeemed in the pane itself.
    pub fn runs_on_terminal(&self, ttys: &[u64]) -> bool {
        let pid = *self.peer_pid.lock();
        pid.and_then(crate::procinfo::controlling_tty)
            .is_some_and(|tty| ttys.contains(&tty))
    }

    /// Whether this client came in over the tailnet through this daemon's own `thurm-tailnet`
    /// helper: a Tailscale principal whose socket peer is the helper. Unknown peer: no.
    pub(super) fn came_through_tailnet_helper_with(
        &self,
        is_tailnet_helper: impl FnOnce(u32) -> bool,
    ) -> bool {
        let tailscale = self
            .principal
            .lock()
            .as_ref()
            .is_some_and(|p| p.kind == thurm_proto::PrincipalKind::Tailscale);
        let pid = *self.peer_pid.lock();
        tailscale && pid.is_some_and(is_tailnet_helper)
    }

    /// Whether this client is a trusted remote desktop UI connection (`ui = true`,
    /// `!mobile`, [`thurm_proto::CAP_PASSIVE_UI`]) rather than an arbitrary local process
    /// claiming [`thurm_proto::CAP_REMOTE_EXT_UI`].
    ///
    /// Trusted when at least one of:
    /// - admitted over the Tailscale gateway (`PrincipalKind::Tailscale`) through this daemon's
    ///   `thurm-tailnet` helper (or `THURM_TRUST_UI_CLIENTS=1` outside an app bundle),
    /// - admitted over the in-process WireGuard listener (`PrincipalKind::WireGuard`) with a
    ///   Noise-authenticated peer public key (`node`),
    /// - a same-user local peer whose process is an OpenSSH daemon (`sshd` / `sshd-session`), or
    /// - `THURM_TRUST_UI_CLIENTS=1` is set for local same-user peers (e.g. test harnesses).
    #[cfg(test)]
    pub(super) fn is_trusted_remote_desktop_ui_with(
        &self,
        unverified_allowed: bool,
        is_tailnet_helper: impl FnOnce(u32) -> bool,
    ) -> bool {
        self.is_trusted_remote_desktop_ui_inner(
            unverified_allowed,
            is_tailnet_helper,
            is_ssh_daemon_peer,
        )
    }

    pub(super) fn is_trusted_remote_desktop_ui_inner(
        &self,
        unverified_allowed: bool,
        is_tailnet_helper: impl FnOnce(u32) -> bool,
        is_ssh_peer: impl FnOnce(Option<u32>) -> bool,
    ) -> bool {
        if !self.ui.load(Ordering::Relaxed)
            || self.mobile.load(Ordering::Relaxed)
            || !self.passive_ui.load(Ordering::Relaxed)
        {
            return false;
        }
        let info = self.principal.lock().as_ref().map(|p| {
            (
                p.kind,
                p.uid,
                p.node.as_deref().is_some_and(|k| !k.is_empty()),
            )
        });
        match info {
            Some((thurm_proto::PrincipalKind::Tailscale, _, _)) => (*self.peer_pid.lock())
                .is_some_and(|pid| {
                    is_tailnet_helper(pid) || (!ext::verifies_its_app() && unverified_allowed)
                }),
            Some((
                thurm_proto::PrincipalKind::WireGuard | thurm_proto::PrincipalKind::Iroh,
                _,
                has_node,
            )) => has_node,
            Some((thurm_proto::PrincipalKind::Peer, uid, _))
                if uid == Some(unsafe { libc::getuid() }) =>
            {
                is_ssh_peer(*self.peer_pid.lock()) || unverified_allowed
            }
            _ => false,
        }
    }

    pub(super) fn supports_layout_cmd(&self, cmd: &thurm_proto::UiCommand) -> bool {
        let wall = cmd.needs_agent_wall();
        let floating = cmd.needs_floating();
        let floating_new = cmd.needs_floating_new();
        let floating_place = cmd.needs_floating_place();
        let floating_minimize = cmd.needs_floating_minimize();
        let todo = cmd.needs_todo();
        let browser = cmd.needs_browser();
        let nvim_layout = cmd.needs_nvim_layout();
        self.ui_layout.load(Ordering::Relaxed)
            && (!wall || self.agent_wall.load(Ordering::Relaxed))
            && (!floating || self.floating.load(Ordering::Relaxed))
            && (!floating_new || self.floating_new.load(Ordering::Relaxed))
            && (!floating_place || self.floating_place.load(Ordering::Relaxed))
            && (!floating_minimize || self.floating_minimize.load(Ordering::Relaxed))
            && (!todo || self.todo.load(Ordering::Relaxed))
            && (!browser || self.browser.load(Ordering::Relaxed))
            && (!nvim_layout || self.nvim_layout.load(Ordering::Relaxed))
    }

    /// Whether this mobile client is a trusted remote/UI connection rather than an arbitrary local
    /// process claiming [`thurm_proto::CAP_MOBILE`].
    ///
    /// Trusted when `mobile` is set and at least one of:
    /// - admitted over the Tailscale gateway (`PrincipalKind::Tailscale`),
    /// - admitted over the in-process WireGuard listener (`PrincipalKind::WireGuard`) with a
    ///   Noise-authenticated peer public key (`node`),
    /// - a same-user local peer whose process is an OpenSSH daemon (`sshd` / `sshd-session`), or
    /// - `THURM_TRUST_UI_CLIENTS=1` is set for local same-user peers (e.g. test harnesses).
    #[cfg(test)]
    pub(super) fn is_trusted_mobile_ui_with(
        &self,
        unverified_allowed: bool,
        is_tailnet_helper: impl FnOnce(u32) -> bool,
    ) -> bool {
        self.is_trusted_mobile_ui_inner(unverified_allowed, is_tailnet_helper, is_ssh_daemon_peer)
    }

    pub(super) fn is_trusted_mobile_ui_inner(
        &self,
        unverified_allowed: bool,
        is_tailnet_helper: impl FnOnce(u32) -> bool,
        is_ssh_peer: impl FnOnce(Option<u32>) -> bool,
    ) -> bool {
        if !self.mobile.load(Ordering::Relaxed) {
            return false;
        }
        let info = self.principal.lock().as_ref().map(|p| {
            (
                p.kind,
                p.uid,
                p.node.as_deref().is_some_and(|k| !k.is_empty()),
            )
        });
        match info {
            Some((thurm_proto::PrincipalKind::Tailscale, _, _)) => match *self.peer_pid.lock() {
                Some(pid) => {
                    is_tailnet_helper(pid) || (!ext::verifies_its_app() && unverified_allowed)
                }
                None => true,
            },
            Some((
                thurm_proto::PrincipalKind::WireGuard | thurm_proto::PrincipalKind::Iroh,
                _,
                has_node,
            )) => has_node,
            Some((thurm_proto::PrincipalKind::Peer, uid, _))
                if uid == Some(unsafe { libc::getuid() }) =>
            {
                is_ssh_peer(*self.peer_pid.lock()) || unverified_allowed
            }
            _ => false,
        }
    }

    /// `n` clipboard bytes left the queue. Never below zero: after [`Client::writer_ended`]
    /// set the count to zero, a send that counted its message and then failed gives it back
    /// to nothing.
    fn clip_give_back(&self, n: usize) {
        let _ = self
            .clip_queued
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                Some(v.saturating_sub(n))
            });
    }

    /// The writer wrote `msg`.
    pub fn clip_written(&self, msg: &ServerMessage) {
        self.clip_give_back(clip::clip_weight(msg));
    }

    /// Accounts for `msg` leaving the outgoing queue (either written to socket or consumed by a
    /// plugin sink).
    pub fn mark_written(&self, msg: &ServerMessage) {
        let (is_output, weight) = message_weights(msg);
        if is_output {
            let _ = self
                .queued
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(weight))
                });
            let _ = self
                .output_msgs
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(1))
                });
        } else {
            let _ = self
                .non_output_queued
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(weight))
                });
            let _ = self
                .non_output_msgs
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(1))
                });
        }
        self.clip_written(msg);
    }

    /// The writer stopped and its queue (`rx`, dropped before this) went with it: nothing is
    /// queued any more, whatever its last message, the one it failed to write, or one sent
    /// while it stopped.
    pub fn writer_ended(&self) {
        let drained = self.queue.close();
        drop(drained);
        self.queued.store(0, Ordering::Relaxed);
        self.output_msgs.store(0, Ordering::Relaxed);
        self.non_output_queued.store(0, Ordering::Relaxed);
        self.non_output_msgs.store(0, Ordering::Relaxed);
        self.unflushed.store(0, Ordering::Release);
        self.clip_queued.store(0, Ordering::SeqCst);
    }

    /// Drops any still-queued `Event::PaneClosed` for `panes` from this client's outbound lanes.
    pub(super) fn cancel_queued_pane_closed(&self, panes: &HashSet<PaneId>) {
        if panes.is_empty() {
            return;
        }
        let (removed_msgs, removed_bytes) = self.queue.lanes.lock().cancel_pane_closed(panes);
        if removed_msgs > 0 {
            let _ = self.non_output_queued.try_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |v| Some(v.saturating_sub(removed_bytes)),
            );
            let _ = self.non_output_msgs.try_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |v| Some(v.saturating_sub(removed_msgs)),
            );
            let _ = self
                .unflushed
                .try_update(Ordering::AcqRel, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(removed_msgs))
                });
        }
    }

    /// The client is far enough behind that it should get fresh state instead of output.
    pub(super) fn backlogged(&self) -> bool {
        self.output_msgs.load(Ordering::Relaxed) > OUTPUT_BACKLOG
            || self.queued.load(Ordering::Relaxed) > OUTPUT_BACKLOG_BYTES
    }

    /// Caught up enough to be re-attached.
    pub(super) fn caught_up(&self) -> bool {
        self.output_msgs.load(Ordering::Relaxed) < OUTPUT_BACKLOG / 2
            && self.queued.load(Ordering::Relaxed) < OUTPUT_BACKLOG_BYTES / 2
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.queue.close_graceful();
    }
}

fn is_nixos_openssh_store_executable(canonical_exe: &Path) -> bool {
    use std::path::Component;
    let mut comps = canonical_exe.components();
    let (
        Some(Component::RootDir),
        Some(Component::Normal(nix)),
        Some(Component::Normal(store)),
        Some(Component::Normal(pkg)),
        Some(Component::Normal(subdir)),
        Some(Component::Normal(bin)),
        None,
    ) = (
        comps.next(),
        comps.next(),
        comps.next(),
        comps.next(),
        comps.next(),
        comps.next(),
        comps.next(),
    )
    else {
        return false;
    };
    if nix != "nix" || store != "store" {
        return false;
    }
    let (Some(pkg), Some(subdir), Some(bin)) = (pkg.to_str(), subdir.to_str(), bin.to_str()) else {
        return false;
    };
    let Some((hash, rest)) = pkg.split_once('-') else {
        return false;
    };
    if hash.len() != 32
        || !hash
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return false;
    }
    if rest != "openssh" && !rest.strip_prefix("openssh-").is_some_and(|s| !s.is_empty()) {
        return false;
    }
    (matches!(subdir, "bin" | "sbin") && bin == "sshd")
        || (subdir == "libexec" && bin == "sshd-session")
}

pub(super) fn is_ssh_daemon_executable_for(canonical_exe: &Path, is_macos: bool) -> bool {
    if !canonical_exe.is_absolute()
        || canonical_exe.components().any(|c| {
            matches!(
                c,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
    {
        return false;
    }
    let Some(raw) = canonical_exe.to_str() else {
        return false;
    };
    if raw.contains("//") {
        return false;
    }
    if is_macos {
        matches!(raw, "/usr/sbin/sshd" | "/usr/libexec/sshd-session")
    } else {
        matches!(
            raw,
            "/usr/sbin/sshd"
                | "/usr/bin/sshd"
                | "/usr/lib/openssh/sshd-session"
                | "/usr/libexec/openssh/sshd-session"
                | "/usr/lib/ssh/sshd-session"
                | "/usr/libexec/sshd-session"
        ) || is_nixos_openssh_store_executable(canonical_exe)
    }
}

#[cfg(test)]
pub(super) fn is_ssh_daemon_executable(exe: &Path) -> bool {
    is_ssh_daemon_executable_for(exe, cfg!(target_os = "macos"))
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RootBinaryMeta {
    pub(super) uid: u32,
    pub(super) mode: u32,
    pub(super) is_dir: bool,
    pub(super) is_file: bool,
}

pub(super) fn is_trusted_root_binary_for(
    canonical_exe: &Path,
    allow_nix_store_sticky: bool,
    meta: impl Fn(&Path) -> Option<RootBinaryMeta>,
) -> bool {
    if !canonical_exe.is_absolute()
        || canonical_exe.components().any(|c| {
            matches!(
                c,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
    {
        return false;
    }
    let Some(file) = meta(canonical_exe) else {
        return false;
    };
    if !file.is_file || file.uid != 0 || (file.mode & 0o022) != 0 {
        return false;
    }
    let mut has_ancestor = false;
    for dir in canonical_exe.ancestors().skip(1) {
        has_ancestor = true;
        let Some(m) = meta(dir) else {
            return false;
        };
        if !m.is_dir || m.uid != 0 || (m.mode & 0o002) != 0 {
            return false;
        }
        if (m.mode & 0o020) != 0
            && !(allow_nix_store_sticky && dir == Path::new("/nix/store") && (m.mode & 0o1000) != 0)
        {
            return false;
        }
    }
    has_ancestor
}

#[cfg(test)]
pub(super) fn is_trusted_root_binary_with(
    canonical_exe: &Path,
    meta: impl Fn(&Path) -> Option<RootBinaryMeta>,
) -> bool {
    is_trusted_root_binary_for(canonical_exe, !cfg!(target_os = "macos"), meta)
}

fn is_trusted_root_binary(canonical_exe: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    is_trusted_root_binary_for(canonical_exe, !cfg!(target_os = "macos"), |p| {
        std::fs::symlink_metadata(p).ok().map(|m| RootBinaryMeta {
            uid: m.uid(),
            mode: m.mode(),
            is_dir: m.is_dir(),
            is_file: m.is_file(),
        })
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn is_ssh_daemon_peer_with(
    pid: Option<u32>,
    is_macos: bool,
    my_uid: u32,
    exe_of: impl FnOnce(u32) -> Option<PathBuf>,
    canonicalize_path: impl FnOnce(&Path) -> Option<PathBuf>,
    is_trusted_bin: impl FnOnce(&Path) -> bool,
    parent_of: impl FnOnce(u32) -> Option<u32>,
    uids_of: impl FnOnce(u32) -> Option<(u32, u32)>,
) -> bool {
    let Some(pid) = pid.filter(|&p| p > 0 && p <= i32::MAX as u32) else {
        return false;
    };
    let Some(exe) = exe_of(pid) else {
        return false;
    };
    let Some(canonical) = canonicalize_path(&exe) else {
        return false;
    };
    if !is_ssh_daemon_executable_for(&canonical, is_macos) {
        return false;
    }
    if !is_trusted_bin(&canonical) {
        return false;
    }
    let Some(ppid) = parent_of(pid).filter(|&p| p > 0 && p <= i32::MAX as u32 && p != pid) else {
        return false;
    };
    if my_uid != 0 && ppid <= 1 {
        return false;
    }
    let Some((parent_ruid, parent_euid)) = uids_of(ppid) else {
        return false;
    };
    parent_ruid == 0 && parent_euid == 0
}

pub(super) fn is_ssh_daemon_peer(pid: Option<u32>) -> bool {
    is_ssh_daemon_peer_with(
        pid,
        cfg!(target_os = "macos"),
        unsafe { libc::geteuid() },
        crate::procinfo::exe_path,
        |p| std::fs::canonicalize(p).ok(),
        is_trusted_root_binary,
        crate::procinfo::parent,
        crate::procinfo::process_uids,
    )
}

pub(crate) fn deflate_mode_from(
    deflate: &AtomicBool,
    deflate_v2: &AtomicBool,
) -> thurm_proto::codec::DeflateMode {
    if deflate_v2.load(Ordering::Relaxed) {
        thurm_proto::codec::DeflateMode::V2
    } else if deflate.load(Ordering::Relaxed) {
        thurm_proto::codec::DeflateMode::V1
    } else {
        thurm_proto::codec::DeflateMode::Off
    }
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) fn is_droppable_event(msg: &ServerMessage) -> bool {
    match msg {
        ServerMessage::Response { .. } => false,
        ServerMessage::Event(ev) => match ev {
            Event::PaneInfo(_)
            | Event::PaneActivity(_)
            | Event::PaneTitles(_)
            | Event::PaneIdentity(_)
            | Event::PaneStatus(_)
            | Event::PaneExited { .. }
            | Event::Bell { .. }
            | Event::Notify { .. }
            | Event::NotifyPrompt { .. }
            | Event::NotifyPromptV2 { .. }
            | Event::PolicyAuditAdded(_)
            | Event::PaneRead { .. }
            | Event::PanePresence { .. }
            | Event::AgentStream(_)
            | Event::AgentStreamV2(_)
            | Event::PortsChanged { .. }
            | Event::PortsChangedV2 { .. }
            | Event::TodoChanged { .. }
            | Event::LayoutChanged
            | Event::ConfigReloaded
            | Event::TailscaleStatusChanged(_)
            | Event::HostBookUpdated(_)
            | Event::ClipboardStore { .. }
            | Event::ClipboardSpoolReady { .. } => true,
            Event::Ext { name, .. } => matches!(
                name.as_str(),
                thurm_proto::ext::notice::EVENT
                    | thurm_proto::ext::notice::SCRIPT_LOG
                    | thurm_proto::ext::notice::ACTIONS_CHANGED
                    | thurm_proto::ext::notice::PLUGINS_CHANGED
            ),
            Event::Attach { .. }
            | Event::AttachChunk { .. }
            | Event::AttachDelta { .. }
            | Event::Output { .. }
            | Event::Resized { .. }
            | Event::PaneClosed { .. }
            | Event::ClipboardRequest { .. }
            | Event::Ui(_)
            | Event::Compressed { .. }
            | Event::SizeOwner { .. }
            | Event::ClipboardQuery { .. }
            | Event::ClipboardWrite { .. }
            | Event::EventDropped { .. }
            | Event::NvimSplit { .. }
            | Event::NvimOpen { .. }
            | Event::ShareControlRequested(_)
            | Event::ShareControlUpdated { .. }
            | Event::ShareRevoked { .. } => false,
        },
    }
}

fn stream_pane_id(msg: &ServerMessage) -> Option<PaneId> {
    match msg {
        ServerMessage::Event(
            Event::Attach { pane, .. }
            | Event::AttachChunk { pane, .. }
            | Event::AttachDelta { pane, .. }
            | Event::Output { pane, .. }
            | Event::Resized { pane, .. }
            | Event::SizeOwner { pane, .. }
            | Event::PaneExited { pane, .. }
            | Event::PaneClosed { pane },
        ) => Some(*pane),
        ServerMessage::Event(
            Event::PaneInfo(info)
            | Event::PaneActivity(thurm_proto::PaneActivity { info, .. })
            | Event::PaneTitles(thurm_proto::PaneTitles { info, .. })
            | Event::PaneIdentity(thurm_proto::PaneIdentity { info, .. })
            | Event::PaneStatus(thurm_proto::PaneStatus { info, .. }),
        ) => Some(info.id),
        _ => None,
    }
}

fn classify_outbound(
    client: &Client,
    msg: &ServerMessage,
    _is_output: bool,
    weight: usize,
) -> Lane {
    match msg {
        ServerMessage::Response { result: Err(_), .. } => Lane::High,
        ServerMessage::Response {
            result: Ok(resp), ..
        } => {
            if matches!(
                resp,
                Response::ClipboardChunk { .. } | Response::AgentMediaChunk(_)
            ) {
                if weight > 64 * 1024 {
                    Lane::Bulk
                } else {
                    Lane::Normal
                }
            } else if weight > 64 * 1024
                && matches!(
                    resp,
                    Response::GitDiff(_)
                        | Response::GitCommits(_)
                        | Response::AgentStream(_)
                        | Response::AgentStreamV2(_)
                        | Response::ResumeRecords(_)
                        | Response::ResumeRecordsV2(_)
                        | Response::PolicyAudit(_)
                        | Response::ClipboardData { .. }
                        | Response::Panes(_)
                        | Response::PanesWithActivity(_)
                        | Response::PanesWithTitles(_)
                        | Response::PanesWithIdentity(_)
                        | Response::PanesWithStatus(_)
                        | Response::UndoRestored { .. }
                        | Response::TailnetDiscovered(_)
                        | Response::HostBook(_)
                        | Response::HostBookWriters(_)
                        | Response::Text(_)
                        | Response::ReplayCast(_)
                )
            {
                Lane::Bulk
            } else {
                Lane::High
            }
        }
        ServerMessage::Event(ev) => match ev {
            Event::Notify { .. }
            | Event::NotifyPrompt { .. }
            | Event::NotifyPromptV2 { .. }
            | Event::PolicyAuditAdded(_)
            | Event::Bell { .. }
            | Event::PaneRead { .. }
            | Event::Ui(_)
            | Event::ConfigReloaded
            | Event::LayoutChanged
            | Event::TailscaleStatusChanged(_)
            | Event::ClipboardQuery { .. }
            | Event::ClipboardRequest { .. }
            | Event::Ext { .. }
            | Event::PortsChanged { .. }
            | Event::PortsChangedV2 { .. }
            | Event::TodoChanged { .. }
            | Event::HostBookUpdated(_)
            | Event::NvimSplit { .. }
            | Event::NvimOpen { .. }
            | Event::ShareControlRequested(_)
            | Event::ShareControlUpdated { .. }
            | Event::ShareRevoked { .. }
            | Event::PanePresence { .. } => Lane::High,
            Event::EventDropped { .. } => Lane::Normal,
            Event::ClipboardSpoolReady { .. } => Lane::Normal,
            Event::AgentStream(_)
            | Event::AgentStreamV2(_)
            | Event::ClipboardStore { .. }
            | Event::ClipboardWrite { .. } => {
                Lane::Bulk
            }
            Event::Attach { pane, state, .. }
            | Event::AttachChunk {
                pane, data: state, ..
            } => {
                let (active, empty) = client.active_flags(*pane);
                if active || (empty && state.len() <= 64 * 1024) {
                    Lane::Normal
                } else {
                    Lane::Bulk
                }
            }
            Event::AttachDelta { pane, .. }
            | Event::Output { pane, .. }
            | Event::Resized { pane, .. }
            | Event::SizeOwner { pane, .. }
            | Event::PaneExited { pane, .. }
            | Event::PaneClosed { pane } => {
                let (active, empty) = client.active_flags(*pane);
                if active || empty {
                    Lane::Normal
                } else {
                    Lane::Bulk
                }
            }
            Event::PaneInfo(info)
            | Event::PaneActivity(thurm_proto::PaneActivity { info, .. })
            | Event::PaneTitles(thurm_proto::PaneTitles { info, .. })
            | Event::PaneIdentity(thurm_proto::PaneIdentity { info, .. })
            | Event::PaneStatus(thurm_proto::PaneStatus { info, .. }) => {
                let (active, empty) = client.active_flags(info.id);
                if active || empty {
                    Lane::Normal
                } else {
                    Lane::Bulk
                }
            }
            Event::Compressed { .. } => Lane::Normal,
        },
    }
}

/// Returns `(is_output, byte_weight)` for `msg`. Only `Event::{Output, Attach, AttachChunk}`
/// count as output backlog; all other variants count toward the non-output queue ceiling.
pub(super) fn message_weights(msg: &ServerMessage) -> (bool, usize) {
    match msg {
        ServerMessage::Event(ev) => match ev {
            Event::Output { data, .. } => (true, data.len()),
            Event::Attach { state, .. } => (true, state.len()),
            Event::AttachChunk { data, .. } => (true, data.len()),
            Event::AttachDelta { data, .. } => (true, data.len()),
            Event::ClipboardStore { text, .. } => (false, text.len().max(256)),
            Event::ClipboardSpoolReady { inline, .. } => {
                (false, inline.as_ref().map_or(0, String::len).max(256))
            }
            Event::ClipboardWrite { text, .. } => {
                (false, text.as_ref().map_or(0, String::len).max(256))
            }
            Event::AgentStream(d) => (false, agent_items_weight(&d.items)),
            Event::AgentStreamV2(d) => (false, agent_items_v2_weight(&d.items)),
            Event::PaneInfo(info) => (false, pane_info_weight(info)),
            Event::PaneActivity(pa) => (false, pane_info_weight(&pa.info).saturating_add(16)),
            Event::PaneTitles(pt) => (
                false,
                pane_info_weight(&pt.info)
                    .saturating_add(16)
                    .saturating_add(pt.shell_title.as_ref().map_or(0, String::len)),
            ),
            Event::PaneIdentity(pi) => (
                false,
                pane_info_weight(&pi.info)
                    .saturating_add(16)
                    .saturating_add(pi.shell_title.as_ref().map_or(0, String::len))
                    .saturating_add(pi.uid.len()),
            ),
            Event::PaneStatus(ps) => (
                false,
                pane_info_weight(&ps.info)
                    .saturating_add(32)
                    .saturating_add(ps.shell_title.as_ref().map_or(0, String::len))
                    .saturating_add(ps.uid.as_ref().map_or(0, String::len)),
            ),
            Event::Ext { name, payload } => {
                (false, name.len().saturating_add(payload.len()).max(256))
            }
            Event::PortsChanged { ports, .. } => (false, port_entries_weight(ports)),
            Event::PortsChangedV2 { ports, .. } => (false, port_entries_v2_weight(ports)),
            Event::ClipboardQuery { mime, .. } => {
                (false, 64usize.saturating_add(mime.len()).max(256))
            }
            Event::Notify {
                title, body, sound, ..
            } => (
                false,
                128usize
                    .saturating_add(title.len())
                    .saturating_add(body.len())
                    .saturating_add(sound.as_ref().map_or(0, String::len))
                    .max(256),
            ),
            Event::NotifyPrompt {
                title,
                body,
                sound,
                request,
                ..
            } => (
                false,
                128usize
                    .saturating_add(title.len())
                    .saturating_add(body.len())
                    .saturating_add(sound.as_ref().map_or(0, String::len))
                    .saturating_add(request.as_ref().map_or(0, String::len))
                    .max(256),
            ),
            Event::NotifyPromptV2 {
                title,
                body,
                sound,
                request,
                policy_rule,
                ..
            } => (
                false,
                128usize
                    .saturating_add(title.len())
                    .saturating_add(body.len())
                    .saturating_add(sound.as_ref().map_or(0, String::len))
                    .saturating_add(request.as_ref().map_or(0, String::len))
                    .saturating_add(policy_rule.as_ref().map_or(0, String::len))
                    .max(256),
            ),
            Event::PolicyAuditAdded(entry) => (false, policy_audit_entry_weight(entry)),
            Event::Ui(thurm_proto::UiCommand::OpenLayout { json, .. }) => {
                (false, 64usize.saturating_add(json.len()).max(256))
            }
            Event::Compressed { data } => (false, data.len().max(256)),
            Event::TodoChanged { state, .. } => {
                (false, state.as_ref().map_or(256, todo_list_weight))
            }
            Event::HostBookUpdated(book) => (false, signed_host_book_weight(book)),
            Event::NvimSplit { .. } => (false, 256),
            Event::NvimOpen { path, cwd, .. } => (
                false,
                128usize
                    .saturating_add(path.len())
                    .saturating_add(cwd.as_ref().map_or(0, String::len))
                    .max(256),
            ),
            Event::ShareControlRequested(req) => (
                false,
                128usize
                    .saturating_add(req.share_id.len())
                    .saturating_add(req.peer_display.len())
                    .saturating_add(req.peer_node.as_ref().map_or(0, String::len))
                    .saturating_add(req.reason.as_ref().map_or(0, String::len))
                    .max(256),
            ),
            Event::ShareControlUpdated { share_id, .. } => {
                (false, 64usize.saturating_add(share_id.len()).max(256))
            }
            Event::ShareRevoked { share_id, reason } => (
                false,
                64usize
                    .saturating_add(share_id.len())
                    .saturating_add(reason.len())
                    .max(256),
            ),
            Event::PanePresence { peers, .. } => (
                false,
                64usize
                    .saturating_add(
                        peers
                            .iter()
                            .map(|p| 48usize.saturating_add(p.label.len()))
                            .sum::<usize>(),
                    )
                    .max(256),
            ),
            Event::Resized { .. }
            | Event::PaneExited { .. }
            | Event::PaneClosed { .. }
            | Event::Bell { .. }
            | Event::ClipboardRequest { .. }
            | Event::Ui(_)
            | Event::ConfigReloaded
            | Event::LayoutChanged
            | Event::PaneRead { .. }
            | Event::TailscaleStatusChanged(_)
            | Event::SizeOwner { .. }
            | Event::EventDropped { .. } => (false, 256),
        },
        ServerMessage::Response { result: Err(e), .. } => (false, e.len().max(256)),
        ServerMessage::Response {
            result: Ok(resp), ..
        } => {
            let w = match resp {
                Response::Ok
                | Response::PaneCreated { .. }
                | Response::Wait(_)
                | Response::Search { .. }
                | Response::AgentPrompt(_)
                | Response::LayoutResult(_)
                | Response::TailscaleStatus(_)
                | Response::Whoami(_)
                | Response::PaneModes(_) => 256,
                Response::Hello {
                    build,
                    capabilities,
                    ..
                } => 128usize
                    .saturating_add(build.len())
                    .saturating_add(capabilities.iter().map(|c| c.len() + 8).sum::<usize>())
                    .max(256),
                Response::Panes(panes) => {
                    panes.iter().map(pane_info_weight).sum::<usize>().max(256)
                }
                Response::PaneInfo(info) => pane_info_weight(info),
                Response::PanesWithActivity(list) => list
                    .iter()
                    .map(|p| pane_info_weight(&p.info).saturating_add(16))
                    .sum::<usize>()
                    .max(256),
                Response::PaneActivity(pa) => pane_info_weight(&pa.info).saturating_add(16),
                Response::PanesWithTitles(list) => list
                    .iter()
                    .map(|p| {
                        pane_info_weight(&p.info)
                            .saturating_add(16)
                            .saturating_add(p.shell_title.as_ref().map_or(0, String::len))
                    })
                    .sum::<usize>()
                    .max(256),
                Response::PaneTitles(pt) => pane_info_weight(&pt.info)
                    .saturating_add(16)
                    .saturating_add(pt.shell_title.as_ref().map_or(0, String::len)),
                Response::PanesWithIdentity(list) => list
                    .iter()
                    .map(|p| {
                        pane_info_weight(&p.info)
                            .saturating_add(16)
                            .saturating_add(p.shell_title.as_ref().map_or(0, String::len))
                            .saturating_add(p.uid.len())
                    })
                    .sum::<usize>()
                    .max(256),
                Response::PaneIdentity(pi) => pane_info_weight(&pi.info)
                    .saturating_add(16)
                    .saturating_add(pi.shell_title.as_ref().map_or(0, String::len))
                    .saturating_add(pi.uid.len()),
                Response::PanesWithStatus(list) => list
                    .iter()
                    .map(|p| {
                        pane_info_weight(&p.info)
                            .saturating_add(32)
                            .saturating_add(p.shell_title.as_ref().map_or(0, String::len))
                            .saturating_add(p.uid.as_ref().map_or(0, String::len))
                    })
                    .sum::<usize>()
                    .max(256),
                Response::PaneStatus(ps) => pane_info_weight(&ps.info)
                    .saturating_add(32)
                    .saturating_add(ps.shell_title.as_ref().map_or(0, String::len))
                    .saturating_add(ps.uid.as_ref().map_or(0, String::len)),
                Response::IosBuilds(list) => {
                    let len = |s: &Option<String>| s.as_ref().map_or(0, String::len);
                    list.builds
                        .iter()
                        .map(|b| {
                            128 + b.app.bundle_id.len()
                                + b.app.name.len()
                                + b.app.version.len()
                                + b.app.build.len()
                                + len(&b.app.note)
                                + len(&b.app.source)
                                + len(&b.url)
                        })
                        .sum::<usize>()
                        .saturating_add(len(&list.problem) + len(&list.url))
                        .max(256)
                }
                Response::Text(s) => s.len().max(256),
                Response::ReplayCast(rc) => rc.cast.len().saturating_add(64).max(256),
                Response::Layout(s) => s.as_ref().map_or(0, String::len).max(256),
                Response::LayoutVersioned { json, .. } | Response::LayoutUpdate { json, .. } => {
                    json.as_ref().map_or(0, String::len).max(256)
                }
                Response::AgentPresets(presets) => presets
                    .iter()
                    .map(|p| {
                        64 + p.name.len() + p.command.iter().map(|s| s.len() + 8).sum::<usize>()
                    })
                    .sum::<usize>()
                    .max(256),
                Response::Processes(list) => list
                    .iter()
                    .map(|p| {
                        32 + p
                            .processes
                            .iter()
                            .map(|e| 32 + e.command.len() + e.ports.len() * 2)
                            .sum::<usize>()
                    })
                    .sum::<usize>()
                    .max(256),
                Response::Completions(c) => 64usize
                    .saturating_add(c.word.len())
                    .saturating_add(
                        c.items
                            .iter()
                            .map(|i| {
                                32 + i.text.len() + i.description.as_ref().map_or(0, String::len)
                            })
                            .sum::<usize>(),
                    )
                    .max(256),
                Response::PathMatches(m) => 64usize
                    .saturating_add(m.cwd.len())
                    .saturating_add(
                        m.items
                            .iter()
                            .map(|i| {
                                32 + i.text.len() + i.description.as_ref().map_or(0, String::len)
                            })
                            .sum::<usize>(),
                    )
                    .max(256),
                Response::AgentExplanation(e) => 256usize
                    .saturating_add(e.source.len())
                    .saturating_add(e.screen_tail.len())
                    .saturating_add(e.rules.iter().map(|r| r.len() + 8).sum::<usize>())
                    .max(256),
                Response::FocusHistory(v) => (v.len() * 32).max(256),
                Response::Ticket { ticket, .. } => 64usize.saturating_add(ticket.len()).max(256),
                Response::Ports(list) => list
                    .iter()
                    .map(|p| 32 + port_entries_weight(&p.ports))
                    .sum::<usize>()
                    .max(256),
                Response::Download(d) => 128usize
                    .saturating_add(d.ticket.as_ref().map_or(0, String::len))
                    .saturating_add(d.name.len())
                    .saturating_add(d.path.len())
                    .saturating_add(d.version.as_ref().map_or(0, String::len))
                    .max(256),
                Response::ClipboardData { data } => data.len().max(256),
                Response::ClipboardChunk { data, .. } => data.len().max(256),
                Response::CopyTicket { ticket, path, .. } => 64usize
                    .saturating_add(ticket.len())
                    .saturating_add(path.len())
                    .max(256),
                Response::PendingPrompt(p) => p.as_ref().map_or(256, |p| {
                    128usize
                        .saturating_add(p.title.len())
                        .saturating_add(p.body.len())
                        .saturating_add(p.request.as_ref().map_or(0, String::len))
                        .max(256)
                }),
                Response::ResumeRecords(list) => resume_records_weight(list),
                Response::ResumeRecordsV2(list) => resume_records_v2_weight(list),
                Response::GitDiff(d) => 128usize
                    .saturating_add(d.root.len())
                    .saturating_add(d.branch.len())
                    .saturating_add(
                        d.files
                            .iter()
                            .map(|f| 128 + f.path.len() + f.patch.len())
                            .sum::<usize>(),
                    )
                    .max(256),
                Response::GitCommits(commits) => commits
                    .iter()
                    .map(|c| {
                        64usize
                            .saturating_add(c.oid.len())
                            .saturating_add(c.short_oid.len())
                            .saturating_add(c.summary.len())
                            .saturating_add(c.author.len())
                    })
                    .sum::<usize>()
                    .max(256),
                Response::AgentStream(s) => agent_items_weight(&s.items),
                Response::AgentStreamV2(s) => agent_items_v2_weight(&s.items),
                Response::AgentMediaChunk(c) => 64usize
                    .saturating_add(c.mime.len())
                    .saturating_add(c.data.len())
                    .max(256),
                Response::Compressed { data } => data.len().max(256),
                Response::TodoList(list) => list.as_ref().map_or(256, todo_list_weight),
                Response::TodoLists(lists) => {
                    lists.iter().map(todo_list_weight).sum::<usize>().max(256)
                }
                Response::TodoMutated { list, .. } => todo_list_weight(list),
                Response::UndoRestored { panes } => {
                    panes.iter().map(pane_info_weight).sum::<usize>().max(256)
                }
                Response::UndoRestoredWithIdentity { panes } => panes
                    .iter()
                    .map(|p| {
                        pane_info_weight(&p.info)
                            .saturating_add(16)
                            .saturating_add(p.shell_title.as_ref().map_or(0, String::len))
                            .saturating_add(p.uid.len())
                    })
                    .sum::<usize>()
                    .max(256),
                Response::PolicyAudit(entries) => entries
                    .iter()
                    .map(policy_audit_entry_weight)
                    .sum::<usize>()
                    .max(256),
                Response::PendingPromptV2(p) => p.as_ref().map_or(256, |p| {
                    128usize
                        .saturating_add(p.title.len())
                        .saturating_add(p.body.len())
                        .saturating_add(p.request.as_ref().map_or(0, String::len))
                        .saturating_add(p.policy_rule.as_ref().map_or(0, String::len))
                        .max(256)
                }),
                Response::TailnetDiscovered(peers) => peers
                    .iter()
                    .map(|p| {
                        let addrs: usize = p.addrs.iter().map(String::len).sum();
                        96usize
                            .saturating_add(p.name.len())
                            .saturating_add(p.dns_name.len())
                            .saturating_add(addrs)
                            .saturating_add(p.url.as_ref().map_or(0, String::len))
                            .saturating_add(p.via.as_ref().map_or(0, String::len))
                            .saturating_add(p.build.as_ref().map_or(0, String::len))
                            .saturating_add(p.daemon_id.as_ref().map_or(0, String::len))
                            .saturating_add(p.detail.as_ref().map_or(0, String::len))
                    })
                    .sum::<usize>()
                    .max(256),
                Response::HostBook(book) => signed_host_book_weight(book),
                Response::HostBookWriters(writers) => writers
                    .iter()
                    .map(|w| 64usize.saturating_add(w.name.len()).saturating_add(w.pubkey.len()))
                    .sum::<usize>()
                    .max(256),
                Response::ShareCreated { share, secret } => share_info_weight(share)
                    .saturating_add(secret.len())
                    .max(256),
                Response::Shares(shares) => {
                    shares.iter().map(share_info_weight).sum::<usize>().max(256)
                }
                Response::ShareSession(s) => 96usize
                    .saturating_add(s.share_id.as_ref().map_or(0, String::len))
                    .max(256),
                Response::IrohStatus(s) => iroh_status_weight(s),
                Response::IrohRevokeOutcome(o) => {
                    let ids: usize = o
                        .revoked_endpoint_ids
                        .iter()
                        .chain(o.still_statically_allowed.iter())
                        .map(|id| 24usize.saturating_add(id.len()))
                        .sum();
                    iroh_status_weight(&o.status).saturating_add(ids)
                }
                Response::RetiredManagedChat { payload } => payload.len().saturating_add(128),
                Response::RetiredAgentHistory { .. } => 256,
                Response::AgentLaunchOptions(options) => options
                    .iter()
                    .map(|o| {
                        let models: usize = o.models.iter().map(|m| 16usize.saturating_add(m.len())).sum();
                        96usize
                            .saturating_add(o.kind.len())
                            .saturating_add(o.name.len())
                            .saturating_add(o.preset.len())
                            .saturating_add(o.default_model.as_ref().map_or(0, String::len))
                            .saturating_add(models)
                            .saturating_add(o.modes.len().saturating_mul(16))
                    })
                    .sum::<usize>()
                    .max(256),
                Response::HookDecision(d) => match d {
                    thurm_proto::HookDecision::Allow => 64,
                    thurm_proto::HookDecision::Deny { message } => {
                        64usize.saturating_add(message.as_ref().map_or(0, String::len))
                    }
                },
            };
            (false, w)
        }
    }
}

fn iroh_status_weight(s: &thurm_proto::IrohStatus) -> usize {
    let peers: usize = s
        .paired_peers
        .iter()
        .map(|p| {
            48usize
                .saturating_add(p.name.as_ref().map_or(0, String::len))
                .saturating_add(p.endpoint_id.len())
                .saturating_add(p.source.len())
        })
        .sum();
    128usize
        .saturating_add(s.endpoint_id.as_ref().map_or(0, String::len))
        .saturating_add(s.relay_url.as_ref().map_or(0, String::len))
        .saturating_add(s.error.as_ref().map_or(0, String::len))
        .saturating_add(peers)
        .max(256)
}

fn share_info_weight(share: &thurm_proto::ShareInfo) -> usize {
    let pending: usize = share
        .pending_control_requests
        .iter()
        .map(|r| {
            96usize
                .saturating_add(r.share_id.len())
                .saturating_add(r.peer_display.len())
                .saturating_add(r.peer_node.as_ref().map_or(0, String::len))
                .saturating_add(r.reason.as_ref().map_or(0, String::len))
        })
        .sum();
    128usize
        .saturating_add(share.id.len())
        .saturating_add(share.label.as_ref().map_or(0, String::len))
        .saturating_add(pending)
        .max(256)
}

fn event_pane_id(event: &Event) -> Option<PaneId> {
    match event {
        Event::Attach { pane, .. }
        | Event::AttachChunk { pane, .. }
        | Event::AttachDelta { pane, .. }
        | Event::Output { pane, .. }
        | Event::Resized { pane, .. }
        | Event::SizeOwner { pane, .. }
        | Event::PaneExited { pane, .. }
        | Event::PaneClosed { pane }
        | Event::Bell { pane }
        | Event::Notify { pane, .. }
        | Event::NotifyPrompt { pane, .. }
        | Event::NotifyPromptV2 { pane, .. }
        | Event::PaneRead { pane }
        | Event::PanePresence { pane, .. } => Some(*pane),
        Event::PaneInfo(info) => Some(info.id),
        Event::PaneActivity(pa) => Some(pa.info.id),
        Event::PaneTitles(pt) => Some(pt.info.id),
        Event::PaneIdentity(pi) => Some(pi.info.id),
        Event::PaneStatus(ps) => Some(ps.info.id),
        Event::AgentStream(d) => Some(d.pane),
        Event::AgentStreamV2(d) => Some(d.pane),
        Event::ClipboardStore { .. }
        | Event::ClipboardRequest { .. }
        | Event::Ui(_)
        | Event::ConfigReloaded
        | Event::LayoutChanged
        | Event::TailscaleStatusChanged(_)
        | Event::Compressed { .. }
        | Event::Ext { .. }
        | Event::PortsChanged { .. }
        | Event::PortsChangedV2 { .. }
        | Event::ClipboardQuery { .. }
        | Event::ClipboardWrite { .. }
        | Event::ClipboardSpoolReady { .. }
        | Event::TodoChanged { .. }
        | Event::EventDropped { .. }
        | Event::PolicyAuditAdded(_)
        | Event::HostBookUpdated(_)
        | Event::NvimSplit { .. }
        | Event::NvimOpen { .. }
        | Event::ShareControlRequested(_)
        | Event::ShareControlUpdated { .. }
        | Event::ShareRevoked { .. } => None,
    }
}

fn signed_host_book_weight(book: &thurm_proto::SignedHostBook) -> usize {
    let recs: usize = book
        .records
        .iter()
        .map(|r| {
            let host_keys: usize = r.ssh_host_keys.iter().map(String::len).sum();
            let plain_urls: usize = r.plain_urls.iter().map(String::len).sum();
            160usize
                .saturating_add(r.id.len())
                .saturating_add(r.name.len())
                .saturating_add(r.ssh_host.as_ref().map_or(0, String::len))
                .saturating_add(r.ssh_user.as_ref().map_or(0, String::len))
                .saturating_add(r.ssh_target.as_ref().map_or(0, String::len))
                .saturating_add(r.ssh_socket.as_ref().map_or(0, String::len))
                .saturating_add(host_keys)
                .saturating_add(r.tailnet_url.as_ref().map_or(0, String::len))
                .saturating_add(plain_urls)
                .saturating_add(r.daemon_id.as_ref().map_or(0, String::len))
                .saturating_add(r.icon.as_ref().map_or(0, String::len))
                .saturating_add(r.writer_id.len())
        })
        .sum();
    160usize
        .saturating_add(book.book_id.len())
        .saturating_add(book.signing_pubkey.len())
        .saturating_add(book.signature.len())
        .saturating_add(recs)
        .max(256)
}

fn policy_audit_entry_weight(entry: &thurm_proto::PolicyAuditEntry) -> usize {
    128usize
        .saturating_add(entry.agent.len())
        .saturating_add(entry.workspace.as_ref().map_or(0, String::len))
        .saturating_add(entry.repo_root.as_ref().map_or(0, String::len))
        .saturating_add(entry.tool.as_ref().map_or(0, String::len))
        .saturating_add(entry.verbatim_request.as_ref().map_or(0, String::len))
        .saturating_add(entry.rule_name.as_ref().map_or(0, String::len))
        .saturating_add(entry.safety_override.as_ref().map_or(0, String::len))
        .max(256)
}

fn todo_list_weight(list: &thurm_proto::TodoList) -> usize {
    64usize
        .saturating_add(
            list.groups
                .iter()
                .map(|g| {
                    32usize.saturating_add(g.title.len()).saturating_add(
                        g.items
                            .iter()
                            .map(|it| 24usize.saturating_add(it.text.len()))
                            .sum::<usize>(),
                    )
                })
                .sum::<usize>(),
        )
        .max(256)
}

fn pane_info_weight(info: &PaneInfo) -> usize {
    128usize
        .saturating_add(info.title.len())
        .saturating_add(info.cwd.as_ref().map_or(0, String::len))
        .saturating_add(info.foreground.as_ref().map_or(0, |f| {
            32 + f.name.len() + f.argv.iter().map(|s| s.len() + 8).sum::<usize>()
        }))
        .saturating_add(info.agent.as_ref().map_or(0, |a| {
            64 + a.name.len()
                + a.kind.len()
                + a.session_id.as_ref().map_or(0, String::len)
                + a.message.as_ref().map_or(0, String::len)
        }))
        .saturating_add(
            info.git
                .as_ref()
                .map_or(0, |g| 64 + g.root.len() + g.branch.len()),
        )
        .saturating_add(info.programs.len() * 64)
        .max(256)
}

fn port_entries_weight(ports: &[thurm_proto::PortEntry]) -> usize {
    ports
        .iter()
        .map(|p| 32 + p.address.len() + p.command.len())
        .sum::<usize>()
        .max(256)
}

fn port_entries_v2_weight(ports: &[thurm_proto::PortEntryV2]) -> usize {
    ports
        .iter()
        .map(|p| 33 + p.address.len() + p.command.len())
        .sum::<usize>()
        .max(256)
}

fn agent_items_weight(items: &[thurm_proto::AgentItem]) -> usize {
    items
        .iter()
        .map(|i| agent_item_kind_weight(&i.kind))
        .sum::<usize>()
        .max(256)
}

fn agent_items_v2_weight(items: &[thurm_proto::AgentItemV2]) -> usize {
    items
        .iter()
        .map(|i| {
            agent_item_kind_weight(&i.kind).saturating_add(
                i.attachments
                    .iter()
                    .map(|a| match a {
                        thurm_proto::AgentMediaRef::Inline { id, mime, alt, .. } => 96usize
                            .saturating_add(id.len())
                            .saturating_add(mime.len())
                            .saturating_add(alt.as_ref().map_or(0, String::len)),
                        thurm_proto::AgentMediaRef::Path {
                            id,
                            path,
                            cwd,
                            mime,
                            alt,
                        } => 96usize
                            .saturating_add(id.len())
                            .saturating_add(path.len())
                            .saturating_add(cwd.as_ref().map_or(0, String::len))
                            .saturating_add(mime.as_ref().map_or(0, String::len))
                            .saturating_add(alt.as_ref().map_or(0, String::len)),
                    })
                    .sum::<usize>(),
            )
        })
        .sum::<usize>()
        .max(256)
}

fn agent_item_kind_weight(kind: &thurm_proto::AgentItemKind) -> usize {
    match kind {
        thurm_proto::AgentItemKind::User { text }
        | thurm_proto::AgentItemKind::Assistant { text }
        | thurm_proto::AgentItemKind::Thinking { text }
        | thurm_proto::AgentItemKind::Notice { text, .. } => 64 + text.len(),
        thurm_proto::AgentItemKind::ToolCall {
            summary, detail, ..
        } => 96 + summary.len() + detail.as_ref().map_or(0, String::len),
        thurm_proto::AgentItemKind::ToolResult { output, .. } => 96 + output.len(),
        thurm_proto::AgentItemKind::Other { label, text } => 64 + label.len() + text.len(),
    }
}

pub(super) fn resume_record_weight(
    process_name: &str,
    cwd: Option<&str>,
    argv: &[String],
    env_keys: &[String],
) -> usize {
    256 + process_name.len()
        + cwd.map_or(0, str::len)
        + argv.iter().map(|a| a.len() + 8).sum::<usize>()
        + env_keys.iter().map(|k| k.len() + 4).sum::<usize>()
}

/// About what a [`Response::ResumeRecords`] answer takes in memory and on the wire.
pub(super) fn resume_records_weight(list: &[thurm_proto::PaneResumeRecords]) -> usize {
    list.iter()
        .flat_map(|p| &p.records)
        .map(|r| resume_record_weight(&r.process_name, r.cwd.as_deref(), &r.argv, &[]))
        .sum::<usize>()
        .max(256)
}

/// About what a [`Response::ResumeRecordsV2`] answer takes in memory and on the wire.
pub(super) fn resume_records_v2_weight(list: &[thurm_proto::PaneResumeRecordsV2]) -> usize {
    list.iter()
        .flat_map(|p| &p.records)
        .map(|r| resume_record_weight(&r.process_name, r.cwd.as_deref(), &r.argv, &r.env_keys))
        .sum::<usize>()
        .max(256)
}

/// Keep an unsubscribed pane's parsed transcript warm briefly so upward pagination
/// (`AgentStreamPage`) and quick Chat/Diff switches avoid re-parsing the entire JSONL file.
pub(super) const AGENT_STREAM_CACHE_TTL: Duration = Duration::from_secs(60);

pub(super) struct CachedAgentStream {
    pub(super) stream: crate::agent_stream::AgentStream,
    pub(super) last_used: Instant,
    /// True while a live ACP session owns this pane's stream (prevents TTL eviction).
    pub(super) acp_live: bool,
    /// True when this cached stream contains (or contained) ACP transcript items (excluded from Share).
    pub(super) acp_history: bool,
    /// Generation of the owning ACP session (prevents late updates/teardown from reopening/closing a newer stream).
    pub(super) acp_generation: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GuardedWriteOutcome {
    Admitted,
    Closed,
    UserTyped,
    Expired,
}

#[derive(Default)]
pub(super) struct PtyOutboxInner {
    pub(super) queue: VecDeque<(Vec<u8>, usize)>,
    pub(super) queued_bytes: usize,
    pub(super) writer_busy: bool,
    pub(super) closed: bool,
    /// Latched under `mu` whenever a client successfully admits user input (including explicit
    /// `Request::AgentPrompt`), serializing user writes with guarded launcher initial-prompt
    /// admission (`Pane::try_write_launcher_prompt`).
    pub(super) user_typed: bool,
    /// True while a user-input direct write is in flight so a concurrent launcher prompt cannot
    /// slip in before `user_typed` is committed on write completion.
    pub(super) active_user_writer: bool,
}

#[derive(Default)]
pub(super) struct PtyOutbox {
    pub(super) mu: Mutex<PtyOutboxInner>,
    pub(super) cv: parking_lot::Condvar,
}

impl PtyOutbox {
    pub(super) fn close(&self) {
        let mut ob = self.mu.lock();
        ob.closed = true;
        ob.queue.clear();
        ob.queued_bytes = 0;
        self.cv.notify_all();
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PendingInputMeta {
    pub(super) non_empty: bool,
    pub(super) submits: bool,
    pub(super) answers: bool,
    pub(super) client_id: u64,
    pub(super) active_size: bool,
}

impl PendingInputMeta {
    pub(super) fn from_bytes(client_id: u64, active_size: bool, data: &[u8]) -> Self {
        let submits = data.iter().any(|b| matches!(b, b'\r' | b'\n'));
        let answers = submits || matches!(data, [b'0'..=b'9' | b'y' | b'Y' | b'n' | b'N' | 0x1b]);
        Self {
            non_empty: !data.is_empty(),
            submits,
            answers,
            client_id,
            active_size,
        }
    }

    pub(super) fn merge(&mut self, other: Self) {
        self.non_empty |= other.non_empty;
        self.submits |= other.submits;
        self.answers |= other.answers;
        if other.active_size {
            self.client_id = other.client_id;
            self.active_size = true;
        }
    }
}

pub struct Pane {
    pub id: PaneId,
    pub state: Mutex<PaneState>,
    /// Per-pane JSONL transcript parser guarded separately from `state` so file reads,
    /// directory walks, and full-file parses never block PTY output or hooks.
    /// Lock ordering: always acquire `agent_stream` BEFORE `state` (never `state` before
    /// `agent_stream`; `sweep_expired_agent_stream` only uses `try_lock`).
    pub(super) agent_stream: Mutex<Option<CachedAgentStream>>,
    /// Single-flight lock serializing transparent scrollback wake for this pane.
    /// Lock ordering: always acquire `wake_lock` BEFORE `state`.
    pub(super) wake_lock: Mutex<()>,
    /// Deduplicates background `TitleReader::poll()` offload tasks per pane on `agent_stream_pool`.
    pub(super) transcript_poll_queued: AtomicBool,
    /// Deduplicates background `push_agent_stream_delta` offload tasks per pane on `agent_stream_pool`.
    pub(super) agent_stream_queued: AtomicBool,
    /// Marks that a new transcript wake arrived while a delta worker was already in flight.
    pub(super) agent_stream_dirty: AtomicBool,
    /// Marks that a background delta worker saw `agent_stream` locked (e.g. snapshot parse) and
    /// handed catch-up back to the lock holder on unlock.
    pub(super) agent_stream_deferred: AtomicBool,
    /// Monotonic ms timestamp (1-based relative to `Daemon::started_at`, `0` = never) of the last
    /// PTY-output agent stream wake, used for 40 ms coalescing.
    pub(super) last_agent_stream_wake_ms: AtomicU64,
    /// Shared per-pane coordinator for OS transcript watch revisions and permanent retirement.
    pub(super) watch_lifecycle: Arc<crate::transcript_watch::WatchLifecycle>,
    /// Monotonic epoch bumped whenever command blocks on this pane are cleared/reset so in-flight
    /// off-lock command lens parses cannot resurrect deleted blocks.
    pub(super) lens_epoch: AtomicU64,
    /// True once the pane is permanently closed/finalized (distinct from `watch_lifecycle`
    /// retirement, which happens on process exit even for held panes).
    pub(super) lens_closed: AtomicBool,
    /// True while the pane is quarantined for an undoable close (rejects lens commits/renders).
    pub(super) lens_quarantined: AtomicBool,
    pub(super) pty_writer: File,
    pub(super) pty_nonblocking: bool,
    pub(super) pty_outbox: Arc<PtyOutbox>,
    pub(super) attachment_owner: Arc<AtomicU64>,
    pub(super) size_owner: Arc<AtomicU64>,
    pub(super) typed_flag: AtomicBool,
    pub(super) suspended_flag: Arc<AtomicBool>,
    pub(super) pending_meta: Mutex<Option<PendingInputMeta>>,
    pub(super) meta_flush_queued: AtomicBool,
    /// Read from the PTY, not parsed yet.
    pub(super) pipe: Arc<ReadAhead>,
    /// Bounded per-pane spool for large clipboard payloads (strict leaf lock).
    pub(super) clip_spool: Mutex<clip::ClipboardSpool>,
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.pty_outbox.close();
    }
}

impl Pane {
    /// True while command lenses may record pending parses or commit/render views for this pane.
    /// Held panes remain lens-active after their process exits; closed or quarantined panes do not.
    pub(super) fn lens_active(&self) -> bool {
        !self.lens_closed.load(Ordering::Acquire) && !self.lens_quarantined.load(Ordering::Acquire)
    }

    pub fn write(&self, data: Vec<u8>) {
        let _ = self.try_write(data);
    }

    /// Marks user input atomically under `pty_outbox.mu` upon successful write/enqueue of `data`
    /// so background launcher prompt admission (`try_write_launcher_prompt`) cannot slip past user
    /// input.
    pub(super) fn write_user_input(&self, data: Vec<u8>) {
        let _ = self.try_write_user_input(data);
    }

    /// Like [`Pane::try_write`], latching user input under `pty_outbox.mu` only when admission
    /// succeeds (never on closed channel, full outbox, or direct-write error).
    pub(super) fn try_write_user_input(&self, data: Vec<u8>) -> bool {
        if data.is_empty() {
            return true;
        }
        matches!(
            self.try_write_inner_guarded(data, true, None, |_| {}, |_, _| {}),
            GuardedWriteOutcome::Admitted
        )
    }

    /// Atomically checks under `pty_outbox.mu` that no user input has occurred and `deadline` has
    /// not elapsed before admitting `data`.
    pub(super) fn try_write_launcher_prompt(
        &self,
        data: Vec<u8>,
        deadline: Instant,
    ) -> GuardedWriteOutcome {
        self.try_write_inner_guarded(data, false, Some(deadline), |_| {}, |_, _| {})
    }

    pub(super) fn try_write(&self, data: Vec<u8>) -> bool {
        self.try_write_inner(data, |_| {}, |_, _| {})
    }

    pub(super) fn try_write_inner(
        &self,
        data: Vec<u8>,
        before_requeue: impl FnOnce(usize),
        after_requeue: impl FnOnce(&PtyOutboxInner, usize),
    ) -> bool {
        matches!(
            self.try_write_inner_guarded(data, false, None, before_requeue, after_requeue),
            GuardedWriteOutcome::Admitted
        )
    }

    fn try_write_inner_guarded(
        &self,
        data: Vec<u8>,
        mark_user_typed: bool,
        launcher_deadline: Option<Instant>,
        before_requeue: impl FnOnce(usize),
        after_requeue: impl FnOnce(&PtyOutboxInner, usize),
    ) -> GuardedWriteOutcome {
        if data.is_empty() {
            return GuardedWriteOutcome::Admitted;
        }
        {
            let mut ob = self.pty_outbox.mu.lock();
            if let Some(deadline) = launcher_deadline {
                if ob.user_typed
                    || ob.active_user_writer
                    || self.typed_flag.load(Ordering::Acquire)
                {
                    return GuardedWriteOutcome::UserTyped;
                }
                if Instant::now() >= deadline {
                    return GuardedWriteOutcome::Expired;
                }
            }
            if ob.closed {
                return GuardedWriteOutcome::Closed;
            }
            if self.pty_nonblocking && !ob.writer_busy && ob.queue.is_empty() {
                ob.writer_busy = true;
                if mark_user_typed {
                    ob.active_user_writer = true;
                }
            } else {
                if !ob.queue.is_empty()
                    && ob.queued_bytes.saturating_add(data.len()) > MAX_PTY_OUTBOX_BYTES
                {
                    return GuardedWriteOutcome::Closed;
                }
                if mark_user_typed {
                    ob.user_typed = true;
                    self.typed_flag.store(true, Ordering::Release);
                }
                ob.queued_bytes = ob.queued_bytes.saturating_add(data.len());
                ob.queue.push_back((data, 0));
                self.pty_outbox.cv.notify_one();
                return GuardedWriteOutcome::Admitted;
            }
        }

        use std::io::Write;
        let mut offset = 0usize;
        let mut err = false;
        let mut f = &self.pty_writer;
        while offset < data.len() {
            match f.write(&data[offset..]) {
                Ok(0) => {
                    err = true;
                    break;
                }
                Ok(n) => offset += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    err = true;
                    break;
                }
            }
        }
        if offset == data.len() {
            let mut ob = self.pty_outbox.mu.lock();
            ob.writer_busy = false;
            if mark_user_typed {
                ob.active_user_writer = false;
                ob.user_typed = true;
                self.typed_flag.store(true, Ordering::Release);
            }
            if !ob.queue.is_empty() {
                self.pty_outbox.cv.notify_one();
            }
            return GuardedWriteOutcome::Admitted;
        }
        if err {
            let mut ob = self.pty_outbox.mu.lock();
            ob.writer_busy = false;
            if mark_user_typed {
                ob.active_user_writer = false;
            }
            ob.closed = true;
            ob.queue.clear();
            ob.queued_bytes = 0;
            self.pty_outbox.cv.notify_all();
            return GuardedWriteOutcome::Closed;
        }
        before_requeue(offset);
        let mut ob = self.pty_outbox.mu.lock();
        if ob.closed {
            ob.writer_busy = false;
            if mark_user_typed {
                ob.active_user_writer = false;
            }
            self.pty_outbox.cv.notify_all();
            return GuardedWriteOutcome::Closed;
        }
        let rem = data.len() - offset;
        if offset == 0
            && !ob.queue.is_empty()
            && ob.queued_bytes.saturating_add(rem) > MAX_PTY_OUTBOX_BYTES
        {
            ob.writer_busy = false;
            if mark_user_typed {
                ob.active_user_writer = false;
            }
            if !ob.queue.is_empty() {
                self.pty_outbox.cv.notify_one();
            }
            return GuardedWriteOutcome::Closed;
        }
        if mark_user_typed {
            ob.active_user_writer = false;
            ob.user_typed = true;
            self.typed_flag.store(true, Ordering::Release);
        }
        ob.queued_bytes = ob.queued_bytes.saturating_add(rem);
        ob.queue.push_front((data, offset));
        after_requeue(&ob, offset);
        ob.writer_busy = false;
        self.pty_outbox.cv.notify_one();
        GuardedWriteOutcome::Admitted
    }

    pub(super) fn merge_pending_meta(&self, meta: PendingInputMeta) {
        let mut guard = self.pending_meta.lock();
        match &mut *guard {
            Some(existing) => existing.merge(meta),
            None => *guard = Some(meta),
        }
    }

    pub(super) fn take_pending_meta(&self) -> Option<PendingInputMeta> {
        self.pending_meta.lock().take()
    }
}

pub(super) const OUTPUT_RING_BYTES: usize = 4 * 1024 * 1024;
pub(super) const RING_CHUNK_TARGET: usize = 64 * 1024;
pub(super) const MAX_RING_ENTRIES: usize = 4096;
pub(super) const ATTACH_DELTA_CHUNK: usize = 512 * 1024;
pub(super) const INVALIDATE_SEQ_GAP: u64 = 1u64 << 30;

const SEQ_MASK_50: u64 = (1u64 << 50) - 1;
static SEQ_SEED_COUNTER: AtomicU64 = AtomicU64::new(1);

fn random_base_seq() -> u64 {
    use std::io::Read as _;
    let mut buf = [0u8; 8];
    let seeded = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    let raw = if seeded {
        u64::from_le_bytes(buf)
    } else {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let ctr = SEQ_SEED_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        nanos ^ ctr.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (pid << 16)
    };
    (raw & SEQ_MASK_50).max(1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RingEntry {
    Output { start_seq: u64, data: Vec<u8> },
    Resize { seq: u64, size: PaneSize },
}

impl RingEntry {
    fn start_seq(&self) -> u64 {
        match self {
            Self::Output { start_seq, .. } => *start_seq,
            Self::Resize { seq, .. } => *seq,
        }
    }

    fn end_seq(&self) -> u64 {
        match self {
            Self::Output { start_seq, data } => start_seq.saturating_add(data.len() as u64),
            Self::Resize { seq, .. } => seq.saturating_add(1),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DeltaStep {
    Output { end_seq: u64, data: Vec<u8> },
    Resize(PaneSize),
}

/// Bounded per-pane stream ring storing recent VT output bytes and resize transitions keyed by
/// monotonic `u64` stream sequence numbers so reconnecting clients can catch up without a full
/// `Event::Attach` snapshot.
pub(super) struct OutputRing {
    entries: VecDeque<RingEntry>,
    min_seq: u64,
    head_seq: u64,
    total_bytes: usize,
}

impl Default for OutputRing {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputRing {
    pub(super) fn new() -> Self {
        let base = random_base_seq();
        Self {
            entries: VecDeque::new(),
            min_seq: base,
            head_seq: base,
            total_bytes: 0,
        }
    }

    pub(super) fn head_seq(&self) -> u64 {
        self.head_seq
    }

    #[cfg(test)]
    pub(super) fn min_seq(&self) -> u64 {
        self.min_seq
    }

    #[cfg(test)]
    pub(super) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[cfg(test)]
    pub(super) fn entry_count(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(super) fn with_base_seq(base: u64) -> Self {
        let base = base.max(1);
        Self {
            entries: VecDeque::new(),
            min_seq: base,
            head_seq: base,
            total_bytes: 0,
        }
    }

    fn reseed(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
        let base = random_base_seq();
        self.min_seq = base;
        self.head_seq = base;
    }

    fn evict_to_cap(&mut self) {
        while self.total_bytes > OUTPUT_RING_BYTES || self.entries.len() > MAX_RING_ENTRIES {
            let Some(old) = self.entries.pop_front() else {
                self.total_bytes = 0;
                self.min_seq = self.head_seq;
                return;
            };
            if let RingEntry::Output { data, .. } = old {
                self.total_bytes = self.total_bytes.saturating_sub(data.len());
            }
            self.min_seq = self
                .entries
                .front()
                .map_or(self.head_seq, RingEntry::start_seq);
        }
    }

    pub(super) fn push_output(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let Some(new_head) = self.head_seq.checked_add(data.len() as u64) else {
            self.reseed();
            return;
        };
        if data.len() > OUTPUT_RING_BYTES {
            let tail = &data[data.len() - OUTPUT_RING_BYTES..];
            let start_seq = new_head - OUTPUT_RING_BYTES as u64;
            self.entries.clear();
            self.entries.push_back(RingEntry::Output {
                start_seq,
                data: tail.to_vec(),
            });
            self.total_bytes = OUTPUT_RING_BYTES;
            self.min_seq = start_seq;
            self.head_seq = new_head;
            return;
        }
        let coalesced = matches!(
            self.entries.back(),
            Some(RingEntry::Output { data: last, .. })
                if last.len().saturating_add(data.len()) <= RING_CHUNK_TARGET
        );
        if coalesced {
            if let Some(RingEntry::Output { data: last, .. }) = self.entries.back_mut() {
                last.extend_from_slice(data);
            }
        } else {
            self.entries.push_back(RingEntry::Output {
                start_seq: self.head_seq,
                data: data.to_vec(),
            });
        }
        self.total_bytes = self.total_bytes.saturating_add(data.len());
        self.head_seq = new_head;
        self.evict_to_cap();
    }

    pub(super) fn push_resize(&mut self, size: PaneSize) {
        let Some(new_head) = self.head_seq.checked_add(1) else {
            self.reseed();
            return;
        };
        self.entries.push_back(RingEntry::Resize {
            seq: self.head_seq,
            size,
        });
        self.head_seq = new_head;
        self.evict_to_cap();
    }

    /// Invalidates all retained entries after an out-of-band terminal mutation (reset, clear,
    /// or direct `term.print`) and jumps `head_seq` by [`INVALIDATE_SEQ_GAP`] so pre-invalidation
    /// active/attaching clients receiving subsequent output can never drift into `[min_seq, head_seq]`.
    pub(super) fn invalidate(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
        match self.head_seq.checked_add(INVALIDATE_SEQ_GAP) {
            Some(next) => {
                self.head_seq = next;
                self.min_seq = next;
            }
            None => self.reseed(),
        }
    }

    pub(super) fn delta_since(&self, since_seq: u64) -> Option<Vec<DeltaStep>> {
        if since_seq < self.min_seq || since_seq > self.head_seq {
            return None;
        }
        if since_seq == self.head_seq {
            return Some(Vec::new());
        }
        let idx = self.entries.partition_point(|e| e.end_seq() <= since_seq);
        let mut steps = Vec::new();
        let mut pending_out = Vec::new();
        let mut pending_end_seq = since_seq;

        for entry in self.entries.iter().skip(idx) {
            match entry {
                RingEntry::Output { start_seq, data } => {
                    let offset = since_seq.saturating_sub(*start_seq) as usize;
                    let slice = &data[offset..];
                    let mut pos = 0;
                    while pos < slice.len() {
                        let room = ATTACH_DELTA_CHUNK.saturating_sub(pending_out.len());
                        let take = room.min(slice.len() - pos);
                        pending_out.extend_from_slice(&slice[pos..pos + take]);
                        pos += take;
                        pending_end_seq = start_seq + (offset + pos) as u64;
                        if pending_out.len() >= ATTACH_DELTA_CHUNK {
                            steps.push(DeltaStep::Output {
                                end_seq: pending_end_seq,
                                data: std::mem::take(&mut pending_out),
                            });
                        }
                    }
                }
                RingEntry::Resize { seq, size } => {
                    if !pending_out.is_empty() {
                        steps.push(DeltaStep::Output {
                            end_seq: pending_end_seq,
                            data: std::mem::take(&mut pending_out),
                        });
                    }
                    steps.push(DeltaStep::Resize(*size));
                    pending_end_seq = seq + 1;
                }
            }
        }
        if !pending_out.is_empty() {
            steps.push(DeltaStep::Output {
                end_seq: pending_end_seq,
                data: pending_out,
            });
        }
        Some(steps)
    }
}

/// Wire version negotiated per subscription via `SubscribeAgent` vs `SubscribeAgentV2`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentStreamVersion {
    V1,
    V2,
}

/// Handle and terminal generation for a pane's latest persisted encrypted scrollback file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PersistedScrollbackEntry {
    pub(super) handle: crate::persist::SealedScrollbackHandle,
    pub(super) term_generation: u64,
}

pub struct PaneState {
    pub term: Terminal,
    pub pty: Pty,
    pub info: PaneInfo,
    /// Non-reused per-pane session identifier, immutable once minted and preserved across
    /// snapshot restore, undo-close, and in-place daemon upgrade handoff. `None` when an
    /// adopted legacy pane could not mint OS entropy without dropping its live PTY, or while a
    /// migrated legacy UID is still awaiting its first successful snapshot save (`pending_uid`).
    pub(super) uid: Option<String>,
    /// Private migrated UID candidate retained after a transient pre-launch snapshot save failure.
    /// Never exposed via RPCs or events until a subsequent `Store::save` persists it to disk.
    pub(super) pending_uid: Option<String>,
    /// Raw non-empty terminal/shell title (OSC 0/2), preserved even while `info.title`
    /// carries a generated or renamed agent session topic.
    pub(super) shell_title: Option<String>,
    /// Last `shell_title` broadcast to `CAP_PANE_TITLES` clients (for spinner coalescing).
    pub(super) last_broadcast_shell_title: Option<String>,
    pub command: Option<Vec<String>>,
    /// Started via `Request::LaunchAgentPane` direct exec: never persisted as `PaneSnapshot.command`.
    pub(super) direct_launcher: bool,
    /// Provider kind resolved at `Request::LaunchAgentPane` creation (e.g. `"claude"`, `"codex"`),
    /// available even before foreground agent detection completes.
    pub(super) direct_launcher_agent: Option<String>,
    /// True when started in `AgentLaunchMode::FullAccess`: never persists report-supplied
    /// `agent_resume` argv that could retain bypass flags after Full Access is revoked.
    pub(super) direct_launcher_full_access: bool,
    pub(super) shell: Option<String>,
    pub(super) pending_osc52_read: Option<u64>,
    pub hold: bool,
    /// `close_pane` took the pane away and told clients so: its exit says nothing more. Set
    /// under this lock, where `pane_exited` decides, so no PaneInfo can follow PaneClosed.
    pub closed: bool,
    /// Detached from `self.panes` into bounded TTL undo quarantine while its PTY remains live.
    pub(super) quarantined: bool,
    /// Transitioning out of quarantine back into `self.panes` during `undo_close_at`.
    pub(super) restoring: bool,
    /// Monotonic generation incremented on every quarantine entry to detect concurrent re-quarantine.
    pub(super) quarantine_gen: u64,
    pub subscribers: HashMap<u64, Subscriber>,
    /// Clients subscribed to structured agent transcript deltas (`Request::SubscribeAgent` / `Request::SubscribeAgentV2`).
    pub agent_subscribers: HashMap<u64, AgentStreamVersion>,
    /// Number of `SubscribeAgent*` calls currently constructing a snapshot before inserting into
    /// `agent_subscribers`, so watcher callbacks do not tear down the reserved watch mid-subscribe.
    pub(super) pending_agent_subscribes: usize,
    pub terminal_attachment: Option<(u64, PaneSize)>,
    pub(super) attachment_owner_atomic: Arc<AtomicU64>,
    /// Per client, the size it shows the pane at (see `active_size`).
    pub wanted: HashMap<u64, active_size::Wanted>,
    /// The client whose size the pane has now.
    pub size_owner: Option<u64>,
    pub(super) size_owner_atomic: Arc<AtomicU64>,
    /// The phone showing the pane: other clients' `Resize` waits until it lets go.
    pub size_held_by: Option<u64>,
    /// The holder claimed the pane with `OwnPanes`, rather than holding it as a phone.
    pub size_claimed_by: Option<u64>,
    /// Clients that asked for the pane while another held it (`OwnMode::Request`), in the order
    /// they asked: when the holder lets go, the first one still connected claims it.
    pub size_requested_by: Vec<u64>,
    pub agent: AgentTracker,
    pub(super) osc_cwd: Option<String>,
    pub(super) command_started: Option<Instant>,
    pub(super) command_line: Option<String>,
    /// Most recent finished command block ID processed for lens evaluation (prevents blank-Enter re-eval).
    pub(super) last_lens_block_id: Option<u64>,
    /// The unterminated end of what was parsed (an escape sequence cut by a read, or part of a
    /// UTF-8 character): an in-place upgrade replays it into the new terminal ahead of the
    /// rest, which is still in the kernel.
    pub(super) carry: Vec<u8>,
    /// The same for the stream forwarded to clients: an attaching client's copy gets it after
    /// the state, so the output that follows finishes the sequence there instead of showing
    /// its end as text.
    pub(super) forwarded_carry: Vec<u8>,
    /// A line to type into the shell once it is up (an agent or program resume in a shell
    /// without the integration hook): at the shell's first prompt, or when due if the shell
    /// is in the foreground and nobody `typed`.
    pub(super) pending_input: Option<(Instant, Vec<u8>)>,
    /// How many times `pending_input` came due while the shell wasn't in the foreground yet
    /// (its startup files still running): it waits a second more each time, up to
    /// [`PENDING_INPUT_WAITS`].
    pub(super) pending_waits: u32,
    /// A client typed or pasted into the pane.
    pub(super) typed: bool,
    pub(super) shell_integration_seen: bool,
    /// Last git probe: when, for which directory, and whether one is in flight.
    pub(super) git_probe: Option<(Instant, String)>,
    pub(super) git_pending: bool,
    /// Progress the program reported with OSC 9;4 (program status progress shows otherwise).
    pub(super) osc_progress: Option<thurm_proto::Progress>,
    /// When program status reports last caused notifications (see `PROGRAM_ALERTS`).
    pub(super) program_alerts: Vec<Instant>,
    /// The foreground program's display name, for titles (`programs.names`).
    pub(super) program_name: Option<String>,
    /// The title's command word, when it starts the foreground program (`vim` for Neovim).
    pub(super) program_command: Option<String>,
    /// The last `names_program` answer: for which word and program.
    pub(super) command_check: Option<((String, String), bool)>,
    /// The process group that was in the foreground when the program records last changed:
    /// when the shell has the terminal back from it, the records are over (see `monitor`).
    pub(super) programs_pgrp: Option<u32>,
    /// The foreground process group when the output being parsed was read (see `reader_loop`).
    pub(super) output_pgrp: Option<u32>,
    /// Program Resume Protocol (OSC 7577) token, records, and replay tracking.
    pub(super) resume: ProgramResumeState,
    pub(super) compress_activity: u64,
    pub(super) compress_done: bool,
    pub(super) next_attach_gen: u64,
    pub(super) ring: OutputRing,
    pub(super) replay: crate::replay::ReplayRing,
    /// Last user/PTY activity timestamp for idle scrollback suspension.
    pub(super) last_activity: Instant,
    /// Monotonic generation bumped on any terminal/activity mutation to race-guard idle parking.
    pub(super) suspend_epoch: u64,
    /// Idle scrollback suspension state (`Active`, `Suspending`, or `Suspended`).
    pub(super) suspend: suspend::SuspendState,
    /// Atomic mirror of `matches!(suspend, SuspendState::Suspended(_))` for lock-free fast paths.
    pub(super) suspended_flag: Arc<AtomicBool>,
    /// Consecutive off-lock `seal()` failures since last activity/reload (for backoff).
    pub(super) suspend_failures: u32,
    /// Earliest instant another idle suspend attempt may be queued after failures.
    pub(super) suspend_retry_after: Option<Instant>,
    /// Latest persistent encrypted scrollback handle saved for this pane (`<state_dir>/scrollback-sealed`).
    pub(super) persisted_scrollback: Option<PersistedScrollbackEntry>,
    /// Client ID of the verified local `thurm-nvim` session currently owning this pane.
    pub(super) nvim_owner: Option<u64>,
}

impl PaneState {
    pub(super) fn is_hidden(&self) -> bool {
        self.closed || self.quarantined || self.restoring
    }

    pub(super) fn next_gen(&mut self) -> u64 {
        self.next_attach_gen = self.next_attach_gen.wrapping_add(1).max(1);
        self.next_attach_gen
    }

    pub(super) fn invalidate_ring(&mut self) {
        self.ring.invalidate();
        for sub in self.subscribers.values_mut() {
            if matches!(sub.state, SubState::Attaching { .. }) {
                sub.state = SubState::Resync;
            }
        }
    }

    /// Captures an [`AttachSnapshot`] and transitions `targets` to [`SubState::Attaching`] so
    /// the replay stream can be serialized off the `pane.state` lock.
    pub(super) fn prepare_attach(
        &mut self,
        pane: &Arc<Pane>,
        targets: Vec<(Arc<Client>, bool)>,
    ) -> Option<PendingAttach> {
        if self.is_hidden() || targets.is_empty() {
            return None;
        }
        let mut attach_targets = Vec::with_capacity(targets.len());
        for (client, send_size_owner) in targets {
            if client.gone.load(Ordering::Acquire) {
                self.subscribers.remove(&client.id);
                continue;
            }
            let existing_pending_size_owner = self
                .subscribers
                .get(&client.id)
                .is_some_and(|s| s.pending_size_owner);
            let pending_size_owner = existing_pending_size_owner
                || (send_size_owner && client.pane_owner.load(Ordering::Relaxed));
            let generation = self.next_gen();
            self.subscribers.insert(
                client.id,
                Subscriber {
                    state: SubState::Attaching {
                        generation,
                        pending: VecDeque::new(),
                        pending_bytes: 0,
                    },
                    pending_size_owner,
                },
            );
            attach_targets.push(AttachTarget {
                client,
                generation,
                send_size_owner: pending_size_owner,
            });
        }
        if attach_targets.is_empty() {
            return None;
        }
        Some(PendingAttach {
            pane: pane.clone(),
            snap: self.term.capture_attach_snapshot(),
            carry: self.forwarded_carry.clone(),
            size: self.term.size(),
            attach_seq: self.ring.head_seq(),
            targets: attach_targets,
        })
    }

    /// The state an attaching client rebuilds the terminal from, ending inside the sequence
    /// the forwarded output is in the middle of.
    #[allow(dead_code)]
    pub(super) fn attach_state(&mut self) -> Vec<u8> {
        let mut state = self.term.serialize_state();
        state.extend_from_slice(&self.forwarded_carry);
        state
    }
}

/// Selects normal pane startup or a daemon-owned launch for an OSC 7577 resume.
pub(super) enum RestoreLaunch<'a> {
    Normal,
    /// Interactive shell (zsh, bash, fish) whose integration runs `--exec-resume` at its first
    /// prompt.
    Hook {
        exec: &'a Path,
        ticket: &'a str,
    },
    /// Owning process was the PTY's first process: `exec thurmd --exec-resume <ticket>` via
    /// login shell.
    FirstProcess {
        exec: &'a Path,
        ticket: &'a str,
        title: String,
        /// Started instead when the resume fails, so the pane stays with the reason: the
        /// configured shell's program and arguments.
        shell: &'a [String],
    },
    /// Safe server-side agent launch: executes `req.command` directly via `exec` without running a
    /// login shell, using `title` as the initial pane title.
    DirectCommand {
        client: &'a Client,
        builtin_codex: bool,
        title: String,
        provider_kind: String,
        full_access: bool,
    },
}

/// How many seconds a pending resume line waits, past its due time, for a slow shell to come
/// up before it is given up.
pub(super) const PENDING_INPUT_WAITS: u32 = 30;

/// A restored pane's saved program, waiting for the pane's shell to redeem `ticket`
/// ([`Request::TakeResume`]).
pub(crate) struct ResumeTicket {
    pub ticket: String,
    pub pane: PaneId,
    pub spec: ResumeExecSpec,
    pub expires: Instant,
    /// [`resume_policy`] of the configuration that let the program resume: redeemed only while
    /// the configuration still says the same.
    pub policy: String,
}

/// What [`Daemon::install_pane`] needs: a new pane, or one handed over by the previous daemon.
pub(super) struct InstallPane {
    pub(super) term: Terminal,
    pub(super) pty: Pty,
    pub(super) info: PaneInfo,
    pub(super) uid: Option<String>,
    pub(super) pending_uid: Option<String>,
    pub(super) command: Option<Vec<String>>,
    pub(super) direct_launcher: bool,
    pub(super) direct_launcher_agent: Option<String>,
    pub(super) direct_launcher_full_access: bool,
    pub(super) shell: Option<String>,
    pub(super) hold: bool,
    pub(super) osc_cwd: Option<String>,
    pub(super) shell_integration_seen: bool,
    /// Start of a sequence parsed by the image we replaced (see `PaneState::carry`).
    pub(super) carry: Vec<u8>,
    /// What forwarding `carry` gives clients (see `PaneState::forwarded_carry`).
    pub(super) forwarded_carry: Vec<u8>,
    /// The program records' group (see `PaneState::programs_pgrp`).
    pub(super) programs_pgrp: Option<u32>,
    pub(super) program_root_pgrp: Option<u32>,
    /// Program Resume Protocol (OSC 7577) state for this pane.
    pub(super) resume: ProgramResumeState,
    /// A line still to be typed, its waits so far, and whether a client typed (see the
    /// `PaneState` fields): in place before the reader can see the shell's first prompt.
    pub(super) pending_input: Option<(Instant, Vec<u8>)>,
    pub(super) pending_waits: u32,
    pub(super) typed: bool,
}

pub(super) const MAX_TEMP_FILE_BYTES: usize = 32 * 1024 * 1024;
pub(super) const MAX_TEMP_DIR_BYTES: u64 = 128 * 1024 * 1024;

/// Leaf-level epoch notification primitive for event-driven waits (`wait`, `wait_agent_prompt`).
///
/// Lock ordering: `epoch` is strictly a leaf lock — never acquire any other daemon lock while
/// holding `epoch`, so [`StateNotify::notify`] can safely be called from any transition.
pub(super) struct StateNotify {
    waiters: AtomicUsize,
    epoch: Mutex<u64>,
    cond: parking_lot::Condvar,
}

pub(super) struct WaiterGuard<'a>(&'a StateNotify);

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Default for StateNotify {
    fn default() -> Self {
        Self {
            waiters: AtomicUsize::new(0),
            epoch: Mutex::new(0),
            cond: parking_lot::Condvar::new(),
        }
    }
}

impl StateNotify {
    pub(super) fn register(&self) -> WaiterGuard<'_> {
        self.waiters.fetch_add(1, Ordering::SeqCst);
        WaiterGuard(self)
    }

    pub(super) fn snapshot(&self) -> u64 {
        *self.epoch.lock()
    }

    pub(super) fn notify(&self) {
        if self.waiters.load(Ordering::SeqCst) == 0 {
            return;
        }
        let mut g = self.epoch.lock();
        *g = g.wrapping_add(1);
        self.cond.notify_all();
    }

    pub(super) fn wait_until(&self, seen: u64, deadline: Instant) {
        let mut g = self.epoch.lock();
        while *g == seen {
            if self.cond.wait_until(&mut g, deadline).timed_out() {
                break;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct LayoutStore {
    pub(super) json: Option<String>,
    pub(super) rev: u64,
}

pub struct Daemon {
    pub config: RwLock<Config>,
    pub(super) engine: RwLock<EngineConfig>,
    /// System appearance reported by the GUI (dark until told otherwise).
    pub(super) dark: AtomicBool,
    pub(super) agent_defs: RwLock<Vec<AgentDef>>,
    pub(super) program_defs: RwLock<Vec<ProgramDef>>,
    pub(super) panes: Mutex<HashMap<PaneId, Arc<Pane>>>,
    pub(super) clients: Mutex<HashMap<u64, Arc<Client>>>,
    /// Held while a push registration is admitted and while `RevokePhone` drops connections:
    /// a connection is either revoked before its registration (which it then refuses) or
    /// registers before the revocation (which then forgets it), never half of each.
    pub(super) push_admission: Mutex<()>,
    /// Byte streams: tickets not yet used, and the count open.
    pub streams: crate::streams::Streams,
    /// Watches the ports panes listen on while a client wants to hear of them.
    pub ports: crate::ports::Watcher,
    /// Files coming in and going out on streams.
    pub transfers: crate::transfer::Transfers,
    pub(super) layout: Mutex<LayoutStore>,
    todos: Mutex<todos::TodoStore>,
    todo_save_pending: AtomicBool,
    todo_save_scheduled: AtomicBool,
    todo_save_lock: Mutex<()>,
    policy_audit: Mutex<crate::policy_audit::PolicyAuditStore>,
    policy_audit_save_pending: AtomicBool,
    policy_audit_save_scheduled: AtomicBool,
    policy_audit_save_lock: Mutex<()>,
    pub(super) host_book: Mutex<crate::host_book::HostBookStore>,
    host_book_save_pending: AtomicBool,
    host_book_save_scheduled: AtomicBool,
    host_book_save_lock: Mutex<()>,
    host_book_config_synced: AtomicBool,
    host_book_sync_lock: Mutex<()>,
    pub(super) next_pane: AtomicU64,
    pub(super) next_client: AtomicU64,
    /// Orders pane input across remote desktop apps ([`Client::remote_ui_used`]).
    pub(super) remote_ui_uses: AtomicU64,
    pub(super) next_layout: AtomicU64,
    pending_layouts: Mutex<HashMap<u64, layouts::PendingLayout>>,
    pub(super) git_tx: crossbeam_channel::Sender<(PaneId, String)>,
    pub(super) git_rx: crossbeam_channel::Receiver<(PaneId, String)>,
    pub(super) git_shutdown_tx: Mutex<Option<crossbeam_channel::Sender<()>>>,
    pub(super) git_shutdown_rx: crossbeam_channel::Receiver<()>,
    pub(super) ai: ai::Model,
    pub(super) ai_tx: Sender<AiJob>,
    pub(super) request_pool: WorkerPool,
    pub(super) wait_pool: WorkerPool,
    pub(super) clipboard_pool: WorkerPool,
    pub(super) hook_pool: WorkerPool,
    pub(super) agent_stream_pool: WorkerPool,
    /// Live ACP (Agent Client Protocol) sessions keyed by pane id.
    pub(crate) acp: Arc<crate::acp::AcpManager>,
    /// OS-native filesystem watcher (`kqueue` / `inotify`) for active subscribed transcripts.
    pub(super) transcript_watcher: Arc<crate::transcript_watch::TranscriptWatcher>,
    /// Single lazily-spawned trailing timer for suppressed 40 ms PTY-output wakes.
    pty_wake_scheduler: Arc<PtyWakeScheduler>,
    /// Daemon start instant for lock-free monotonic millisecond timestamps.
    pub(super) started_at: Instant,
    #[cfg(test)]
    pub(super) test_after_delta_sync_hook: TestPaneHook,
    #[cfg(test)]
    pub(super) test_before_busy_handoff_release_hook: TestPaneHook,
    #[cfg(test)]
    pub(super) test_before_agent_refresh_apply_hook: TestPaneHook,
    #[cfg(test)]
    pub(super) test_prompt_discovery_hook: TestPaneHook,
    #[cfg(test)]
    pub(super) test_before_prompt_write_hook: TestPaneHook,
    #[cfg(test)]
    test_before_launch_exit: TestPaneHook,
    #[cfg(test)]
    test_before_launch_publish: TestPaneHook,
    #[cfg(test)]
    pub(super) test_home_override: Mutex<Option<PathBuf>>,
    pub(super) save_pool: WorkerPool,
    pub(super) suspend_pool: WorkerPool,
    pub(super) push_pool: WorkerPool,
    /// Copies of iOS builds, one at a time, away from the requests an app waits for.
    pub(super) ios_pool: WorkerPool,
    launch_pool: WorkerPool,
    /// Refuse launches before the final save while existing panes still record normal exits.
    launch_admission_closed: AtomicBool,
    /// Readers span admitted PTY spawn through pane registration. Shutdown drains
    /// them before taking save_lock, without holding any client or config lock.
    launch_publication: RwLock<()>,
    launch_drain_timed_out: AtomicBool,
    pub(super) launcher_prompt_pool: WorkerPool,
    /// Ephemeral AES-256-GCM store for parked pane scrollback (`<state_dir>/suspend`).
    pub(super) seal_store: Option<Arc<crate::sealfile::SealStore>>,
    /// Opt-in cross-reboot AES-256-GCM store for persisted scrollback (`<state_dir>/scrollback-sealed`).
    /// Never locked across compression, crypto, Keychain/keyring I/O, disk I/O, or `pane.state`.
    pub(super) persistent_seal: Mutex<Option<Arc<crate::sealfile::PersistentSealStore>>>,
    /// Monotonic epoch bumped whenever persistent-scrollback settings change in [`Daemon::apply_config`].
    pub(super) persist_scrollback_epoch: AtomicU64,
    #[cfg(test)]
    pub(super) persistent_keyring: Arc<dyn crate::sealfile::KeyringBackend>,
    /// Agent notices to paired phones (declared AFTER worker pools so `push_pool` drains and
    /// joins its worker before `Daemon`'s `Arc<Pusher>` field drops).
    pub(super) push: Arc<crate::push::Pusher>,
    /// iOS builds kept for phones to install (`thurm ios`).
    pub(super) ios_builds: crate::ios_builds::IosBuilds,
    /// Serving over Tailscale.
    pub tailnet: Arc<crate::tailnet::Tailnet>,
    #[cfg(test)]
    test_ssh_peer_pids: Mutex<HashSet<u32>>,
    #[cfg(test)]
    launcher_tool_dirs: std::sync::OnceLock<Vec<PathBuf>>,
    #[cfg(test)]
    pub(super) fail_next_launcher_prompt_submit: AtomicBool,
    /// Shared count of connected Unix, WireGuard, and Iroh clients against `MAX_ACTIVE_CLIENTS`.
    pub active_clients: Arc<AtomicUsize>,
    /// Serving directly over userspace WireGuard (`[wireguard.listen]`).
    pub wireguard: Arc<crate::wireguard::WireGuardServer>,
    /// Serving peer-to-peer over Iroh QUIC (`[iroh.listen]`).
    pub iroh: Arc<crate::iroh::IrohServer>,
    /// Panes with a notification nobody has read yet (see `pane_read`).
    pub(super) unread: Mutex<HashSet<PaneId>>,
    pub(super) ai_rx: Receiver<AiJob>,
    pub(super) store: Option<Store>,
    /// One session save at a time: the monitor's autosave, SIGTERM, upgrades and requests.
    pub(super) save_lock: Mutex<()>,
    pub(super) readers: ReaderGate,
    pub socket: PathBuf,
    pub(super) state_dir: PathBuf,
    pub(super) integration_dir: Option<PathBuf>,
    pub(super) session_dirty: AtomicBool,
    /// An OSC 7577 record was set or removed, or a pane closed: the monitor saves on its next
    /// tick, off the thread that parses output.
    pub(super) resume_save_due: AtomicBool,
    /// Restored panes' saved programs waiting for their shell (see [`ResumeTicket`]).
    pub(super) resume_tickets: Mutex<Vec<ResumeTicket>>,
    /// An in-place upgrade has captured the panes for the next image, which does not resume
    /// what is still pending: until the exec, or until the upgrade gives up, no resume line is
    /// typed and no ticket redeemed (see [`Daemon::set_handing_over`]). Changed only under
    /// `resume_tickets`' lock, which redemption holds while it checks it.
    pub(super) handing_over: AtomicBool,
    /// Set when [`Daemon::apply_config`] skips WireGuard/Iroh listener reconfiguration because an
    /// in-place upgrade handoff is underway, so abort cleanup replays the latest stored config.
    pub(super) listener_reload_deferred: AtomicBool,
    /// Serializes `apply_config`'s config publication + listener-config apply/defer decision with
    /// upgrade-abort replay (`reapply_deferred_listener_configs` and abort restore guards) so an
    /// older replay snapshot can never overwrite a newer concurrent reload.
    pub(super) listener_config_lock: Mutex<()>,
    /// Signalled (with `resume_tickets`' lock) when an upgrade gives up: redemptions waiting
    /// for its outcome go on.
    pub(super) handover_ended: parking_lot::Condvar,
    pub(super) restored: AtomicBool,
    /// `restore_session` or `adopt` is still installing panes: a snapshot written now would
    /// lack the rest of them and the layout, so saves wait (the session stays dirty).
    pub(super) loading: AtomicBool,
    pub shutdown: AtomicBool,
    /// Shutdown has started: `pane_exited` / `monitor` stop mutating
    /// panes or snapshots while client replies still flush (`main.rs` exits on `shutdown`).
    pub shutting_down: AtomicBool,
    /// SIGTERM/SIGINT arrived. Shells dying from here on are part of the teardown (quitting
    /// the app that spawned us signals its whole tree at once) and stay in the saved session.
    pub stopping: Arc<AtomicBool>,
    /// Panes whose shell died less than `TEARDOWN_GRACE` ago, for a teardown save that
    /// lands just after (they close for the clients at once).
    pub(super) just_exited: Mutex<Vec<(Arc<Pane>, Instant)>>,
    /// When a save first saw `stopping`: the end of the teardown window.
    pub(super) stopped_at: std::sync::OnceLock<Instant>,
    pub(super) last_activity: Mutex<Instant>,
    /// The panes UIs focused (`thurm focused`).
    pub(super) focus: Mutex<focus::FocusLog>,
    /// Actions, key bindings and event subscriptions of the extension API.
    pub(super) ext: ext::Ext,
    /// The plugins and scripts the daemon runs.
    pub(super) plugins: plugins::Plugins,
    pub(super) save_queued: AtomicBool,
    pub(super) state_notify: StateNotify,
    pub(super) shutdown_wake: (Mutex<bool>, parking_lot::Condvar),
    pub(super) next_clip: AtomicU64,
    /// Clipboard tools' pastes waiting for an app's answer.
    pending_clips: Mutex<HashMap<u64, clip::PendingClip>>,
    /// The pastes on threads of their own, at most `clip::MAX_PENDING`.
    clip_slots: Arc<clip::Slots>,
    /// The clipboard bytes on their way, at most `clip::max_held()`.
    clip_bytes: Arc<clip::Slots>,
    /// Total clipboard bytes currently spooled across all panes.
    pub(super) spool_bytes: Arc<AtomicUsize>,
    /// Bounded, caller-scoped TTL cache for idempotent pane creation requests.
    idempotency: idempotency::IdempotencyCache,
    /// Bounded, caller-scoped TTL quarantine for undoable pane closes.
    undo_quarantine: undo::UndoQuarantine,
    /// Ephemeral scoped share tokens (`CAP_SHARE`).
    shares: share::ShareRegistry,
    /// Bounded per-pane live peer presence (`CAP_PRESENCE`).
    presence: Mutex<share::PresenceRegistry>,
}

#[cfg(test)]
type TestPaneHook = Mutex<Option<Arc<dyn Fn(PaneId) + Send + Sync>>>;

#[cfg(test)]
use panes::PtyWakeDecision;
use panes::PtyWakeScheduler;

impl Drop for Daemon {
    fn drop(&mut self) {
        self.notify_shutdown();
        self.plugins.notify_stop();
        self.request_pool.shutdown();
        self.wait_pool.shutdown();
        self.clipboard_pool.shutdown();
        self.hook_pool.shutdown();
        self.agent_stream_pool.shutdown();
        self.save_pool.shutdown();
        self.suspend_pool.shutdown();
        self.push_pool.shutdown();
        self.ios_pool.shutdown();
        self.launcher_prompt_pool.shutdown();
        if let Some(store) = &self.seal_store {
            let _ = store.sweep_stale_files();
        }
    }
}

impl Daemon {
    pub fn new(
        config: Config,
        socket: PathBuf,
        state_dir: PathBuf,
        stopping: Arc<AtomicBool>,
    ) -> Arc<Daemon> {
        Self::new_inner(
            config,
            socket,
            state_dir,
            stopping,
            #[cfg(test)]
            Arc::new(crate::sealfile::InMemoryKeyring::new()),
        )
    }

    #[cfg(test)]
    pub(super) fn new_with_keyring(
        config: Config,
        socket: PathBuf,
        state_dir: PathBuf,
        stopping: Arc<AtomicBool>,
        keyring: Arc<dyn crate::sealfile::KeyringBackend>,
    ) -> Arc<Daemon> {
        Self::new_inner(config, socket, state_dir, stopping, keyring)
    }

    fn build_persistent_seal_store(
        state_dir: &Path,
        #[cfg(test)] keyring: &Arc<dyn crate::sealfile::KeyringBackend>,
    ) -> std::io::Result<Arc<crate::sealfile::PersistentSealStore>> {
        #[cfg(test)]
        {
            Ok(Arc::new(
                crate::sealfile::PersistentSealStore::with_keyring(
                    state_dir.to_path_buf(),
                    Arc::clone(keyring),
                ),
            ))
        }
        #[cfg(not(test))]
        {
            crate::sealfile::PersistentSealStore::new(state_dir.to_path_buf()).map(Arc::new)
        }
    }

    pub(super) fn create_persistent_seal_store(
        &self,
    ) -> std::io::Result<Arc<crate::sealfile::PersistentSealStore>> {
        Self::build_persistent_seal_store(
            &self.state_dir,
            #[cfg(test)]
            &self.persistent_keyring,
        )
    }

    fn ensure_private_state_dir(state_dir: &Path) {
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state_dir)
        {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                log::warn!("cannot create private state dir {}: {e}", state_dir.display());
                return;
            }
        }
        let Ok(dir_c) = std::ffi::CString::new(state_dir.as_os_str().as_bytes()) else {
            return;
        };
        let fd = unsafe {
            libc::open(
                dir_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            log::warn!(
                "cannot open state dir {}: {}",
                state_dir.display(),
                std::io::Error::last_os_error()
            );
            return;
        }
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(std::os::fd::AsRawFd::as_raw_fd(&owned), &mut st) } != 0 {
            return;
        }
        let uid = unsafe { libc::geteuid() };
        if st.st_uid == uid && (st.st_mode & 0o077) != 0 {
            let mode = (st.st_mode & 0o700) as libc::mode_t;
            if unsafe { libc::fchmod(std::os::fd::AsRawFd::as_raw_fd(&owned), mode) } != 0 {
                log::warn!(
                    "cannot tighten permissions on state dir {}: {}",
                    state_dir.display(),
                    std::io::Error::last_os_error()
                );
            }
        }
    }

    fn wipe_persistent_dir_at(
        state_dir: &Path,
        store: Option<&crate::sealfile::PersistentSealStore>,
    ) -> usize {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        let mut removed = 0usize;
        if let Some(s) = store
            && let Ok(n) = s.wipe_all_persistent()
        {
            removed = removed.saturating_add(n);
        }
        let Ok(state_c) = std::ffi::CString::new(state_dir.as_os_str().as_bytes()) else {
            return removed;
        };
        let state_fd_raw = unsafe {
            libc::open(
                state_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if state_fd_raw < 0 {
            return removed;
        }
        let state_fd = unsafe { OwnedFd::from_raw_fd(state_fd_raw) };
        let mut state_st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(state_fd.as_raw_fd(), &mut state_st) } != 0
            || state_st.st_uid != unsafe { libc::geteuid() }
        {
            return removed;
        }
        let sub_c = std::ffi::CString::new("scrollback-sealed").expect("static");
        let sub_fd_raw = unsafe {
            libc::openat(
                state_fd.as_raw_fd(),
                sub_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if sub_fd_raw < 0 {
            let err = std::io::Error::last_os_error();
            let errno = err.raw_os_error().unwrap_or(0);
            if (errno == libc::ELOOP || errno == libc::ENOTDIR)
                && unsafe { libc::unlinkat(state_fd.as_raw_fd(), sub_c.as_ptr(), 0) } == 0
            {
                removed = removed.saturating_add(1);
            }
            return removed;
        }
        let sub_fd = unsafe { OwnedFd::from_raw_fd(sub_fd_raw) };
        let mut sub_st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(sub_fd.as_raw_fd(), &mut sub_st) } != 0
            || sub_st.st_uid != unsafe { libc::geteuid() }
        {
            return removed;
        }
        let dup_fd = unsafe { libc::dup(sub_fd.as_raw_fd()) };
        if dup_fd >= 0 {
            let dirp = unsafe { libc::fdopendir(dup_fd) };
            if dirp.is_null() {
                unsafe { libc::close(dup_fd) };
            } else {
                loop {
                    let ent = unsafe { libc::readdir(dirp) };
                    if ent.is_null() {
                        break;
                    }
                    let name_c = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
                    let bytes = name_c.to_bytes();
                    if bytes == b"." || bytes == b".." {
                        continue;
                    }
                    if unsafe { libc::unlinkat(sub_fd.as_raw_fd(), name_c.as_ptr(), 0) } == 0
                        || unsafe {
                            libc::unlinkat(sub_fd.as_raw_fd(), name_c.as_ptr(), libc::AT_REMOVEDIR)
                        } == 0
                    {
                        removed = removed.saturating_add(1);
                    }
                }
                unsafe { libc::closedir(dirp) };
            }
        }
        drop(sub_fd);
        let _ = unsafe { libc::unlinkat(state_fd.as_raw_fd(), sub_c.as_ptr(), libc::AT_REMOVEDIR) };
        removed
    }

    pub(super) fn wipe_persistent_scrollback_dir(&self) -> usize {
        let store = self.persistent_seal.lock().clone().or_else(|| {
            self.create_persistent_seal_store()
                .map_err(|e| log::warn!("persistent scrollback wipe unavailable: {e}"))
                .ok()
        });
        Self::wipe_persistent_dir_at(&self.state_dir, store.as_deref())
    }

    fn new_inner(
        config: Config,
        socket: PathBuf,
        state_dir: PathBuf,
        stopping: Arc<AtomicBool>,
        #[cfg(test)] persistent_keyring: Arc<dyn crate::sealfile::KeyringBackend>,
    ) -> Arc<Daemon> {
        let integration_dir = shell::install_integration(&state_dir)
            .map_err(|e| log::warn!("shell integration unavailable: {e}"))
            .ok();
        persist::remove_old_scrollback(&state_dir);
        let seal_store = match crate::sealfile::SealStore::new(state_dir.join("suspend")) {
            Ok(store) => {
                if let Err(e) = store.sweep_stale_files() {
                    log::warn!("failed to sweep stale suspended scrollback files: {e}");
                }
                Some(Arc::new(store))
            }
            Err(e) => {
                log::warn!("scrollback suspension unavailable: {e}");
                None
            }
        };
        let persistent_enabled = config.session.persist
            && config.session.persist_scrollback_encrypted
            && config.session.persist_scrollback_ttl_secs > 0;
        let persistent_seal = if persistent_enabled {
            Self::ensure_private_state_dir(&state_dir);
            match Self::build_persistent_seal_store(
                &state_dir,
                #[cfg(test)]
                &persistent_keyring,
            ) {
                Ok(store) => Some(store),
                Err(e) => {
                    log::warn!("persistent encrypted scrollback unavailable: {e}");
                    None
                }
            }
        } else {
            let store = Self::build_persistent_seal_store(
                &state_dir,
                #[cfg(test)]
                &persistent_keyring,
            )
            .ok();
            Self::wipe_persistent_dir_at(&state_dir, store.as_deref());
            None
        };
        let store = config
            .session
            .persist
            .then(|| Store::new(state_dir.clone()));
        let git_channel = crossbeam_channel::bounded(256);
        let git_shutdown = crossbeam_channel::bounded(0);
        let ai_channel = crossbeam_channel::bounded(64);
        let push = Arc::new(crate::push::Pusher::new(&state_dir, config.push.enabled));
        push.set_configured_relay(&config.push.relay);
        let ios_builds = crate::ios_builds::IosBuilds::open(&state_dir, &config.ios);
        let tailnet = crate::tailnet::Tailnet::new(socket.clone(), state_dir.join("tailscale"));
        let active_clients = Arc::new(AtomicUsize::new(0));
        let wireguard = Arc::new(crate::wireguard::WireGuardServer::new(Arc::clone(
            &active_clients,
        )));
        #[cfg(not(test))]
        let iroh = {
            let iroh_dir = thurm_config::config_dir();
            let exe = {
                #[cfg(target_os = "linux")]
                {
                    std::env::current_exe()
                        .map_err(|e| e.to_string())
                        .and_then(crate::upgrade::resolve_deleted_exe)
                }
                #[cfg(not(target_os = "linux"))]
                {
                    std::env::current_exe().map_err(|e| e.to_string())
                }
            };
            match exe {
                Ok(exe) => Arc::new(crate::iroh::IrohServer::new_isolated(
                    Arc::clone(&active_clients),
                    iroh_dir,
                    exe,
                )),
                Err(e) => {
                    let msg = format!("locating thurmd for isolated iroh helper failed: {e}");
                    log::warn!("{msg}; leaving Iroh listener disabled instead of running in-process");
                    Arc::new(crate::iroh::IrohServer::new_isolated_unavailable(
                        Arc::clone(&active_clients),
                        iroh_dir,
                        msg,
                    ))
                }
            }
        };
        #[cfg(test)]
        let iroh = Arc::new(crate::iroh::IrohServer::new_in_dir(
            Arc::clone(&active_clients),
            state_dir.join("iroh"),
        ));
        let policy_audit_max = config.agents.policy.audit_max_entries;
        let ai = ai::Model::new();
        ai.configure(config.ai.clone());
        let watcher_daemon: Arc<std::sync::OnceLock<std::sync::Weak<Daemon>>> =
            Arc::new(std::sync::OnceLock::new());
        let watcher_ref = Arc::clone(&watcher_daemon);
        let transcript_watcher = Arc::new(crate::transcript_watch::TranscriptWatcher::new(
            crate::transcript_watch::DEFAULT_MAX_WATCH_FDS,
            Arc::new(move |pane_id| {
                if let Some(d) = watcher_ref.get().and_then(std::sync::Weak::upgrade) {
                    d.on_transcript_watch_event(pane_id);
                }
            }),
        ));
        let pty_wake_ref = Arc::clone(&watcher_daemon);
        let pty_wake_scheduler = Arc::new(PtyWakeScheduler::new(Arc::new(move |pane_id| {
            if let Some(d) = pty_wake_ref.get().and_then(std::sync::Weak::upgrade) {
                d.on_trailing_pty_wake(pane_id);
            }
        })));
        let daemon = Arc::new(Daemon {
            engine: RwLock::new(EngineConfig::from_config(&config, true)),
            dark: AtomicBool::new(true),
            agent_defs: RwLock::new(config.agent_defs()),
            program_defs: RwLock::new(config.program_defs()),
            config: RwLock::new(config),
            panes: Mutex::new(HashMap::new()),
            clients: Mutex::new(HashMap::new()),
            push_admission: Mutex::new(()),
            streams: Default::default(),
            ports: Default::default(),
            // On the state directory's disk: the socket's runtime directory is often a small
            // memory-backed one.
            transfers: crate::transfer::Transfers::new(state_dir.join("drops")),
            layout: Mutex::new(LayoutStore::default()),
            todos: Mutex::new(todos::TodoStore::load(&state_dir)),
            todo_save_pending: AtomicBool::new(false),
            todo_save_scheduled: AtomicBool::new(false),
            todo_save_lock: Mutex::new(()),
            policy_audit: Mutex::new(crate::policy_audit::PolicyAuditStore::load(
                &state_dir,
                policy_audit_max,
            )),
            policy_audit_save_pending: AtomicBool::new(false),
            policy_audit_save_scheduled: AtomicBool::new(false),
            policy_audit_save_lock: Mutex::new(()),
            host_book: Mutex::new(crate::host_book::HostBookStore::load(&state_dir)),
            host_book_save_pending: AtomicBool::new(false),
            host_book_save_scheduled: AtomicBool::new(false),
            host_book_save_lock: Mutex::new(()),
            host_book_config_synced: AtomicBool::new(false),
            host_book_sync_lock: Mutex::new(()),
            next_pane: AtomicU64::new(1),
            next_client: AtomicU64::new(1),
            remote_ui_uses: AtomicU64::new(0),
            next_layout: AtomicU64::new(1),
            pending_layouts: Mutex::new(HashMap::new()),
            git_tx: git_channel.0,
            git_rx: git_channel.1,
            git_shutdown_tx: Mutex::new(Some(git_shutdown.0)),
            git_shutdown_rx: git_shutdown.1,
            ai,
            ai_tx: ai_channel.0,
            request_pool: WorkerPool::new("request", 32, 96),
            wait_pool: WorkerPool::with_idle_timeout("wait", 64, 0, Some(Duration::from_secs(5))),
            clipboard_pool: WorkerPool::with_idle_timeout(
                "clipboard",
                64,
                0,
                Some(Duration::from_secs(5)),
            ),
            hook_pool: WorkerPool::new("hook", 16, 48),
            agent_stream_pool: WorkerPool::new("agent-stream-bg", 4, 64),
            acp: Arc::new(crate::acp::AcpManager::new()),
            transcript_watcher,
            pty_wake_scheduler,
            started_at: Instant::now(),
            #[cfg(test)]
            test_after_delta_sync_hook: Mutex::new(None),
            #[cfg(test)]
            test_before_busy_handoff_release_hook: Mutex::new(None),
            #[cfg(test)]
            test_before_agent_refresh_apply_hook: Mutex::new(None),
            #[cfg(test)]
            test_prompt_discovery_hook: Mutex::new(None),
            #[cfg(test)]
            test_before_prompt_write_hook: Mutex::new(None),
            #[cfg(test)]
            test_before_launch_exit: Mutex::new(None),
            #[cfg(test)]
            test_before_launch_publish: Mutex::new(None),
            #[cfg(test)]
            test_home_override: Mutex::new(None),
            save_pool: WorkerPool::new("session-save", 1, 2),
            suspend_pool: WorkerPool::new("idle-suspend", 1, 64),
            push_pool: WorkerPool::new("push-dispatch", 1, 256),
            ios_pool: WorkerPool::new("ios-builds-copy", 1, 16),
            launch_pool: WorkerPool::new("agent-launch", 8, 24),
            launch_admission_closed: AtomicBool::new(false),
            launch_publication: RwLock::new(()),
            launch_drain_timed_out: AtomicBool::new(false),
            launcher_prompt_pool: WorkerPool::with_idle_timeout(
                "agent-launch-prompt",
                16,
                16,
                Some(Duration::from_secs(5)),
            ),
            seal_store,
            persistent_seal: Mutex::new(persistent_seal),
            persist_scrollback_epoch: AtomicU64::new(0),
            #[cfg(test)]
            persistent_keyring,
            push,
            ios_builds,
            tailnet,
            #[cfg(test)]
            test_ssh_peer_pids: Mutex::new(HashSet::new()),
            #[cfg(test)]
            launcher_tool_dirs: Default::default(),
            #[cfg(test)]
            fail_next_launcher_prompt_submit: AtomicBool::new(false),
            active_clients,
            wireguard,
            iroh,
            unread: Mutex::new(HashSet::new()),
            ai_rx: ai_channel.1,
            store,
            save_lock: Mutex::new(()),
            readers: ReaderGate::new().expect("reader gate pipe"),
            socket,
            state_dir: state_dir.clone(),
            integration_dir,
            session_dirty: AtomicBool::new(false),
            resume_save_due: AtomicBool::new(false),
            handing_over: AtomicBool::new(false),
            listener_reload_deferred: AtomicBool::new(false),
            listener_config_lock: Mutex::new(()),
            handover_ended: parking_lot::Condvar::new(),
            resume_tickets: Mutex::new(Vec::new()),
            restored: AtomicBool::new(false),
            loading: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            stopping,
            just_exited: Mutex::new(Vec::new()),
            stopped_at: std::sync::OnceLock::new(),
            last_activity: Mutex::new(Instant::now()),
            focus: Mutex::new(focus::FocusLog::default()),
            ext: ext::Ext::new(&state_dir),
            plugins: plugins::Plugins::default(),
            save_queued: AtomicBool::new(false),
            state_notify: StateNotify::default(),
            shutdown_wake: (Mutex::new(false), parking_lot::Condvar::new()),
            next_clip: AtomicU64::new(1),
            pending_clips: Mutex::new(HashMap::new()),
            clip_slots: Arc::default(),
            clip_bytes: Arc::default(),
            spool_bytes: Arc::default(),
            idempotency: idempotency::IdempotencyCache::new(
                idempotency::IDEMPOTENCY_MAX_ENTRIES,
                idempotency::IDEMPOTENCY_MAX_ENTRIES_PER_SCOPE,
                idempotency::IDEMPOTENCY_TTL,
            ),
            undo_quarantine: undo::UndoQuarantine::new(
                undo::MAX_UNDO_PER_SCOPE,
                undo::MAX_UNDO_GLOBAL,
                undo::MAX_UNDO_PANES_GLOBAL,
            ),
            shares: share::ShareRegistry::default(),
            presence: Mutex::new(share::PresenceRegistry::default()),
        });
        let _ = watcher_daemon.set(Arc::downgrade(&daemon));
        daemon.wireguard.bind_daemon(&daemon);
        daemon.iroh.bind_daemon(&daemon);
        daemon.ext_config_applied();
        daemon
    }

    pub(super) fn monotonic_ms_nonzero(&self) -> u64 {
        let elapsed = self.started_at.elapsed().as_millis().min((u64::MAX - 1) as u128) as u64;
        elapsed + 1
    }

    pub fn pane(&self, id: PaneId) -> Option<Arc<Pane>> {
        self.panes.lock().get(&id).cloned()
    }

    pub(super) fn all_panes(&self) -> Vec<Arc<Pane>> {
        let mut v: Vec<_> = self.panes.lock().values().cloned().collect();
        v.sort_by_key(|p| p.id);
        v
    }

    fn close_launch_admission(&self) {
        self.launch_admission_closed.store(true, Ordering::Release);
        self.launch_pool.shutdown();
        if !self.launch_drain_timed_out.load(Ordering::Acquire)
            && self
                .launch_publication
                .try_write_for(Duration::from_secs(2))
                .is_none()
        {
            // A stuck spawn must neither stall shutdown nor publish after the snapshot.
            self.launch_drain_timed_out.store(true, Ordering::Release);
            log::warn!("timed out draining agent launches during shutdown");
        }
    }

    pub fn notify_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.shutting_down.store(true, Ordering::Release);
        self.close_launch_admission();
        self.pty_wake_scheduler.shutdown();
        self.transcript_watcher.shutdown();
        self.wireguard.stop();
        self.iroh.stop();
        self.drain_undo_quarantine();
        self.acp.shutdown();
        for pane in self.all_panes() {
            let stale = pane.state.lock().take_suspended_file();
            self.remove_sealed_file(stale);
        }
        if let Some(store) = &self.seal_store {
            let _ = store.sweep_stale_files();
        }
        let (persist_cfg, persist_enc, persist_ttl) = {
            let c = self.config.read();
            (
                c.session.persist,
                c.session.persist_scrollback_encrypted,
                c.session.persist_scrollback_ttl_secs,
            )
        };
        if !persist_cfg || !persist_enc || persist_ttl == 0 {
            self.wipe_persistent_scrollback_dir();
        }
        self.flush_policy_audit();
        self.flush_host_book_best_effort();
        self.wake_shutdown_waiters();
        self.state_notify.notify();
    }

    pub(super) fn workspace_name_of(&self, pane: PaneId) -> Option<String> {
        let raw = self.layout.lock().json.clone()?;
        let layout: Layout = serde_json::from_str(&raw).ok()?;
        let tab_contains = |tab: &thurm_proto::TabLayout| -> bool {
            let mut panes = Vec::new();
            tab.panes(&mut panes);
            panes.contains(&pane)
        };
        for win in &layout.windows {
            if win.tabs.iter().any(tab_contains) {
                return layout
                    .workspaces
                    .iter()
                    .find(|ws| ws.id == win.workspace && ws.host.is_none())
                    .map(|ws| ws.name.trim())
                    .filter(|n| !n.is_empty())
                    .map(str::to_owned);
            }
        }
        for ws in layout.workspaces.iter().filter(|ws| ws.host.is_none()) {
            if ws.tabs.iter().any(tab_contains) {
                let name = ws.name.trim();
                if !name.is_empty() {
                    return Some(name.to_owned());
                }
            }
        }
        None
    }

    pub(super) fn schedule_policy_audit_save(self: &Arc<Self>) {
        self.policy_audit_save_pending
            .store(true, Ordering::Release);
        if self
            .policy_audit_save_scheduled
            .swap(true, Ordering::AcqRel)
        {
            return;
        }
        let d = Arc::clone(self);
        if self
            .save_pool
            .try_submit(move || {
                d.drain_policy_audit_saves();
            })
            .is_err()
        {
            self.policy_audit_save_scheduled
                .store(false, Ordering::Release);
        }
    }

    pub(super) fn flush_policy_audit(&self) {
        if !self.policy_audit_save_pending.load(Ordering::Acquire) {
            return;
        }
        self.drain_policy_audit_saves();
    }

    fn drain_policy_audit_saves(&self) {
        loop {
            while self
                .policy_audit_save_pending
                .swap(false, Ordering::AcqRel)
            {
                let _guard = self.policy_audit_save_lock.lock();
                let snap = self.policy_audit.lock().snapshot();
                match snap {
                    Ok((state_dir, bytes)) => {
                        if let Err(e) =
                            crate::policy_audit::write_audit_snapshot(&state_dir, &bytes)
                        {
                            log::warn!(
                                "could not save {}/policy-audit.json: {e}",
                                state_dir.display()
                            );
                        }
                    }
                    Err(e) => log::warn!("{e}"),
                }
            }
            self.policy_audit_save_scheduled
                .store(false, Ordering::Release);
            if !self.policy_audit_save_pending.load(Ordering::Acquire)
                || self
                    .policy_audit_save_scheduled
                    .swap(true, Ordering::AcqRel)
            {
                break;
            }
        }
    }

    pub(super) fn wake_shutdown_waiters(&self) {
        {
            let mut stop = self.shutdown_wake.0.lock();
            *stop = true;
            self.shutdown_wake.1.notify_all();
        }
        let git_shutdown = self.git_shutdown_tx.lock().take();
        drop(git_shutdown);
    }

    /// Sends `event` to every client (`ui_only`: the apps; the iOS app too, except for UI
    /// commands meant for a desktop window). A pane's state and notifications are sent with the
    /// pane locked, so they arrive in the order they happened. Pane lock, then client lock, never
    /// the other way round.
    pub(super) fn broadcast(&self, event: Event, ui_only: bool) {
        self.broadcast_outgoing(Outgoing::from(event), ui_only);
    }

    pub(super) fn broadcast_except(&self, event: Event, ui_only: bool, exclude_client: u64) {
        self.broadcast_outgoing_filtered(Outgoing::from(event), ui_only, Some(exclude_client));
    }

    pub(super) fn broadcast_outgoing(&self, out: Outgoing, ui_only: bool) {
        self.broadcast_outgoing_filtered(out, ui_only, None);
    }

    pub(super) fn broadcast_pane_info(&self, st: &mut PaneState, ui_only: bool) {
        self.broadcast_outgoing(Outgoing::pane_info(st), ui_only);
    }

    fn broadcast_outgoing_filtered(
        &self,
        out: Outgoing,
        ui_only: bool,
        exclude_client: Option<u64>,
    ) {
        let Outgoing {
            event,
            push_kind,
            shell_title,
            pane_uid,
            escalated,
        } = out;
        let clients: Vec<_> = self.clients.lock().values().cloned().collect();
        let push_active = self.push.has_active_devices();
        let push_registered = self.push.has_registered_devices();
        // A phone with the app open hears it live; otherwise its lock screen does.
        let open = || -> Vec<String> {
            clients
                .iter()
                .filter(|c| c.mobile.load(Ordering::Relaxed) && !c.is_share_or_pending())
                .filter_map(|c| c.push_device.lock().clone())
                .collect()
        };
        let mut state_changed = false;
        match &event {
            // Every notification is unread until its pane is read (`pane_read`). Agent notices
            // only, which carry their state's sound (`[notifications.<state>]`), go to phones:
            // a program's own (OSC 9 / 99 / 777) and a finished command stay on the desktop.
            Event::Notify {
                pane,
                title,
                permission,
                sound,
                ..
            }
            | Event::NotifyPrompt {
                pane,
                title,
                permission,
                sound,
                ..
            }
            | Event::NotifyPromptV2 {
                pane,
                title,
                permission,
                sound,
                ..
            } => {
                self.unread.lock().insert(*pane);
                if sound.is_some() && push_active {
                    let push = Arc::clone(&self.push);
                    let notice_escalated = escalated
                        || matches!(
                            &event,
                            Event::NotifyPromptV2 {
                                escalated: true,
                                ..
                            }
                        );
                    let notice = crate::push::Notice {
                        pane: *pane,
                        title: title.clone(),
                        permission: *permission,
                        kind: push_kind,
                        escalated: notice_escalated,
                    };
                    let open_ids = open();
                    if let Err(e) = self
                        .push_pool
                        .try_submit(move || push.notify(notice, &open_ids))
                    {
                        log::debug!("push notify dispatch skipped: {e}");
                    }
                }
            }
            Event::PaneInfo(info) => {
                state_changed = true;
                if push_active {
                    let push = Arc::clone(&self.push);
                    let pane = info.id;
                    let mut state = crate::push::activity_state(info);
                    if let Some(ref mut s) = state {
                        s.escalated = escalated;
                    }
                    let open_ids = open();
                    if let Err(e) = self
                        .push_pool
                        .try_submit(move || push.agent_changed(pane, state, &open_ids))
                    {
                        log::debug!("push agent_changed dispatch skipped: {e}");
                    }
                }
            }
            // Phones with the app open take the pane's notices down themselves.
            Event::PaneRead { pane } => {
                if push_registered {
                    let push = Arc::clone(&self.push);
                    let pane = *pane;
                    let open_ids = open();
                    if let Err(e) = self
                        .push_pool
                        .try_submit(move || push.read(pane, &open_ids))
                    {
                        log::debug!("push read dispatch skipped: {e}");
                    }
                }
            }
            Event::PaneClosed { pane } => {
                state_changed = true;
                self.ports.poke();
                self.focus.lock().pane_closed(*pane);
                // Its notices would open nothing.
                self.unread.lock().remove(pane);
                if push_registered {
                    let push = Arc::clone(&self.push);
                    let pane = *pane;
                    let open_ids = open();
                    if let Err(e) = self.push_pool.try_submit(move || {
                        push.read(pane, &open_ids);
                        push.agent_changed(pane, None, &[]);
                    }) {
                        log::debug!("push pane_closed dispatch skipped: {e}");
                    }
                }
            }
            // A held pane outlives its process, but not its agent's notices (the apps take
            // theirs down on exit too).
            Event::PaneExited { pane, .. } => {
                state_changed = true;
                self.unread.lock().remove(pane);
                if push_registered {
                    let push = Arc::clone(&self.push);
                    let pane = *pane;
                    let open_ids = open();
                    if let Err(e) = self
                        .push_pool
                        .try_submit(move || push.read(pane, &open_ids))
                    {
                        log::debug!("push pane_exited dispatch skipped: {e}");
                    }
                }
                self.ports.poke();
            }
            _ => {}
        }
        self.emit_for(&event);
        if state_changed {
            self.state_notify.notify();
        }
        let is_clipboard = matches!(
            event,
            Event::ClipboardStore { .. } | Event::ClipboardSpoolReady { .. }
        );
        let is_ui_cmd = matches!(event, Event::Ui(_));
        let ui_cmd_clients: Vec<u64> = if is_ui_cmd && ui_only {
            Self::ui_command_clients_of(clients.iter())
                .iter()
                .map(|c| c.id)
                .collect()
        } else {
            Vec::new()
        };
        let pane_info = matches!(event, Event::PaneInfo(_));
        let closed_pane = match &event {
            Event::PaneClosed { pane } => Some(*pane),
            _ => None,
        };
        let is_policy_audit = matches!(event, Event::PolicyAuditAdded(_));
        let is_host_book_updated = matches!(event, Event::HostBookUpdated(_));
        let is_share_control_req = matches!(event, Event::ShareControlRequested(_));
        let is_pane_presence = matches!(event, Event::PanePresence { .. });
        let pane_titles_only = matches!(event, Event::PaneTitles(_));
        let ev_pane = event_pane_id(&event);
        let verifies = is_clipboard && ext::verifies_its_app();
        for c in clients {
            if exclude_client == Some(c.id) {
                continue;
            }
            if c.share_pending.load(Ordering::Acquire) {
                continue;
            }
            if is_share_control_req {
                if c.is_verified_local_peer() {
                    c.send(ServerMessage::Event(event.clone()));
                }
                continue;
            }
            if let Event::ShareControlUpdated {
                ref share_id,
                peer_id,
                ..
            } = event
            {
                if c.is_verified_local_peer() || (c.matches_share(share_id) && c.id == peer_id) {
                    c.send(ServerMessage::Event(event.clone()));
                }
                continue;
            }
            if let Event::ShareRevoked { ref share_id, .. } = event {
                if c.is_verified_local_peer() || c.matches_share(share_id) {
                    c.send(ServerMessage::Event(event.clone()));
                }
                continue;
            }
            if is_pane_presence {
                if c.presence_cap.load(Ordering::Relaxed)
                    && (!c.is_share_authenticated()
                        || ev_pane.is_some_and(|p| c.share_permits_pane_cached(p)))
                {
                    c.send(ServerMessage::Event(event.clone()));
                }
                continue;
            }
            if c.is_share_authenticated() {
                if let Some(pane) = ev_pane
                    && c.share_permits_pane_cached(pane)
                {
                    if pane_titles_only {
                        if c.pane_status_since.load(Ordering::Relaxed)
                            && let Event::PaneTitles(ref pt) = event
                        {
                            let uid = c
                                .pane_uid
                                .load(Ordering::Relaxed)
                                .then(|| pane_uid.clone())
                                .flatten();
                            c.send(ServerMessage::Event(Event::PaneStatus(
                                thurm_proto::PaneStatus::from_info(
                                    pt.info.clone(),
                                    pt.shell_title.clone(),
                                    uid,
                                ),
                            )));
                        } else if c.pane_uid.load(Ordering::Relaxed)
                            && let Some(ref uid) = pane_uid
                            && let Event::PaneTitles(ref pt) = event
                        {
                            c.send(ServerMessage::Event(Event::PaneIdentity(
                                thurm_proto::PaneIdentity::from_info(
                                    pt.info.clone(),
                                    pt.shell_title.clone(),
                                    uid.clone(),
                                ),
                            )));
                        } else if c.pane_titles.load(Ordering::Relaxed) {
                            c.send(ServerMessage::Event(event.clone()));
                        }
                    } else if pane_info && c.pane_status_since.load(Ordering::Relaxed) {
                        if let Event::PaneInfo(ref info) = event {
                            let uid = c
                                .pane_uid
                                .load(Ordering::Relaxed)
                                .then(|| pane_uid.clone())
                                .flatten();
                            c.send(ServerMessage::Event(Event::PaneStatus(
                                thurm_proto::PaneStatus::from_info(
                                    info.clone(),
                                    shell_title.clone(),
                                    uid,
                                ),
                            )));
                        }
                    } else if pane_info
                        && c.pane_uid.load(Ordering::Relaxed)
                        && let Some(ref uid) = pane_uid
                    {
                        if let Event::PaneInfo(ref info) = event {
                            c.send(ServerMessage::Event(Event::PaneIdentity(
                                thurm_proto::PaneIdentity::from_info(
                                    info.clone(),
                                    shell_title.clone(),
                                    uid.clone(),
                                ),
                            )));
                        }
                    } else if pane_info && c.pane_titles.load(Ordering::Relaxed) {
                        if let Event::PaneInfo(ref info) = event {
                            c.send(ServerMessage::Event(Event::PaneTitles(
                                thurm_proto::PaneTitles::from_info(
                                    info.clone(),
                                    shell_title.clone(),
                                ),
                            )));
                        }
                    } else {
                        c.send(ServerMessage::Event(event.clone()));
                    }
                }
                if let Some(pane) = closed_pane {
                    c.remove_pane(pane);
                    c.remove_share_allowed_pane(pane);
                }
                continue;
            }
            if is_policy_audit
                && (!c.ui.load(Ordering::Relaxed)
                    || c.mobile.load(Ordering::Relaxed)
                    || !c.agent_policy.load(Ordering::Relaxed)
                    || !c.is_verified_local_peer())
            {
                continue;
            }
            if is_host_book_updated {
                if c.host_book_sync.load(Ordering::Relaxed) && self.is_host_book_authorized(&c) {
                    c.send(ServerMessage::Event(event.clone()));
                }
                continue;
            }
            let mobile = c.mobile.load(Ordering::Relaxed);
            let app = if is_clipboard {
                self.client_receives_clipboard_copy(&c, verifies)
            } else if is_ui_cmd {
                if ui_only {
                    ui_cmd_clients.contains(&c.id)
                } else {
                    c.ui.load(Ordering::Relaxed) && !mobile
                }
            } else {
                c.ui.load(Ordering::Relaxed) || mobile
            };
            if pane_titles_only {
                if !ui_only || app || c.state_events.load(Ordering::Relaxed) {
                    if c.pane_status_since.load(Ordering::Relaxed)
                        && let Event::PaneTitles(ref pt) = event
                    {
                        let uid = c
                            .pane_uid
                            .load(Ordering::Relaxed)
                            .then(|| pane_uid.clone())
                            .flatten();
                        c.send(ServerMessage::Event(Event::PaneStatus(
                            thurm_proto::PaneStatus::from_info(
                                pt.info.clone(),
                                pt.shell_title.clone(),
                                uid,
                            ),
                        )));
                    } else if c.pane_uid.load(Ordering::Relaxed)
                        && let Some(ref uid) = pane_uid
                        && let Event::PaneTitles(ref pt) = event
                    {
                        c.send(ServerMessage::Event(Event::PaneIdentity(
                            thurm_proto::PaneIdentity::from_info(
                                pt.info.clone(),
                                pt.shell_title.clone(),
                                uid.clone(),
                            ),
                        )));
                    } else if c.pane_titles.load(Ordering::Relaxed) {
                        c.send(ServerMessage::Event(event.clone()));
                    }
                }
            } else if !ui_only || app || (pane_info && c.state_events.load(Ordering::Relaxed)) {
                if pane_info && c.pane_status_since.load(Ordering::Relaxed) {
                    if let Event::PaneInfo(ref info) = event {
                        let uid = c
                            .pane_uid
                            .load(Ordering::Relaxed)
                            .then(|| pane_uid.clone())
                            .flatten();
                        c.send(ServerMessage::Event(Event::PaneStatus(
                            thurm_proto::PaneStatus::from_info(
                                info.clone(),
                                shell_title.clone(),
                                uid,
                            ),
                        )));
                    }
                } else if pane_info
                    && c.pane_uid.load(Ordering::Relaxed)
                    && let Some(ref uid) = pane_uid
                {
                    if let Event::PaneInfo(ref info) = event {
                        c.send(ServerMessage::Event(Event::PaneIdentity(
                            thurm_proto::PaneIdentity::from_info(
                                info.clone(),
                                shell_title.clone(),
                                uid.clone(),
                            ),
                        )));
                    }
                } else if pane_info && c.pane_titles.load(Ordering::Relaxed) {
                    if let Event::PaneInfo(ref info) = event {
                        c.send(ServerMessage::Event(Event::PaneTitles(
                            thurm_proto::PaneTitles::from_info(info.clone(), shell_title.clone()),
                        )));
                    }
                } else {
                    c.send(ServerMessage::Event(event.clone()));
                }
            }
            if let Some(pane) = closed_pane {
                c.remove_pane(pane);
            }
        }
        if let Some(pane) = closed_pane {
            self.clear_presence_pane(pane);
        }
    }

    #[cfg(test)]
    pub(super) fn set_test_ssh_peer_pid(&self, pid: u32) {
        self.test_ssh_peer_pids.lock().insert(pid);
    }

    pub(super) fn is_ssh_peer_pid(&self, pid: Option<u32>) -> bool {
        #[cfg(test)]
        if let Some(p) = pid
            && self.test_ssh_peer_pids.lock().contains(&p)
        {
            return true;
        }
        is_ssh_daemon_peer(pid)
    }

    pub(super) fn is_trusted_ssh_peer(&self, client: &Client) -> bool {
        client.is_verified_local_peer() && self.is_ssh_peer_pid(*client.peer_pid.lock())
    }

    pub(super) fn is_trusted_mobile_ui(&self, client: &Client) -> bool {
        client.is_trusted_mobile_ui_inner(
            ext::unverified_ui_allowed(),
            |pid| self.tailnet.is_helper_pid(pid),
            |pid| self.is_ssh_peer_pid(pid),
        )
    }

    pub(super) fn is_trusted_remote_desktop_ui(&self, client: &Client) -> bool {
        client.is_trusted_remote_desktop_ui_inner(
            ext::unverified_ui_allowed(),
            |pid| self.tailnet.is_helper_pid(pid),
            |pid| self.is_ssh_peer_pid(pid),
        )
    }

    pub(super) fn is_host_book_authorized(&self, client: &Client) -> bool {
        client.is_host_book_authorized(|pid| self.tailnet.is_helper_pid(pid))
    }

    pub(super) fn broadcast_host_book_updated(&self, book: thurm_proto::SignedHostBook) {
        self.broadcast(Event::HostBookUpdated(book), false);
    }

    pub(super) fn schedule_host_book_save(self: &Arc<Self>) {
        self.host_book_save_pending.store(true, Ordering::Release);
        if self
            .host_book_save_scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let d = Arc::clone(self);
        if let Err(e) = self.save_pool.try_submit(move || d.drain_host_book_saves()) {
            self.host_book_save_scheduled
                .store(false, Ordering::Release);
            log::debug!("host-book save queue full: {e}");
        }
    }

    fn drain_host_book_saves(&self) {
        loop {
            self.host_book_save_pending.store(false, Ordering::Release);
            self.flush_host_book_best_effort();
            self.host_book_save_scheduled
                .store(false, Ordering::Release);
            if !self.host_book_save_pending.load(Ordering::Acquire)
                || self
                    .host_book_save_scheduled
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
            {
                break;
            }
        }
    }

    pub(super) fn flush_host_book(&self) -> Result<(), String> {
        self.host_book_save_pending.store(false, Ordering::Release);
        let _guard = self.host_book_save_lock.lock();
        let batch = self.host_book.lock().take_dirty_write_batch()?;
        if let Some(batch) = batch {
            crate::host_book::write_batch(&batch)
                .map_err(|e| format!("persist host book: {e}"))?;
            self.host_book.lock().mark_batch_flushed(&batch);
        }
        Ok(())
    }

    pub(super) fn flush_host_book_best_effort(&self) {
        if let Err(e) = self.flush_host_book() {
            log::warn!("host-book flush failed: {e}");
        }
    }

    pub(super) fn ensure_host_book_synced(self: &Arc<Self>) {
        if !self.host_book_config_synced.load(Ordering::Acquire) {
            self.sync_host_book_from_config(false);
        }
    }

    pub fn schedule_host_book_sync(self: &Arc<Self>) {
        self.host_book_config_synced.store(false, Ordering::Release);
        let d = Arc::clone(self);
        if let Err(e) = self
            .request_pool
            .try_submit(move || d.sync_host_book_from_config(true))
        {
            log::debug!("host-book sync queue full: {e}");
        }
    }

    fn sync_host_book_from_config(self: &Arc<Self>, force: bool) {
        let _sync = self.host_book_sync_lock.lock();
        if !force && self.host_book_config_synced.load(Ordering::Acquire) {
            return;
        }
        let remotes = self.config.read().remote.clone();
        let book_id = self.host_book.lock().book_id().to_owned();
        let resolved = crate::host_book::resolve_mac_remotes(&remotes, &book_id);
        let updated = self.host_book.lock().sync_local_records(resolved);
        self.host_book_config_synced.store(true, Ordering::Release);
        self.schedule_host_book_save();
        if let Some(signed) = updated {
            self.broadcast_host_book_updated(signed);
        }
    }

    pub(super) fn came_through_tailnet_helper(&self, client: &Client) -> bool {
        client.came_through_tailnet_helper_with(|pid| self.tailnet.is_helper_pid(pid))
    }

    pub(super) fn client_receives_clipboard_copy(&self, c: &Client, verifies: bool) -> bool {
        if c.gone.load(Ordering::Relaxed) || c.is_share_or_pending() {
            return false;
        }
        if c.mobile.load(Ordering::Relaxed) {
            c.mobile_clipboard.load(Ordering::Relaxed)
        } else {
            c.ui.load(Ordering::Relaxed) && (!verifies || c.clip_verified.load(Ordering::Relaxed))
        }
    }

    pub(super) fn broadcast_clipboard_copy(&self, pane: &Arc<Pane>, text: String) {
        let verifies = ext::verifies_its_app();
        let (spool_targets, legacy_targets): (Vec<Arc<Client>>, Vec<Arc<Client>>) = {
            let clients = self.clients.lock();
            clients
                .values()
                .filter(|c| self.client_receives_clipboard_copy(c, verifies))
                .cloned()
                .partition(|c| c.clip_spool.load(Ordering::Relaxed))
        };
        if spool_targets.is_empty() && legacy_targets.is_empty() {
            return;
        }
        let bytes = text.len() as u64;
        if text.len() <= thurm_proto::CLIP_SPOOL_INLINE_MAX {
            if !spool_targets.is_empty() {
                let spool_text = if legacy_targets.is_empty() {
                    text
                } else {
                    let copy = text.clone();
                    for c in &legacy_targets {
                        c.send(ServerMessage::Event(Event::ClipboardStore {
                            pane: pane.id,
                            text: text.clone(),
                        }));
                    }
                    copy
                };
                for c in &spool_targets {
                    c.send(ServerMessage::Event(Event::ClipboardSpoolReady {
                        pane: pane.id,
                        id: 0,
                        bytes,
                        inline: Some(spool_text.clone()),
                    }));
                }
            } else {
                for c in &legacy_targets {
                    c.send(ServerMessage::Event(Event::ClipboardStore {
                        pane: pane.id,
                        text: text.clone(),
                    }));
                }
            }
            return;
        }
        let spool_text = if legacy_targets.is_empty() {
            Some(text)
        } else {
            let copy = (!spool_targets.is_empty()).then(|| text.clone());
            for c in &legacy_targets {
                c.send(ServerMessage::Event(Event::ClipboardStore {
                    pane: pane.id,
                    text: text.clone(),
                }));
            }
            copy
        };
        if !spool_targets.is_empty()
            && let Some(spool_text) = spool_text
        {
            let inserted = { pane.clip_spool.lock().insert(spool_text, Instant::now()) };
            match inserted {
                Ok(id) => {
                    for c in &spool_targets {
                        c.send(ServerMessage::Event(Event::ClipboardSpoolReady {
                            pane: pane.id,
                            id,
                            bytes,
                            inline: None,
                        }));
                    }
                }
                Err(fallback_text) => {
                    for c in &spool_targets {
                        c.send(ServerMessage::Event(Event::ClipboardStore {
                            pane: pane.id,
                            text: fallback_text.clone(),
                        }));
                    }
                }
            }
        }
    }

    /// The user read `pane` on some device (focused it, typed in it, answered its prompt): a
    /// notification still standing for it comes down everywhere, the desktops' and the phones'.
    /// Only the first read after a notice says so.
    pub(super) fn pane_read(&self, pane: PaneId) {
        if self.unread.lock().remove(&pane) {
            self.broadcast(Event::PaneRead { pane }, true);
        }
    }

    pub(super) fn has_ui_clients(&self) -> bool {
        self.clients
            .lock()
            .values()
            .any(|c| c.is_layout_ui() || c.is_remote_command_ui())
    }

    /// The desktop UIs that carry out a UI command: the apps on this machine with a window open.
    /// With none, one trusted remote desktop app showing this host ([`Self::pick_remote_ui`]),
    /// so a pane the CLI opens on a host used from another machine is shown there. An app here
    /// always comes first: a remote one never takes its commands.
    fn ui_command_clients_of<'a>(
        clients: impl Iterator<Item = &'a Arc<Client>> + Clone,
    ) -> Vec<Arc<Client>> {
        let local: Vec<_> = clients
            .clone()
            .filter(|c| c.is_layout_ui())
            .cloned()
            .collect();
        if !local.is_empty() {
            return local;
        }
        Self::pick_remote_ui(clients.filter(|c| c.is_remote_command_ui()), |_| false)
            .into_iter()
            .collect()
    }

    /// The one of `remotes` that carries a command out. Remote apps share the host's saved
    /// layout: one changes it and saves it, and the others take the result from that save.
    /// It is one `preferred` if any, then the one that sent pane input last, then the one that
    /// connected last.
    fn pick_remote_ui<'a>(
        remotes: impl Iterator<Item = &'a Arc<Client>>,
        preferred: impl Fn(&Client) -> bool,
    ) -> Option<Arc<Client>> {
        remotes
            .max_by_key(|c| (preferred(c), c.remote_ui_used.load(Ordering::Relaxed), c.id))
            .cloned()
    }

    /// A [`thurm_proto::CAP_UI_LAYOUT`] command to one specific client, refusing if the client is
    /// gone or lacks the required layout capability ([`thurm_proto::UI_TOO_OLD`]).
    pub(super) fn send_layout_ui_to(
        &self,
        client: &Client,
        cmd: thurm_proto::UiCommand,
    ) -> Result<Response, String> {
        if client.gone.load(Ordering::Relaxed) {
            return Err("no Thurm window is open".into());
        }
        if !client.supports_layout_cmd(&cmd) {
            return Err(thurm_proto::UI_TOO_OLD.into());
        }
        client.send(ServerMessage::Event(Event::Ui(cmd)));
        Ok(Response::Ok)
    }

    /// A [`thurm_proto::CAP_UI_LAYOUT`] command, to the desktop UIs that carry it out. Refused
    /// when none does, or when an older one shows a pane it changes: that UI would leave the
    /// pane as it is.
    pub(super) fn layout_ui(&self, cmd: thurm_proto::UiCommand) -> Result<Response, String> {
        let clients: Vec<Arc<Client>> = self.clients.lock().values().cloned().collect();
        let desktops: Vec<Arc<Client>> = clients
            .iter()
            .filter(|c| c.is_layout_ui())
            .cloned()
            .collect();
        if desktops.is_empty() {
            // No window here: one remote app that can carry it out, first one that shows every
            // pane it changes (an app with their workspace hidden may leave them as they are).
            let panes = cmd.layout_panes();
            let shows = |c: &Client| {
                panes.iter().all(|p| {
                    self.pane(*p)
                        .is_some_and(|p| p.state.lock().subscribers.contains_key(&c.id))
                })
            };
            let remote = Self::pick_remote_ui(
                clients
                    .iter()
                    .filter(|c| c.is_remote_command_ui() && c.supports_layout_cmd(&cmd)),
                shows,
            )
            .ok_or(thurm_proto::UI_TOO_OLD)?;
            remote.send(ServerMessage::Event(Event::Ui(cmd)));
            return Ok(Response::Ok);
        }
        let (capable, older): (Vec<_>, Vec<_>) = desktops
            .into_iter()
            .partition(|c| c.supports_layout_cmd(&cmd));
        let shown_by_older = cmd.layout_panes().into_iter().any(|p| {
            self.pane(p).is_some_and(|p| {
                let st = p.state.lock();
                older.iter().any(|c| st.subscribers.contains_key(&c.id))
            })
        });
        if capable.is_empty() || shown_by_older {
            return Err(thurm_proto::UI_TOO_OLD.into());
        }
        for c in capable {
            c.send(ServerMessage::Event(Event::Ui(cmd.clone())));
        }
        Ok(Response::Ok)
    }

    // -----------------------------------------------------------------------------------------
    // Clients
    // -----------------------------------------------------------------------------------------

    pub(super) fn send_attach_event(client: &Client, pane: PaneId, size: PaneSize, state: Vec<u8>) {
        if client.deflate_v2.load(Ordering::Relaxed)
            && state.len() > thurm_proto::codec::ATTACH_CHUNK_SIZE
        {
            let total = state.chunks(thurm_proto::codec::ATTACH_CHUNK_SIZE).len() as u32;
            for (seq, chunk) in state
                .chunks(thurm_proto::codec::ATTACH_CHUNK_SIZE)
                .enumerate()
            {
                client.send(ServerMessage::Event(Event::AttachChunk {
                    pane,
                    size,
                    seq: seq as u32,
                    total,
                    data: chunk.to_vec(),
                }));
            }
        } else {
            client.send(ServerMessage::Event(Event::Attach { pane, size, state }));
        }
    }

    pub fn add_client(&self) -> (Arc<Client>, ClientReceiver) {
        let queue = ClientSendQueue::new();
        let rx = ClientReceiver {
            queue: queue.clone(),
        };
        let id = self.next_client.fetch_add(1, Ordering::Relaxed);
        let client = Arc::new(Client::new_with_queue(id, queue));
        self.clients.lock().insert(id, client.clone());
        *self.last_activity.lock() = Instant::now();
        (client, rx)
    }

    /// Waits up to `timeout` for every client's sent messages to reach its socket, so the reply
    /// to a shutdown request is not lost when the process exits right after.
    pub fn wait_clients_flushed(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let pending = self
                .clients
                .lock()
                .values()
                .any(|c| c.unflushed.load(Ordering::Acquire) > 0);
            if !pending {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub fn remove_client(self: &Arc<Self>, id: u64) {
        log::info!("client {id} gone");
        // Before its registrations go: one it is making now sees the flag (see `ext_registry`).
        let leaving = self.clients.lock().get(&id).cloned();
        if let Some(c) = leaving {
            let _exit = c.exit.lock();
            self.clients.lock().remove(&id);
            c.gone.store(true, Ordering::SeqCst);
            c.queue.close_graceful();
        }
        self.focus.lock().client_gone(id);
        self.cancel_pending_layouts_for(id);
        self.cancel_pending_clips_for(id);
        self.transfers.client_gone(id);
        self.ext_client_gone(id);
        self.plugins_owner_gone(id);
        self.streams.client_gone(id);
        self.evict_undo_for_connection(id);
        self.remove_share_client_state(id);
        let mut unwatch_panes: Vec<(PaneId, crate::transcript_watch::WatchToken)> = Vec::new();
        for p in self.all_panes() {
            let mut st = p.state.lock();
            self.flush_pending_meta(&p, &mut st);
            st.subscribers.remove(&id);
            if st.agent_subscribers.remove(&id).is_some()
                && st.agent_subscribers.is_empty()
                && st.pending_agent_subscribes == 0
            {
                self.pty_wake_scheduler.cancel(p.id);
                unwatch_panes.push((p.id, p.watch_lifecycle.deactivate()));
            }
            if st.pending_osc52_read == Some(id) {
                st.pending_osc52_read = None;
                st.term.clear_clipboard_load();
            }
            if st.nvim_owner == Some(id) {
                st.nvim_owner = None;
            }
            self.release_terminal(&mut st, id);
            self.forget_size(&mut st, id);
        }
        for (pane_id, token) in unwatch_panes {
            self.transcript_watcher.unwatch(pane_id, &token);
        }
        *self.last_activity.lock() = Instant::now();
        self.state_notify.notify();
    }

    pub(super) fn with_pane<T>(
        &self,
        id: PaneId,
        f: impl FnOnce(&Arc<Pane>, &mut PaneState) -> T,
    ) -> Result<T, String> {
        let pane = self.pane(id).ok_or_else(|| format!("no such pane: {id}"))?;
        let mut st = pane.state.lock();
        if st.is_hidden() {
            return Err(format!("no such pane: {id}"));
        }
        Ok(f(&pane, &mut st))
    }

    pub(crate) fn pane_shell(&self, id: PaneId) -> Option<String> {
        let pane = self.pane(id)?;
        let st = pane.state.lock();
        let is_cmd_wrapper = |p: &thurm_proto::ProcessInfo| {
            st.command.is_some()
                && Some(p.pid) == st.info.pid
                && (p.argv.is_empty()
                    || (p.argv.get(1).map(String::as_str) == Some("-l")
                        && p.argv.get(2).map(String::as_str) == Some("-c")
                        && p.argv.get(3).is_some_and(|s| s.starts_with("exec "))))
        };
        if let Some(fg) = st
            .pty
            .foreground_pgrp()
            .and_then(procinfo::process_info)
            .filter(|p| procinfo::is_shell_program(&p.name) && !is_cmd_wrapper(p))
        {
            return Some(fg.name);
        }
        st.shell
            .clone()
            .or_else(|| st.command.as_ref().and_then(|c| c.first().cloned()))
            .or_else(|| {
                st.info
                    .pid
                    .and_then(procinfo::process_info)
                    .filter(|p| procinfo::is_shell_program(&p.name) && !is_cmd_wrapper(p))
                    .map(|p| p.name)
            })
    }

    fn apply_listener_configs(
        &self,
        wg_cfg: &thurm_config::WireGuardListenConfig,
        iroh_cfg: &thurm_config::IrohListenConfig,
    ) {
        if let Err(e) = self.wireguard.configure(wg_cfg) {
            log::warn!("wireguard listener configuration failed: {e}");
        }
        if let Err(e) = self.iroh.configure(iroh_cfg) {
            log::warn!("iroh listener configuration failed: {e}");
        }
    }

    /// Replays any WireGuard/Iroh listener configuration skipped while `handing_over` was set.
    pub fn reapply_deferred_listener_configs(&self) {
        let _guard = self.listener_config_lock.lock();
        if self.listener_reload_deferred.swap(false, Ordering::SeqCst) {
            let (wg_cfg, iroh_cfg) = {
                let c = self.config.read();
                (c.wireguard_listen.clone(), c.iroh_listen.clone())
            };
            self.apply_listener_configs(&wg_cfg, &iroh_cfg);
        }
    }

    pub(crate) fn restore_wireguard_after_upgrade_abort(&self) {
        let _guard = self.listener_config_lock.lock();
        let cfg = self.config.read().wireguard_listen.clone();
        if let Err(e) = self.wireguard.configure(&cfg) {
            log::warn!("failed to restart wireguard listener after upgrade abort: {e}");
        }
    }

    pub(crate) fn restore_iroh_after_upgrade_abort(&self) {
        let _guard = self.listener_config_lock.lock();
        let cfg = self.config.read().iroh_listen.clone();
        if let Err(e) = self.iroh.resume_after_upgrade_abort(&cfg) {
            log::warn!("failed to restart iroh listener after upgrade abort: {e}");
        }
    }

    /// Adopts an optional upgraded Iroh helper and applies the **current** `[iroh.listen]`
    /// configuration under `listener_config_lock`, matching [`Self::apply_config`] so an early
    /// `ReloadConfig` completed before startup finishes can never be overwritten by a stale
    /// startup snapshot.
    pub fn start_iroh_from_startup(&self, handoff: Option<crate::iroh_helper::IrohHandoff>) {
        let _guard = self.listener_config_lock.lock();
        if let Some(ih) = handoff {
            self.iroh.adopt(ih);
        }
        let should_configure = if self.handing_over.load(Ordering::SeqCst) {
            self.listener_reload_deferred.store(true, Ordering::SeqCst);
            !self.handing_over.load(Ordering::SeqCst)
                && self.listener_reload_deferred.swap(false, Ordering::SeqCst)
        } else {
            true
        };
        if !should_configure {
            return;
        }
        let iroh_cfg = self.config.read().iroh_listen.clone();
        if let Err(e) = self.iroh.configure(&iroh_cfg) {
            log::warn!("iroh listener failed to start: {e}");
        }
    }

    #[cfg(test)]
    pub(crate) fn readers_paused(&self) -> bool {
        self.readers.paused.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn lock_listener_config_for_test(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.listener_config_lock.lock()
    }

    pub fn apply_config(&self, cfg: Config) {
        let (
            ai_changed,
            stop_apple_ai,
            resume_changed,
            prev_persist,
            prev_persist_enc,
            prev_persist_ttl,
        ) = {
            let prev = self.config.read();
            let ai_changed = cfg.ai != prev.ai;
            let stop_apple_ai = ai_changed
                && (prev.ai.provider == thurm_config::AiProvider::Apple
                    || cfg.ai.provider == thurm_config::AiProvider::Apple);
            let r = cfg.session.resume_programs != prev.session.resume_programs
                || cfg.session.resume_default_rules != prev.session.resume_default_rules
                || cfg.session.resume_detect_foreground != prev.session.resume_detect_foreground
                || cfg.session.resume_rules != prev.session.resume_rules;
            (
                ai_changed,
                stop_apple_ai,
                r,
                prev.session.persist,
                prev.session.persist_scrollback_encrypted,
                prev.session.persist_scrollback_ttl_secs,
            )
        };
        if stop_apple_ai {
            // Turned off, switched away from Apple, or on again: stop helper & clear cache.
            self.ai.stop();
        }
        if ai_changed {
            self.ai.configure(cfg.ai.clone());
        }
        let prev_persist_sb_enabled =
            prev_persist && prev_persist_enc && prev_persist_ttl > 0;
        let new_persist_sb_enabled = cfg.session.persist
            && cfg.session.persist_scrollback_encrypted
            && cfg.session.persist_scrollback_ttl_secs > 0;
        let resume_off = cfg.session.resume_programs == thurm_config::ResumeProgramsMode::Off;
        *self.engine.write() = EngineConfig::from_config(&cfg, self.dark.load(Ordering::Relaxed));
        *self.agent_defs.write() = cfg.agent_defs();
        *self.program_defs.write() = cfg.program_defs();
        self.push.set_enabled(cfg.push.enabled);
        self.push.set_configured_relay(&cfg.push.relay);
        self.ios_builds.configure(&cfg.ios);
        self.tailnet.configure(&cfg.tailscale);
        let session_titles = cfg.agents.session_titles;
        let audit_max_entries = cfg.agents.policy.audit_max_entries;
        let wg_cfg = cfg.wireguard_listen.clone();
        let iroh_cfg = cfg.iroh_listen.clone();
        {
            let _guard = self.listener_config_lock.lock();
            *self.config.write() = cfg;
            if self.handing_over.load(Ordering::SeqCst) {
                self.listener_reload_deferred.store(true, Ordering::SeqCst);
                // Re-check after publishing `self.config` and `listener_reload_deferred` so an
                // upgrade abort that cleared `handing_over` concurrently cannot miss this reload.
                if !self.handing_over.load(Ordering::SeqCst)
                    && self.listener_reload_deferred.swap(false, Ordering::SeqCst)
                {
                    self.apply_listener_configs(&wg_cfg, &iroh_cfg);
                }
            } else {
                // Any previously deferred reload is superseded by this newer config.
                self.listener_reload_deferred.store(false, Ordering::SeqCst);
                self.apply_listener_configs(&wg_cfg, &iroh_cfg);
            }
        }
        self.persist_scrollback_epoch.fetch_add(1, Ordering::SeqCst);
        let early_old_store = (!new_persist_sb_enabled)
            .then(|| self.persistent_seal.lock().take())
            .flatten();
        if self.policy_audit.lock().set_max_entries(audit_max_entries) {
            self.policy_audit_save_pending
                .store(true, Ordering::Release);
        }
        self.host_book_config_synced.store(false, Ordering::Release);
        self.ext_config_applied();
        let engine = self.engine.read().clone();
        let mut stale_persistent_files = Vec::new();
        let mut cleared_any_persisted = false;
        let mut needs_save_after = resume_changed;
        {
            // Serialize config-driven persistent-scrollback cleanup/enablement with in-flight
            // `save_session_inner` calls (canonical lock order: `save_lock -> panes -> pane.state`).
            let _saving = self.save_lock.lock();
            let now_secs = persist::now_secs();
            let (cur_persist_sb_enabled, cur_persist_ttl) = {
                let c = self.config.read();
                (
                    c.session.persist
                        && c.session.persist_scrollback_encrypted
                        && c.session.persist_scrollback_ttl_secs > 0,
                    c.session.persist_scrollback_ttl_secs,
                )
            };
            for pane in self.all_panes() {
                let mut st = pane.state.lock();
                st.term.set_config(engine.clone());
                st.agent.titles = session_titles;
                st.suspend_failures = 0;
                st.suspend_retry_after = None;
                st.cancel_suspending();
                if resume_changed {
                    st.resume.clear_foreground_probe();
                }
                if resume_off {
                    st.resume.clear_restored_record();
                }
                if !cur_persist_sb_enabled {
                    if st.take_persisted_scrollback().is_some() {
                        cleared_any_persisted = true;
                    }
                } else if let Some(ref entry) = st.persisted_scrollback {
                    let eff = entry
                        .handle
                        .expires_at
                        .min(entry.handle.created_at.saturating_add(cur_persist_ttl));
                    if (now_secs == 0
                        || now_secs >= eff
                        || entry.handle.created_at > now_secs.saturating_add(300))
                        && let Some(file_name) = st.take_persisted_scrollback()
                    {
                        stale_persistent_files.push(file_name);
                    }
                }
                drop(st);
            }
            if !cur_persist_sb_enabled {
                let exited_panes: Vec<Arc<Pane>> = self
                    .just_exited
                    .lock()
                    .iter()
                    .map(|(pane, _)| Arc::clone(pane))
                    .collect();
                for pane in exited_panes {
                    if pane.state.lock().take_persisted_scrollback().is_some() {
                        cleared_any_persisted = true;
                    }
                }
                let old_store = early_old_store.or_else(|| self.persistent_seal.lock().take());
                let wiped = Self::wipe_persistent_dir_at(&self.state_dir, old_store.as_deref());
                if prev_persist_sb_enabled || cleared_any_persisted || wiped > 0 {
                    needs_save_after = true;
                }
            } else {
                drop(early_old_store);
                if !prev_persist_sb_enabled {
                    needs_save_after = true;
                }
                Self::ensure_private_state_dir(&self.state_dir);
                let ensure_store = {
                    let mut guard = self.persistent_seal.lock();
                    if guard.is_none() {
                        match self.create_persistent_seal_store() {
                            Ok(store) => *guard = Some(store),
                            Err(e) => {
                                log::warn!("persistent encrypted scrollback unavailable: {e}");
                            }
                        }
                    }
                    guard.clone()
                };
                if !stale_persistent_files.is_empty() {
                    needs_save_after = true;
                    if let Some(store) = ensure_store {
                        for file_name in stale_persistent_files {
                            store.remove_persistent(&file_name);
                        }
                    }
                }
            }
        }
        if resume_changed {
            self.drop_stale_tickets();
        }
        if needs_save_after {
            self.session_dirty.store(true, Ordering::Relaxed);
            let _ = self.save_session();
        }
        self.broadcast(Event::ConfigReloaded, false);
    }

    /// Forgets the resume tickets issued under other resume settings than the current ones,
    /// and the helper lines still to be typed for them (`TakeResume` refuses them anyway).
    pub(super) fn drop_stale_tickets(&self) {
        let policy = resume_policy(&self.config.read());
        let mut stale = Vec::new();
        self.resume_tickets.lock().retain(|t| {
            let keep = t.policy == policy;
            if !keep {
                stale.push(t.pane);
            }
            keep
        });
        for id in stale {
            if let Some(pane) = self.pane(id) {
                let mut st = pane.state.lock();
                // A ticket's pane gets no other typed line: this one is the helper's.
                st.pending_input = None;
                st.note_activity();
                st.cancel_suspending();
                st.term
                    .print("\r\n[automatic resume skipped: resume settings changed]\r\n");
                st.invalidate_ring();
            }
        }
    }
}

impl crate::ports::Host for Daemon {
    fn wants_ports(&self) -> bool {
        // Not under the clients lock: the registry's is taken alone.
        self.ext_watches_ports()
            || self
                .clients
                .lock()
                .values()
                .any(|c| {
                    !c.is_share_or_pending()
                        && c.port_events.load(Ordering::Relaxed)
                        && !c.gone.load(Ordering::Relaxed)
                })
    }

    fn pane_roots(&self) -> Vec<(PaneId, u32)> {
        self.all_panes()
            .iter()
            .filter_map(|p| {
                let st = p.state.lock();
                if st.info.alive && !st.is_hidden() {
                    Some((p.id, st.info.pid?))
                } else {
                    None
                }
            })
            .collect()
    }

    fn send_ports(&self, event: Event, except: &[u64]) {
        let v1 = crate::ports::to_v1_event(&event);
        self.ext_ports_changed(&v1, except);
        let clients: Vec<_> = self.clients.lock().values().cloned().collect();
        for c in clients {
            if !c.is_share_or_pending()
                && c.port_events.load(Ordering::Relaxed)
                && !except.contains(&c.id)
            {
                let msg = if c.port_events_v2.load(Ordering::Relaxed) {
                    event.clone()
                } else {
                    v1.clone()
                };
                c.send(ServerMessage::Event(msg));
            }
        }
    }

    fn send_ports_to(&self, client: u64, event: Event) {
        let Some(c) = self.clients.lock().get(&client).cloned() else {
            return;
        };
        let v1 = crate::ports::to_v1_event(&event);
        // A plugin (or socket client) that joined by subscribing to `ports_changed`.
        self.ext_ports_to(&c, &v1);
        if !c.is_share_or_pending() && c.port_events.load(Ordering::Relaxed) {
            let msg = if c.port_events_v2.load(Ordering::Relaxed) {
                event
            } else {
                v1
            };
            c.send(ServerMessage::Event(msg));
        }
    }

    fn served(&self, joined: &[u64]) {
        self.ext_ports_served(joined);
    }

    fn watcher(&self) -> &crate::ports::Watcher {
        &self.ports
    }
}

#[cfg(test)]
mod undo_lane_tests {
    use super::*;

    #[test]
    fn cancel_pane_closed_prunes_normal_and_bulk_lanes_with_exact_accounting() {
        let mut lanes = SendLanes::default();
        // Bulk output for pane 5 primes bulk_pane_counts[5] > 0.
        lanes.push(
            Lane::Bulk,
            QueuedMsg {
                msg: ServerMessage::Event(Event::Output {
                    pane: 5,
                    data: vec![b'x'; 128],
                }),
                is_output: true,
                is_droppable_event: false,
                weight: 128,
                bulk_pane: None,
            },
        );
        // PaneClosed for pane 5 pushed as Normal gets demoted to Bulk behind pane 5's output.
        lanes.push(
            Lane::Normal,
            QueuedMsg {
                msg: ServerMessage::Event(Event::PaneClosed { pane: 5 }),
                is_output: false,
                is_droppable_event: false,
                weight: 64,
                bulk_pane: None,
            },
        );
        // PaneClosed for pane 6 stays in Normal and must remain untouched.
        lanes.push(
            Lane::Normal,
            QueuedMsg {
                msg: ServerMessage::Event(Event::PaneClosed { pane: 6 }),
                is_output: false,
                is_droppable_event: false,
                weight: 64,
                bulk_pane: None,
            },
        );
        assert_eq!(lanes.bulk.len(), 2);
        assert_eq!(lanes.normal.len(), 1);
        assert_eq!(lanes.bulk_pane_counts.get(&5), Some(&2));

        let restored: HashSet<PaneId> = [5].into_iter().collect();
        let (removed_msgs, removed_bytes) = lanes.cancel_pane_closed(&restored);
        assert_eq!(removed_msgs, 1);
        assert_eq!(removed_bytes, 64);
        assert_eq!(lanes.bulk.len(), 1);
        assert_eq!(lanes.normal.len(), 1);
        assert_eq!(lanes.bulk_pane_counts.get(&5), Some(&1));
        assert_eq!(lanes.non_output_msgs, 1);
        assert_eq!(lanes.non_output_bytes, 64);
        assert_eq!(lanes.output_msgs, 1);
        assert_eq!(lanes.output_bytes, 128);
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use thurm_proto::{PolicyAuditEntry, PolicyAuditQuery, PolicyDecisionKind, Principal, PrincipalKind};

    fn local_principal() -> Principal {
        Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        }
    }

    fn tailnet_principal() -> Principal {
        Principal {
            kind: PrincipalKind::Tailscale,
            display: "remote@example.com".into(),
            user_id: Some(42),
            ..Default::default()
        }
    }

    #[test]
    fn three_tier_notify_downgrade_and_policy_audit_local_ui_gating() {
        let dir = std::env::temp_dir().join(format!("thurm-pol-tier-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let (legacy, legacy_rx) = daemon.add_client();
        legacy.ui.store(true, Ordering::Relaxed);

        let (v1_prompt, v1_rx) = daemon.add_client();
        v1_prompt.ui.store(true, Ordering::Relaxed);
        v1_prompt.pending_prompt.store(true, Ordering::Relaxed);

        let (v2_local, v2_rx) = daemon.add_client();
        v2_local.ui.store(true, Ordering::Relaxed);
        v2_local.pending_prompt.store(true, Ordering::Relaxed);
        v2_local.agent_policy.store(true, Ordering::Relaxed);
        *v2_local.principal.lock() = Some(local_principal());

        let (v2_tailnet, tailnet_rx) = daemon.add_client();
        v2_tailnet.ui.store(true, Ordering::Relaxed);
        v2_tailnet.pending_prompt.store(true, Ordering::Relaxed);
        v2_tailnet.agent_policy.store(true, Ordering::Relaxed);
        *v2_tailnet.principal.lock() = Some(tailnet_principal());

        let (v2_none_principal, none_rx) = daemon.add_client();
        v2_none_principal.ui.store(true, Ordering::Relaxed);
        v2_none_principal.agent_policy.store(true, Ordering::Relaxed);

        let (v2_mobile, mobile_rx) = daemon.add_client();
        v2_mobile.ui.store(true, Ordering::Relaxed);
        v2_mobile.mobile.store(true, Ordering::Relaxed);
        v2_mobile.agent_policy.store(true, Ordering::Relaxed);
        *v2_mobile.principal.lock() = Some(local_principal());

        daemon.broadcast(
            Event::NotifyPromptV2 {
                pane: 11,
                title: "Claude Code".into(),
                body: "Bash: rm -rf /tmp".into(),
                permission: Some(99),
                sound: Some("default".into()),
                request: Some("Bash: rm -rf /tmp".into()),
                escalated: true,
                policy_rule: Some("escalate-rm".into()),
            },
            true,
        );

        assert!(matches!(
            legacy_rx.try_recv(),
            Ok(ServerMessage::Event(Event::Notify {
                pane: 11,
                permission: Some(99),
                ..
            }))
        ));
        assert!(matches!(
            v1_rx.try_recv(),
            Ok(ServerMessage::Event(Event::NotifyPrompt {
                pane: 11,
                permission: Some(99),
                request: Some(ref r),
                ..
            })) if r == "Bash: rm -rf /tmp"
        ));
        assert!(matches!(
            v2_rx.try_recv(),
            Ok(ServerMessage::Event(Event::NotifyPromptV2 {
                pane: 11,
                permission: Some(99),
                escalated: true,
                policy_rule: Some(ref rule),
                ..
            })) if rule == "escalate-rm"
        ));

        // Drain NotifyPromptV2 from other receivers before testing PolicyAuditAdded.
        let _ = tailnet_rx.try_recv();
        let _ = none_rx.try_recv();
        let _ = mobile_rx.try_recv();

        let entry = PolicyAuditEntry {
            id: 1,
            timestamp_ms: 1_700_000_000_000,
            pane: 11,
            agent: "claude".into(),
            workspace: None,
            repo_root: None,
            tool: Some("Bash".into()),
            verbatim_request: Some("Bash: cargo test".into()),
            decision: PolicyDecisionKind::Allow,
            rule_name: Some("allow-cargo".into()),
            safety_override: None,
            escalated: false,
        };
        daemon.broadcast(Event::PolicyAuditAdded(entry.clone()), true);

        // Only verified local desktop UI with CAP_AGENT_POLICY receives PolicyAuditAdded.
        assert!(matches!(
            v2_rx.try_recv(),
            Ok(ServerMessage::Event(Event::PolicyAuditAdded(ref e))) if e == &entry
        ));
        assert!(legacy_rx.try_recv().is_err());
        assert!(v1_rx.try_recv().is_err());
        assert!(tailnet_rx.try_recv().is_err());
        assert!(none_rx.try_recv().is_err());
        assert!(mobile_rx.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn policy_privilege_boundaries_reject_ext_tailnet_and_non_cli() {
        let dir = std::env::temp_dir().join(format!("thurm-pol-priv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let (local, _lrx) = daemon.add_client();
        *local.principal.lock() = Some(local_principal());
        *local.peer_pid.lock() = Some(std::process::id());

        let (none_principal, _nrx) = daemon.add_client();

        let (tailnet, _trx) = daemon.add_client();
        *tailnet.principal.lock() = Some(tailnet_principal());

        // Tailnet & unauthenticated (None) peers fail closed on audit RPCs.
        for caller in [&tailnet, &none_principal] {
            assert!(
                daemon
                    .dispatch(caller, Request::GetPolicyAudit(PolicyAuditQuery::default()))
                    .is_err()
            );
            assert!(daemon.dispatch(caller, Request::ClearPolicyAudit).is_err());
            assert!(
                daemon
                    .dispatch(
                        caller,
                        Request::SetSetting {
                            key: "agents.policy.default".into(),
                            value: "deny".into(),
                        },
                    )
                    .is_err()
            );
        }

        // Local peer whose executable is NOT `thurm` CLI cannot mutate agents / agents.policy* or
        // reserved legacy managed chat settings via SetSetting, and extensions hit their own guard.
        for (protected_key, value) in [
            ("agents", "deny"),
            (" agents ", "deny"),
            ("agents.policy", "deny"),
            ("agents.policy.default", "deny"),
            ("agents.managed_roots", r#"["/project"]"#),
            ("agents.managed_remote", "true"),
            ("agents.managed_persist", "true"),
            ("agents.managed_codex_full_access", "true"),
        ] {
            let req = Request::SetSetting {
                key: protected_key.into(),
                value: value.into(),
            };
            let non_cli_err = daemon.dispatch(&local, req.clone()).unwrap_err();
            assert!(
                non_cli_err.contains("thurm CLI"),
                "key={protected_key}: {non_cli_err}"
            );

            let ext_err = daemon
                .ext_call(
                    &local,
                    thurm_proto::ext::method::REQUEST,
                    serde_json::json!({ "request": req }),
                )
                .unwrap_err();
            assert!(
                ext_err.contains("cannot be modified by extensions"),
                "ext SetSetting key={protected_key}: {ext_err}"
            );
        }

        // Retired wire slots reject direct and extension requests without executing anything.
        for retired_req in [
            Request::RetiredManagedChat {
                payload: r#"{"op":"list"}"#.into(),
            },
            Request::RetiredAgentHistory {
                pane: 1,
                before_seq: None,
                limit: Some(10),
            },
        ] {
            assert!(daemon.dispatch(&local, retired_req.clone()).is_err());
            let ext_err = daemon
                .ext_call(
                    &local,
                    thurm_proto::ext::method::REQUEST,
                    serde_json::json!({ "request": retired_req }),
                )
                .unwrap_err();
            assert!(ext_err.contains("not through `request`"), "{ext_err}");
        }
        assert!(
            daemon
                .ext_call(
                    &local,
                    thurm_proto::ext::method::REQUEST,
                    serde_json::json!({
                        "request": {
                            "GetPolicyAudit": {}
                        }
                    }),
                )
                .is_err()
        );
        assert!(
            daemon
                .ext_call(
                    &local,
                    thurm_proto::ext::method::REQUEST,
                    serde_json::json!({
                        "request": "ClearPolicyAudit"
                    }),
                )
                .is_err()
        );

        // Verified local peer succeeds on GetPolicyAudit & ClearPolicyAudit.
        assert!(matches!(
            daemon
                .dispatch(&local, Request::GetPolicyAudit(PolicyAuditQuery::default()))
                .unwrap(),
            Response::PolicyAudit(_)
        ));
        assert!(matches!(
            daemon.dispatch(&local, Request::ClearPolicyAudit).unwrap(),
            Response::Ok
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ai_detail_job_suppresses_when_policy_pending_and_threads_escalated() {
        let dir = std::env::temp_dir().join(format!("thurm-pol-ai-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (ui, ui_rx) = daemon.add_client();
        ui.ui.store(true, Ordering::Relaxed);
        ui.pending_prompt.store(true, Ordering::Relaxed);
        ui.agent_policy.store(true, Ordering::Relaxed);
        *ui.principal.lock() = Some(local_principal());

        let pane = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();

        let (prompt_id, episode) = {
            let p = daemon.pane(pane).unwrap();
            let mut st = p.state.lock();
            st.agent.saw_foreground(Some(1));
            st.agent.apply_hook(
                Some(1),
                "claude",
                "Claude Code",
                "permission-prompt",
                Some("s-ai".into()),
                Some("Bash: rm -rf /tmp/x".into()),
            );
            st.agent.refresh();
            let pid = st.agent.permission_prompt().unwrap();
            st.agent.set_policy_pending(pid, true);
            (pid, st.agent.episode())
        };

        // While policy_pending is true, AiJob::Detail AND agent_notifications_with_notice suppress emission.
        daemon.update_agent(pane, |st| {
            assert!(st.agent.is_policy_pending());
            let current = st.agent.episode() == episode && !st.agent.is_policy_pending();
            assert!(!current);
            let suppressed = daemon.agent_notifications_with_notice(
                pane,
                st,
                None,
                None,
                st.info.agent.as_ref(),
                st.agent.notice_state_for(st.info.agent.as_ref()),
            );
            assert!(suppressed.is_empty(), "policy_pending must suppress agent notifications");
            Vec::new()
        });

        // Once policy clears pending and marks escalated, notification carries escalated + rule.
        daemon.update_agent(pane, |st| {
            st.agent.set_policy_pending(prompt_id, false);
            st.agent
                .set_permission_policy_meta(prompt_id, true, Some("escalate-rm".into()));
            let permission = st.agent.permission_prompt();
            let escalated = st.agent.is_permission_escalated();
            let policy_rule = st.agent.permission_policy_rule();
            vec![Outgoing {
                event: Event::NotifyPromptV2 {
                    pane,
                    title: "Claude Code".into(),
                    body: "rm -rf /tmp/x".into(),
                    permission,
                    sound: Some("default".into()),
                    request: st.agent.permission_request(),
                    escalated,
                    policy_rule,
                },
                push_kind: Some(crate::push::NoticeKind::Permission),
                shell_title: None,
                pane_uid: None,
                escalated,
            }]
        });

        let mut saw_v2 = false;
        while let Ok(msg) = ui_rx.try_recv() {
            if let ServerMessage::Event(Event::NotifyPromptV2 {
                pane: p,
                escalated,
                policy_rule,
                ..
            }) = msg
                && p == pane
            {
                assert!(escalated);
                assert_eq!(policy_rule.as_deref(), Some("escalate-rm"));
                saw_v2 = true;
            }
        }
        assert!(saw_v2);

        // GetPendingPromptV2 also returns escalated=true and policy_rule.
        let Response::PendingPromptV2(Some(pp)) = daemon
            .dispatch(&ui, Request::GetPendingPromptV2 { pane })
            .unwrap()
        else {
            panic!("expected PendingPromptV2(Some)");
        };
        assert!(pp.escalated);
        assert_eq!(pp.policy_rule.as_deref(), Some("escalate-rm"));

        daemon.close_pane(pane);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod host_book_tests {
    use super::*;
    use base64::Engine;
    use p256::ecdsa::{SigningKey, signature::Signer};
    use thurm_proto::{HostBookPatch, Principal, PrincipalKind, SyncedHostRecord, TrustedWriter};

    fn test_temp_dir(name: &str) -> PathBuf {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let dir = std::env::temp_dir().join(format!(
            "thurm-hb-daemon-{name}-{}-{now}",
            std::process::id(),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn local_principal() -> Principal {
        Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        }
    }

    fn tailscale_principal(name: &str) -> Principal {
        Principal {
            kind: PrincipalKind::Tailscale,
            display: name.into(),
            via: Some("node".into()),
            ..Default::default()
        }
    }

    fn sign_patch(
        signing: &SigningKey,
        book_id: &str,
        base_revision: u64,
        records: Vec<SyncedHostRecord>,
    ) -> (HostBookPatch, String) {
        let sec1 = signing.verifying_key().to_sec1_point(false);
        let pubkey_b64 = base64::engine::general_purpose::STANDARD.encode(sec1.as_bytes());
        let mut patch = HostBookPatch {
            book_id: book_id.to_owned(),
            writer_pubkey: pubkey_b64.clone(),
            base_revision,
            records,
            signature: String::new(),
        };
        let canonical = thurm_proto::canonical_host_book_patch_bytes(&patch).unwrap();
        let sig: p256::ecdsa::Signature = signing.sign(&canonical);
        patch.signature = base64::engine::general_purpose::STANDARD.encode(sig.to_bytes());
        (patch, pubkey_b64)
    }

    #[test]
    fn host_book_owner_only_authorization_denies_non_owner_tailnet_and_none_principal() {
        let dir = test_temp_dir("auth");
        let mut cfg = Config::default();
        cfg.tailscale.allow_tailnet_members = true;
        cfg.tailscale.host_allow_identified = true;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let helper_pid = std::process::id();
        daemon.tailnet.set_test_helper_pid(helper_pid as i32);

        let (anon, anon_rx) = daemon.add_client();
        anon.host_book_sync.store(true, Ordering::Relaxed);

        let (non_owner, non_owner_rx) = daemon.add_client();
        *non_owner.principal.lock() = Some(tailscale_principal("coworker@tailnet"));
        *non_owner.peer_pid.lock() = Some(helper_pid);
        non_owner.mobile.store(true, Ordering::Relaxed);
        non_owner.host_book_sync.store(true, Ordering::Relaxed);
        non_owner.tailnet_owner.store(false, Ordering::Release);

        let (spoofed_owner, spoofed_rx) = daemon.add_client();
        *spoofed_owner.principal.lock() = Some(tailscale_principal("spoof@tailnet"));
        *spoofed_owner.peer_pid.lock() = Some(helper_pid.saturating_add(9999));
        spoofed_owner.mobile.store(true, Ordering::Relaxed);
        spoofed_owner.host_book_sync.store(true, Ordering::Relaxed);
        spoofed_owner.tailnet_owner.store(true, Ordering::Release);

        let (owner_mobile, owner_rx) = daemon.add_client();
        *owner_mobile.principal.lock() = Some(tailscale_principal("me@tailnet"));
        *owner_mobile.peer_pid.lock() = Some(helper_pid);
        owner_mobile.mobile.store(true, Ordering::Relaxed);
        owner_mobile.host_book_sync.store(true, Ordering::Relaxed);
        owner_mobile.tailnet_owner.store(true, Ordering::Release);

        let (local, local_rx) = daemon.add_client();
        *local.principal.lock() = Some(local_principal());
        local.ui.store(true, Ordering::Relaxed);
        local.host_book_sync.store(true, Ordering::Relaxed);

        let writer = TrustedWriter {
            label: "iPhone".into(),
            pubkey: "AAAA".into(),
            added_at_ms: 1,
        };
        let empty_patch = HostBookPatch {
            book_id: "b".into(),
            writer_pubkey: "AAAA".into(),
            base_revision: 0,
            records: vec![],
            signature: "BBBB".into(),
        };

        // Anonymous & non-owner & non-helper-spoofed clients fail closed on everything.
        for c in [&anon, &non_owner, &spoofed_owner] {
            assert!(daemon.dispatch(c, Request::HostBookGet).is_err());
            assert!(daemon.dispatch(c, Request::HostBookSyncPush(empty_patch.clone())).is_err());
            assert!(
                daemon
                    .dispatch(c, Request::HostBookTrustWriter { writer: writer.clone() })
                    .is_err()
            );
            assert!(
                daemon
                    .dispatch(c, Request::HostBookUntrustWriter { pubkey: "AAAA".into() })
                    .is_err()
            );
            assert!(
                daemon
                    .dispatch(c, Request::TailnetDiscover(Default::default()))
                    .is_err()
            );
        }

        // Tailnet owner mobile gets HostBookGet, cannot call local-only trust/untrust/discover.
        assert!(matches!(
            daemon.dispatch(&owner_mobile, Request::HostBookGet),
            Ok(Response::HostBook(_))
        ));
        assert!(
            daemon
                .dispatch(&owner_mobile, Request::HostBookTrustWriter { writer: writer.clone() })
                .is_err()
        );
        assert!(
            daemon
                .dispatch(&owner_mobile, Request::HostBookUntrustWriter { pubkey: "AAAA".into() })
                .is_err()
        );
        assert!(
            daemon
                .dispatch(&owner_mobile, Request::TailnetDiscover(Default::default()))
                .is_err()
        );

        // Verified local client succeeds on HostBookGet and broadcasts reach ONLY owner_mobile + local.
        let Response::HostBook(book) = daemon.dispatch(&local, Request::HostBookGet).unwrap() else {
            panic!("expected Response::HostBook");
        };
        daemon.broadcast_host_book_updated(book);
        assert!(anon_rx.try_recv().is_err());
        assert!(non_owner_rx.try_recv().is_err());
        assert!(spoofed_rx.try_recv().is_err());
        assert!(matches!(
            owner_rx.try_recv(),
            Ok(ServerMessage::Event(Event::HostBookUpdated(_)))
        ));
        assert!(matches!(
            local_rx.try_recv(),
            Ok(ServerMessage::Event(Event::HostBookUpdated(_)))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_book_sync_push_and_revoke_phone_atomically() {
        let dir = test_temp_dir("sync-revoke");
        let mut cfg = Config::default();
        cfg.remote.push(thurm_config::RemoteConfig {
            name: "prod".into(),
            mode: thurm_config::RemoteMode::Thurmd,
            host: "ssh://alice@prod.internal:2222".into(),
            user: Some("alice".into()),
            socket: None,
            enabled: true,
            clipboard_read: Default::default(),
            tailnet: None,
            iroh: None,
            daemon_id: None,
            forward_links: true,
            icon: None,
            wireguard: None,
            transport: None,
            identity_file: None,
            host_keys: vec![],
            mosh_server: None,
            mosh_ports: None,
            aliases: vec![],
        });
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let helper_pid = std::process::id();
        daemon.tailnet.set_test_helper_pid(helper_pid as i32);

        let (local, _) = daemon.add_client();
        *local.principal.lock() = Some(local_principal());
        let (owner_mobile, _) = daemon.add_client();
        *owner_mobile.principal.lock() = Some(tailscale_principal("me@tailnet"));
        *owner_mobile.peer_pid.lock() = Some(helper_pid);
        owner_mobile.mobile.store(true, Ordering::Relaxed);
        owner_mobile.tailnet_owner.store(true, Ordering::Release);

        let Response::HostBook(initial) = daemon.dispatch(&local, Request::HostBookGet).unwrap()
        else {
            panic!("expected HostBook");
        };
        assert_eq!(initial.records.len(), 1);
        assert_eq!(initial.records[0].name, "prod");

        // Trust an iOS P-256 writer labeled "iPhone 16".
        let mut seed = [0u8; 32];
        seed[31] = 7;
        let signing = SigningKey::from_slice(&seed).unwrap();
        let sec1_b64 = base64::engine::general_purpose::STANDARD
            .encode(signing.verifying_key().to_sec1_point(false).as_bytes());
        daemon
            .dispatch(
                &local,
                Request::HostBookTrustWriter {
                    writer: TrustedWriter {
                        label: "iPhone 16".into(),
                        pubkey: sec1_b64.clone(),
                        added_at_ms: 100,
                    },
                },
            )
            .unwrap();

        let rec = SyncedHostRecord {
            id: "rec-phone-1".into(),
            name: "staging".into(),
            ssh_host: Some("staging.ts.net".into()),
            ssh_port: Some(22),
            ssh_user: Some("deploy".into()),
            ssh_target: Some("deploy@staging.ts.net".into()),
            ssh_socket: None,
            ssh_host_keys: vec![],
            tailnet_url: Some("wss://staging.ts.net/v1/connect".into()),
            plain_urls: vec!["ws://100.64.0.22:7297/v1/connect".into()],
            daemon_id: None,
            icon: None,
            forward_links: false,
            enabled: true,
            rev: 1,
            updated_at_ms: 200,
            writer_id: sec1_b64.clone(),
            deleted: false,
        };
        let (patch, _) = sign_patch(&signing, &initial.book_id, initial.revision, vec![rec]);
        let Response::HostBook(merged) = daemon
            .dispatch(&owner_mobile, Request::HostBookSyncPush(patch))
            .unwrap()
        else {
            panic!("expected merged HostBook");
        };
        assert_eq!(merged.records.len(), 2);
        // Mac [[remote]] config was NEVER overwritten or extended by HostBookSyncPush!
        assert_eq!(daemon.config.read().remote.len(), 1);
        assert_eq!(daemon.config.read().remote[0].name, "prod");

        // Revoking "iPhone 16" atomically removes its trusted writer and persists.
        daemon
            .dispatch(&local, Request::RevokePhone { name: "iPhone 16".into() })
            .unwrap();
        let reloaded = crate::host_book::HostBookStore::load(&dir.join("state"));
        assert!(reloaded.writers().is_empty());

        let rec2 = SyncedHostRecord {
            id: "rec-phone-2".into(),
            name: "rogue".into(),
            ssh_host: Some("rogue.ts.net".into()),
            ssh_port: Some(22),
            ssh_user: Some("root".into()),
            ssh_target: None,
            ssh_socket: None,
            ssh_host_keys: vec![],
            tailnet_url: None,
            plain_urls: vec![],
            daemon_id: None,
            icon: None,
            forward_links: false,
            enabled: true,
            rev: 1,
            updated_at_ms: 300,
            writer_id: sec1_b64,
            deleted: false,
        };
        let (patch2, _) = sign_patch(&signing, &initial.book_id, merged.revision, vec![rec2]);
        assert!(
            daemon
                .dispatch(&owner_mobile, Request::HostBookSyncPush(patch2))
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_book_list_writers_and_unavailable_signing_key_gates() {
        let dir = test_temp_dir("list-writers");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let helper_pid = std::process::id();
        daemon.tailnet.set_test_helper_pid(helper_pid as i32);

        let (anon, _) = daemon.add_client();
        let (owner_mobile, _) = daemon.add_client();
        *owner_mobile.principal.lock() = Some(tailscale_principal("me@tailnet"));
        *owner_mobile.peer_pid.lock() = Some(helper_pid);
        owner_mobile.mobile.store(true, Ordering::Relaxed);
        owner_mobile.tailnet_owner.store(true, Ordering::Release);
        let (local, _) = daemon.add_client();
        *local.principal.lock() = Some(local_principal());

        let mut seed = [0u8; 32];
        seed[31] = 13;
        let signing = SigningKey::from_slice(&seed).unwrap();
        let sec1_b64 = base64::engine::general_purpose::STANDARD
            .encode(signing.verifying_key().to_sec1_point(false).as_bytes());
        daemon
            .dispatch(
                &local,
                Request::HostBookTrustWriter {
                    writer: TrustedWriter {
                        label: "iPad Pro".into(),
                        pubkey: sec1_b64.clone(),
                        added_at_ms: 4242,
                    },
                },
            )
            .unwrap();

        // Non-local callers (including tailnet owner mobile!) cannot list writers.
        assert!(daemon.dispatch(&anon, Request::HostBookListWriters).is_err());
        assert!(
            daemon
                .dispatch(&owner_mobile, Request::HostBookListWriters)
                .is_err()
        );

        let Response::HostBookWriters(writers) =
            daemon.dispatch(&local, Request::HostBookListWriters).unwrap()
        else {
            panic!("expected HostBookWriters");
        };
        assert_eq!(writers.len(), 1);
        assert_eq!(writers[0].name, "iPad Pro");
        assert_eq!(writers[0].pubkey, sec1_b64);
        assert_eq!(writers[0].added_at_ms, 4242);

        // If signing key is unavailable, both HostBookGet and HostBookSyncPush fail closed.
        let book_id = daemon.host_book.lock().book_id().to_owned();
        daemon.host_book.lock().clear_signing_key_for_test();
        assert_eq!(
            daemon.dispatch(&local, Request::HostBookGet).unwrap_err(),
            "host-book signing key unavailable"
        );
        let rec = SyncedHostRecord {
            id: "rec-nokey".into(),
            name: "box".into(),
            ssh_host: Some("box.ts.net".into()),
            ssh_port: Some(22),
            ssh_user: Some("alice".into()),
            ssh_target: None,
            ssh_socket: None,
            ssh_host_keys: vec![],
            tailnet_url: None,
            plain_urls: vec![],
            daemon_id: None,
            icon: None,
            forward_links: false,
            enabled: true,
            rev: 1,
            updated_at_ms: 500,
            writer_id: sec1_b64,
            deleted: false,
        };
        let (patch, _) = sign_patch(&signing, &book_id, 0, vec![rec]);
        assert_eq!(
            daemon
                .dispatch(&owner_mobile, Request::HostBookSyncPush(patch))
                .unwrap_err(),
            "host-book signing key unavailable"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
