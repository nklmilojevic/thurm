//! Files to and from this host on byte streams ([`thurm_proto::CAP_TRANSFER`] and
//! [`thurm_proto::CAP_TRANSFER_CWD`]).
//!
//! Two upload destinations are supported:
//! - **Private Drops** ([`thurm_proto::UploadDestination::Drops`], [`thurm_proto::CAP_TRANSFER`]):
//!   files land in `<state>/drops/<pane>/<batch>/<name>`, staged under `.parts/` and moved into
//!   place once exactly the announced bytes arrive. Completed Drops batches are automatically
//!   pruned by age ([`KEEP`]) and quota ([`MAX_KEPT`]).
//! - **Pane working directory** ([`thurm_proto::UploadDestination::PaneCwd`],
//!   [`thurm_proto::CAP_TRANSFER_CWD`]): regular files and recursive folder trees are assembled in
//!   a private `0o700` staging directory inside the pane's anchored working directory, have their
//!   permissions applied once complete, and are published atomically without overwriting existing
//!   entries (appending ` (2)`, ` (3)`…). Direct uploads remain in the working directory after
//!   completion and are never pruned by Drops retention.
//!
//! When the last entry of a batch lands, the daemon verifies the published paths, pastes them
//! into the pane (bracketed paste applies), and only then closes the batch's streams `Ok`. A
//! failure, cancellation, or client disconnect before completion rolls back only tracked
//! upload-created entries (never deleting unowned files) and types nothing.
//!
//! Downloads send one regular file, resolved against the pane's working directory.
//!
//! Copies ([`thurm_proto::CAP_COPY`], `thurm cp`) write one file where its sender says, or send
//! the one it names: paths are the daemon's user's own, `~` and relative ones under its home.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::{Condvar, Mutex};
use thurm_proto::stream::{self, MAX_DATA, StreamClose, StreamFrame};

use crate::server::DaemonStream;
use thurm_proto::{
    DownloadInfo, MAX_UPLOAD_BATCH_BYTES, PaneId, Principal, UploadBatch, UploadDestination,
    UploadEntryKind,
};

use crate::daemon::Daemon;
use crate::streams::{Kind, OpenStream};

/// The largest file one upload takes.
pub const MAX_FILE: u64 = 4 << 30;
/// The most files in one batch.
pub const MAX_BATCH: u32 = thurm_proto::MAX_UPLOAD_BATCH;
/// Files reserved and not landed yet, per pane.
pub const MAX_RESERVED_PER_PANE: usize = 64;
/// What an upload must leave free on the disk.
pub const MIN_FREE: u64 = 1 << 30;
/// Files the disk must still be able to take (inodes) after an upload.
pub const MIN_FREE_FILES: u64 = 10_000;
/// Batches not complete yet, per client and over all: each holds the streams of its landed
/// files until the last arrives.
pub const MAX_WAITING_BATCHES_PER_CLIENT: usize = 8;
pub const MAX_WAITING_BATCHES: usize = 32;
/// Files of batches not complete yet, over all, whether on their way or landed and waiting for
/// the rest: each takes a stream (and threads) once sent.
pub const MAX_WAITING_FILES: usize = 512;
/// Drops on disk, kept or on their way, over all panes, however small.
pub const MAX_KEPT_BATCHES: usize = 1024;
/// What one file or directory takes on disk at least: an empty file is not free. 4 KiB, or
/// `THURM_TRANSFER_BLOCK` (tests, to count in bytes).
fn block() -> u64 {
    static BLOCK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BLOCK.get_or_init(|| {
        std::env::var("THURM_TRANSFER_BLOCK")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|b| *b > 0)
            .unwrap_or(4096)
    })
}
/// Uploads kept, over all panes; the oldest batches go first.
pub const MAX_KEPT: u64 = 8 << 30;
/// How long uploads are kept.
pub const KEEP: Duration = Duration::from_secs(24 * 60 * 60);
/// How often kept uploads are pruned while nothing else asks for it.
pub const PRUNE_EVERY: Duration = Duration::from_secs(10 * 60);
/// How long a download that sent its file waits for its caller to say it has it.
pub const ACK: Duration = Duration::from_secs(30);
/// Downloads sending at once, per pane.
pub const MAX_DOWNLOADS_PER_PANE: usize = 4;
/// The pane downloads of [`thurm_proto::Request::CopyFrom`] are counted under: none (pane ids
/// start at 1), so they share one limit of their own.
const NO_PANE: PaneId = 0;
/// The longest file name, in bytes.
const NAME_MAX: usize = 255;
/// Where files are written until whole, inside a batch's directory.
const PARTS: &str = ".parts";
/// When a batch was complete (milliseconds since the Unix epoch), inside its directory: what it
/// is aged from, by this daemon and the next.
const DONE: &str = ".done";

/// A kept batch: since when it is aged, what it takes on disk, in reclaimable disk bytes, and in files.
#[derive(Clone)]
struct Kept {
    since: SystemTime,
    size: u64,
    reclaimable: u64,
    files: u64,
    dir: PathBuf,
}

/// Resolved working directory for direct-to-CWD upload admission.
pub struct ResolvedCwd {
    pub path: String,
    /// Authoritative `(dev, ino)` identity opened from `/proc/<pid>/cwd` on Linux, when available.
    /// `open_writable_cwd` verifies the opened directory matches this identity and refuses any
    /// mismatch without falling back to another path.
    pub expected_id: Option<(u64, u64)>,
    /// Keeps the procfs CWD descriptor alive until `open_writable_cwd` finishes its check.
    pub _guard_fd: Option<OwnedFd>,
}

pub struct Transfers {
    root: PathBuf,
    state: Mutex<State>,
    changed: Condvar,
    /// A batch nothing happened to for this long has stalled (a ticket never used).
    idle: Duration,
    /// [`MAX_KEPT`], or `THURM_TRANSFER_MAX_KEPT` (tests).
    max_kept: u64,
    /// [`KEEP`], or `THURM_TRANSFER_KEEP_MS` (tests).
    keep: Duration,
    /// A pause between a batch's last file landing and its paths being typed:
    /// `THURM_TRANSFER_PASTE_DELAY_MS` (tests), none otherwise.
    paste_delay: Duration,
    /// A pause during private pre-publication finalization (after entering `Preparing` and
    /// before committing roots): `THURM_TRANSFER_FINALIZE_DELAY_MS` (tests), none otherwise.
    finalize_delay: Duration,
    /// [`ACK`], or `THURM_TRANSFER_ACK_MS` (tests).
    ack: Duration,
    /// [`MAX_WAITING_FILES`], or `THURM_TRANSFER_MAX_WAITING_FILES` (tests).
    max_waiting_files: usize,
    /// [`MAX_KEPT_BATCHES`], or `THURM_TRANSFER_MAX_DROPS` (tests).
    max_drops: usize,
    /// How long a stream ticket lasts unused.
    ticket_ttl: Duration,
    /// What batches' pulses count from.
    epoch: Instant,
}

/// A duration in milliseconds from the environment variable `var`, else `default` (tests).
fn env_ms(var: &str, default: Duration) -> Duration {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(default, Duration::from_millis)
}

#[derive(Default)]
struct State {
    batches: HashMap<u64, Batch>,
    next: u64,
    downloads: HashMap<PaneId, usize>,
    /// The last walk of the kept drops, and when: reused for a moment (the files of one drop
    /// come one after the other), forgotten whenever the daemon changes a batch or deletes one.
    kept_seen: Option<(Instant, Vec<Kept>)>,
}

/// How long a walk of the kept drops is reused.
const KEPT_FRESH: Duration = Duration::from_secs(1);

enum BatchDest {
    Drops {
        dir: PathBuf,
    },
    PaneCwd {
        dir: PathBuf,
        dir_fd: Arc<OwnedFd>,
        cwd_dev: u64,
        cwd_ino: u64,
        /// Private `0o700` staging directory inside `dir_fd`, removed once published or cleaned up.
        stage_name: String,
        stage_fd: Arc<OwnedFd>,
        stage_dev: u64,
        stage_ino: u64,
        /// Top-level items ordered by `root_index` for publishing and typing.
        roots: BTreeMap<u32, CwdRoot>,
        /// Distinct directory paths already counted in inode/block admission, keyed by `(root_idx, rel_path)`.
        reserved_dirs: HashSet<(u32, Vec<String>)>,
        /// Admitted nested directories not yet created on disk via `mkdirat`.
        uncreated_dirs: Arc<AtomicU64>,
        /// Whether exclusive directory rename (`rename_noreplace_at`) has been probed in `stage_fd`.
        dir_rename_probed: bool,
        /// Cumulative bytes reserved across this batch.
        total_bytes: u64,
    },
    /// Completed or cleaned-up batch whose staging handles and descriptors have been released.
    Released,
}

#[derive(Clone)]
struct CreatedFile {
    #[allow(dead_code)]
    name: String,
    #[allow(dead_code)]
    dev: u64,
    #[allow(dead_code)]
    ino: u64,
}

struct CwdDirEntry {
    dev: u64,
    ino: u64,
    rel_path: Vec<String>,
}

struct CwdCreatedFile {
    rel_path: Vec<String>,
    dev: u64,
    ino: u64,
}

/// Synchronized per-folder-root staging and publication state for a `PaneCwd` batch.
/// Stores `(dev, ino)` identities rather than permanent directory descriptors so deep or
/// concurrent folder drops stay within bounded descriptor usage.
struct CwdRootStage {
    stage_name: String,
    dev: u64,
    ino: u64,
    /// Allocated directories inside this root, keyed by exact source relative path (`[]` = root).
    dirs_by_path: HashMap<Vec<String>, CwdDirEntry>,
    /// Reverse `(dev, ino) -> exact relative path` map to detect case-insensitive dir collisions.
    path_by_inode: HashMap<(u64, u64), Vec<String>>,
    /// Recorded modes from explicit `CwdDir` entries, applied bottom-up after descendants land.
    dir_modes: HashMap<Vec<String>, u32>,
    /// Upload-created files inside this root, tracked by exact rel_path + `(dev, ino)` for private-stage cleanup.
    created_files: Vec<CwdCreatedFile>,
    /// Final published directory name inside `cwd_fd` once atomically moved out of `stage_fd`.
    published_name: Option<String>,
}

struct CwdFileStage {
    original_name: String,
    stage_name: String,
    staged_id: Option<(u64, u64)>,
    published: Option<CreatedFile>,
}

#[derive(Clone)]
enum CwdRoot {
    File(Arc<Mutex<CwdFileStage>>),
    Dir {
        original_name: String,
        stage: Arc<Mutex<CwdRootStage>>,
    },
}

impl BatchDest {
    fn is_drops(&self) -> bool {
        matches!(self, Self::Drops { .. })
    }

    fn drops_dir(&self) -> Option<&Path> {
        match self {
            Self::Drops { dir } => Some(dir.as_path()),
            Self::PaneCwd { .. } | Self::Released => None,
        }
    }

    fn cleanup(&self) {
        match self {
            Self::Drops { dir } => {
                remove_batch(dir);
            }
            Self::PaneCwd {
                dir_fd,
                stage_name,
                stage_fd,
                stage_dev,
                stage_ino,
                roots,
                ..
            } => {
                // Keep destructive cleanup strictly inside the private `0o700` staging directory.
                // Never unlink or rmdir already-published roots in mutable `dir_fd`: doing so by
                // name after `fstatat` races with concurrent replacement by another process.
                for root in roots.values() {
                    match root {
                        CwdRoot::File(file_stage) => {
                            let fs = file_stage.lock();
                            if fs.published.is_none()
                                && let Some((dev, ino)) = fs.staged_id
                            {
                                unlink_if_same_file_at(
                                    stage_fd.as_raw_fd(),
                                    &fs.stage_name,
                                    dev,
                                    ino,
                                );
                            }
                        }
                        CwdRoot::Dir { stage, .. } => {
                            let s = stage.lock();
                            if s.published_name.is_none() {
                                cleanup_staged_root_at(stage_fd.as_raw_fd(), &s.stage_name, &s);
                            }
                        }
                    }
                }
                rmdir_if_same_dir_at(dir_fd.as_raw_fd(), stage_name, *stage_dev, *stage_ino);
            }
            Self::Released => {}
        }
    }
}

/// Lifecycle phase of an active upload batch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchPhase {
    /// Receiving files/directories into staging; cancellation fails immediately.
    Receiving,
    /// Performing private pre-publication preparation (applying modes inside private staging,
    /// verifying CWD and paste eligibility). Cancellation is recorded in `abort_reason` and
    /// observed before committing; cleanup waits for the finalizer to exit this phase.
    Preparing,
    /// Point of no return: publishing roots to the destination and pasting paths into the pane.
    Committing,
}

struct Batch {
    pane: PaneId,
    client: u64,
    /// The client's name for it; `None` for a file sent alone.
    id: Option<String>,
    /// Filesystem device ID (`st_dev`) of the batch's destination directory, used to group
    /// pending disk-space and inode reservations per mount across both Drops and PaneCwd.
    fs_id: u64,
    dest: BatchDest,
    count: u32,
    files: BTreeMap<u32, Slot>,
    /// Names taken in `dir`.
    names: HashSet<String>,
    /// Current finalization/commit phase.
    phase: BatchPhase,
    /// Deferred cancellation/failure recorded while `phase == BatchPhase::Preparing`.
    abort_reason: Option<String>,
    outcome: Option<Result<(), String>>,
    /// When anything last happened to it, and whether it is still on its way: shared with its
    /// receiving streams, which mark it on every frame without the transfers lock.
    pulse: Arc<Pulse>,
    /// The streams writing a file of the batch now, by its index: shut when the batch fails,
    /// and until they have let go, the batch's directory stays and its bytes count.
    writers: Vec<(u32, DaemonStream)>,
}

/// A batch's last sign of life, kept without the transfers lock: an upload's every frame marks
/// it, and an admission walking or pruning the kept drops under that lock holds up none of them.
struct Pulse {
    /// Milliseconds since `Transfers::epoch`.
    at: AtomicU64,
    /// The batch is still on its way (it has not failed).
    on_way: AtomicBool,
}

impl Pulse {
    fn new(epoch: Instant) -> Arc<Pulse> {
        let p = Arc::new(Pulse {
            at: AtomicU64::new(0),
            on_way: AtomicBool::new(true),
        });
        p.touch(epoch);
        p
    }

    fn touch(&self, epoch: Instant) {
        self.at
            .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// How long since it was last marked.
    fn idle(&self, epoch: Instant) -> Duration {
        let now = epoch.elapsed().as_millis() as u64;
        Duration::from_millis(now.saturating_sub(self.at.load(Ordering::Relaxed)))
    }
}

#[derive(Clone)]
enum SlotTarget {
    Drops {
        path: PathBuf,
    },
    CwdTopFile {
        mode: u32,
        stage_fd: Arc<OwnedFd>,
        file_stage: Arc<Mutex<CwdFileStage>>,
    },
    CwdNestedFile {
        sub_path: Vec<String>,
        mode: u32,
        stage_fd: Arc<OwnedFd>,
        uncreated_dirs: Arc<AtomicU64>,
        root_stage: Arc<Mutex<CwdRootStage>>,
    },
    CwdDir {
        sub_path: Vec<String>,
        mode: u32,
        stage_fd: Arc<OwnedFd>,
        uncreated_dirs: Arc<AtomicU64>,
        root_stage: Arc<Mutex<CwdRootStage>>,
    },
}

struct Slot {
    target: SlotTarget,
    size: u64,
    is_dir: bool,
    /// Bytes already written to the staging file while in `SlotState::Writing`.
    written: Arc<AtomicU64>,
    /// Whether this file slot's inode has not yet been created on disk via `open`/`openat`.
    /// Cleared only after successful file creation (never on the `Reserved -> Writing` transition).
    pending_file_inode: Arc<AtomicBool>,
    state: SlotState,
    /// When its ticket was given: unused past the ticket's life, the file can never come.
    reserved: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Reserved,
    Writing,
    /// Of a failed batch, its writer gone: nothing of it is left to count.
    Gone,
    Landed,
}

impl Batch {
    fn waiting(&self) -> bool {
        self.outcome.is_none()
    }

    /// Its directory is in use: on its way, finalizing/committing, or still written to.
    fn busy(&self) -> bool {
        self.waiting() || self.phase != BatchPhase::Receiving || !self.writers.is_empty()
    }

    /// Whether `f` takes room: every file of a batch still on its way, and a file of a failed
    /// one while it is written.
    fn occupies(&self, f: &Slot) -> bool {
        f.state != SlotState::Gone
            && (self.waiting()
                || self.phase != BatchPhase::Receiving
                || f.state == SlotState::Writing)
    }

    /// Releases staging descriptors and per-slot handles once the batch has reached a final
    /// outcome and no writers or finalizers remain active.
    fn release_resources(&mut self) {
        if self.outcome.is_some()
            && self.writers.is_empty()
            && self.phase == BatchPhase::Receiving
        {
            self.dest = BatchDest::Released;
            self.files.clear();
            self.names.clear();
        }
    }
}

impl Transfers {
    pub fn new(root: PathBuf) -> Transfers {
        Transfers {
            root,
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            idle: crate::streams::ticket_ttl().max(Duration::from_secs(1)) * 2,
            max_kept: std::env::var("THURM_TRANSFER_MAX_KEPT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(MAX_KEPT),
            keep: env_ms("THURM_TRANSFER_KEEP_MS", KEEP),
            paste_delay: env_ms("THURM_TRANSFER_PASTE_DELAY_MS", Duration::ZERO),
            finalize_delay: env_ms("THURM_TRANSFER_FINALIZE_DELAY_MS", Duration::ZERO),
            ack: env_ms("THURM_TRANSFER_ACK_MS", ACK),
            max_waiting_files: std::env::var("THURM_TRANSFER_MAX_WAITING_FILES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(MAX_WAITING_FILES),
            max_drops: std::env::var("THURM_TRANSFER_MAX_DROPS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(MAX_KEPT_BATCHES),
            ticket_ttl: crate::streams::ticket_ttl(),
            epoch: Instant::now(),
        }
    }

    /// Ends stalled batches and deletes kept uploads past their time or over the limit, those
    /// left by an earlier daemon included: what keeps uploads within their promise when no
    /// new one comes.
    pub fn prune(&self) {
        let mut st = self.state.lock();
        self.sweep(&mut st);
        st.kept_seen = None;
        let kept = self.kept(&mut st);
        let busy = st
            .batches
            .values()
            .filter(|b| b.dest.is_drops() && b.busy())
            .count();
        self.make_room(kept, busy, 0, 0, 0);
        st.kept_seen = None;
    }

    /// [`thurm_proto::Request::UploadBegin`]: reserves the file's place in its batch and a
    /// stream to write it.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_begin(
        &self,
        daemon: &Daemon,
        client: u64,
        principal: Principal,
        pane: PaneId,
        name: &str,
        size: u64,
        batch: Option<UploadBatch>,
    ) -> Result<(String, u32), String> {
        self.upload_begin_with(
            daemon,
            client,
            principal,
            pane,
            name,
            size,
            batch,
            UploadDestination::Drops,
            UploadEntryKind::File,
            None,
            None,
            None,
        )
    }

    /// [`thurm_proto::Request::UploadBegin`] with destination, entry kind, permissions, root
    /// grouping, and resolved pane CWD for direct-to-CWD file and folder uploads.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_begin_with(
        &self,
        daemon: &Daemon,
        client: u64,
        principal: Principal,
        pane: PaneId,
        name: &str,
        size: u64,
        batch: Option<UploadBatch>,
        destination: UploadDestination,
        entry_kind: UploadEntryKind,
        mode: Option<u32>,
        root_index: Option<u32>,
        cwd: Option<&ResolvedCwd>,
    ) -> Result<(String, u32), String> {
        if size > MAX_FILE {
            return Err(format!(
                "{name} is too large to send (at most {} GiB)",
                MAX_FILE >> 30
            ));
        }
        if entry_kind == UploadEntryKind::Directory && size != 0 {
            return Err("a directory upload cannot carry file data".into());
        }
        if destination == UploadDestination::Drops {
            if entry_kind == UploadEntryKind::Directory {
                return Err("folder uploads require the pane working directory destination".into());
            }
            if mode.is_some() || root_index.is_some() {
                return Err(
                    "mode and root_index are only supported for pane working directory uploads"
                        .into(),
                );
            }
        }
        let rel_components: Option<Vec<String>> = if destination == UploadDestination::PaneCwd {
            let parts = thurm_proto::validate_upload_rel_path(name)?;
            Some(parts.into_iter().map(str::to_owned).collect())
        } else {
            None
        };
        let (id, index, count) = match batch {
            Some(b) => (Some(b.id), b.index, b.count),
            None => (None, 0, 1),
        };
        if count == 0 || count > MAX_BATCH {
            return Err(format!("at most {MAX_BATCH} files are sent at once"));
        }
        if index >= count {
            return Err(format!("file {index} of a batch of {count}"));
        }
        let mut st = self.state.lock();
        self.sweep(&mut st);
        let on_way = |b: &Batch, f: &Slot| b.occupies(f) && f.state != SlotState::Landed;
        let reserved: usize = st
            .batches
            .values()
            .filter(|b| b.pane == pane)
            .map(|b| b.files.values().filter(|f| on_way(b, f)).count())
            .sum();
        if reserved >= MAX_RESERVED_PER_PANE {
            return Err(format!(
                "too many files on their way to this pane (at most {MAX_RESERVED_PER_PANE})"
            ));
        }
        let incomplete = |b: &&Batch| b.waiting() && b.phase != BatchPhase::Committing;
        // Every file admitted will hold a stream until its batch is complete: they count from
        // their reservation, not from when they land.
        let waiting_files = st
            .batches
            .values()
            .filter(incomplete)
            .map(|b| b.files.len())
            .sum::<usize>();
        if waiting_files >= self.max_waiting_files {
            return Err(format!(
                "too many files are on their way in uploads not complete yet (at most {})",
                self.max_waiting_files
            ));
        }
        // The batch this file joins, checked before anything changes for it.
        let existing = id.as_ref().and_then(|id| {
            st.batches
                .iter()
                .filter(|(_, b)| b.client == client && b.pane == pane)
                .find(|(_, b)| b.id.as_ref() == Some(id))
                .map(|(serial, _)| *serial)
        });
        if existing.is_none() {
            let waiting = st.batches.values().filter(incomplete);
            if waiting.clone().filter(|b| b.client == client).count()
                >= MAX_WAITING_BATCHES_PER_CLIENT
            {
                return Err(format!(
                    "too many uploads from this app are not complete yet (at most {MAX_WAITING_BATCHES_PER_CLIENT})"
                ));
            }
            if waiting.count() >= MAX_WAITING_BATCHES {
                return Err(format!(
                    "too many uploads are not complete yet (at most {MAX_WAITING_BATCHES})"
                ));
            }
        }
        if let Some(b) = existing.and_then(|serial| st.batches.get(&serial)) {
            match &b.outcome {
                Some(Err(e)) => return Err(e.clone()),
                Some(Ok(())) => return Err("that batch was already sent".into()),
                None => {}
            }
            if b.count != count {
                return Err(format!("the batch has {} files, not {count}", b.count));
            }
            if b.files.contains_key(&index) || b.phase != BatchPhase::Receiving {
                return Err(format!("file {index} of the batch is already on its way"));
            }
            let same_dest = matches!(
                (&b.dest, destination),
                (BatchDest::Drops { .. }, UploadDestination::Drops)
                    | (BatchDest::PaneCwd { .. }, UploadDestination::PaneCwd)
            );
            if !same_dest {
                return Err("cannot mix upload destinations in one batch".into());
            }
        }

        if destination == UploadDestination::PaneCwd {
            let components = rel_components.expect("validated for PaneCwd");
            let root_idx = root_index.unwrap_or(index);
            let is_top_file = components.len() == 1 && entry_kind == UploadEntryKind::File;
            let file_mode = mode.map(|m| m & 0o777).unwrap_or(0o644);
            let dir_mode = if entry_kind == UploadEntryKind::Directory {
                mode.map(|m| (m & 0o777) | 0o700).unwrap_or(0o755)
            } else {
                0o755
            };

            // Enforce cumulative batch byte limit before allocating anything.
            let prev_total = existing
                .and_then(|serial| st.batches.get(&serial))
                .map_or(0, |b| match &b.dest {
                    BatchDest::PaneCwd { total_bytes, .. } => *total_bytes,
                    BatchDest::Drops { .. } | BatchDest::Released => 0,
                });
            let next_total = prev_total.saturating_add(size);
            if next_total > MAX_UPLOAD_BATCH_BYTES {
                return Err(format!(
                    "{name} exceeds the maximum upload batch size ({} GiB)",
                    MAX_UPLOAD_BATCH_BYTES >> 30
                ));
            }

            // Validate root consistency if joining an existing batch.
            if let Some(b) = existing.and_then(|serial| st.batches.get(&serial))
                && let BatchDest::PaneCwd { roots, .. } = &b.dest
                && let Some(existing_root) = roots.get(&root_idx)
            {
                if is_top_file {
                    return Err("duplicate root index for top-level file upload".into());
                }
                match existing_root {
                    CwdRoot::File { .. } => {
                        return Err("cannot attach folder entries to a file root".into());
                    }
                    CwdRoot::Dir { original_name, .. } => {
                        if original_name != &components[0] {
                            return Err("mismatched folder root name in upload batch".into());
                        }
                    }
                }
            }

            // Resolve and validate CWD when creating a new batch; reuse anchored CWD fd for
            // existing batches so a concurrent `cd` cannot split one drop across two folders.
            let new_cwd = if existing.is_none() {
                let resolved = cwd
                    .filter(|c| c.path.starts_with('/') && !c.path.contains('\0'))
                    .ok_or_else(|| {
                        "the pane's working directory is not known; cannot upload files here"
                            .to_owned()
                    })?;
                let (cwd_path, cwd_fd, cwd_dev, cwd_ino) =
                    open_writable_cwd(&resolved.path, resolved.expected_id)?;
                Some((cwd_path, Arc::new(cwd_fd), cwd_dev, cwd_ino))
            } else {
                None
            };

            let (check_dir, check_fd, fs_id) =
                match (&new_cwd, existing.and_then(|s| st.batches.get(&s))) {
                    (Some((p, fd, dev, _)), _) => (p.clone(), fd.clone(), *dev),
                    (
                        None,
                        Some(Batch {
                            fs_id,
                            dest: BatchDest::PaneCwd { dir, dir_fd, .. },
                            ..
                        }),
                    ) => (dir.clone(), dir_fd.clone(), *fs_id),
                    _ => return Err("the pane's working directory is not available".into()),
                };

            // Compute new directories this slot will allocate (staging dir, root stage dir, and
            // any not-yet-accounted nested directory prefixes).
            let mut new_nested_dirs: Vec<Vec<String>> = Vec::new();
            let mut new_root_dir = false;
            if !is_top_file {
                let existing_dest = existing.and_then(|s| st.batches.get(&s));
                let has_root = existing_dest.is_some_and(|b| {
                    matches!(&b.dest, BatchDest::PaneCwd { roots, .. } if roots.contains_key(&root_idx))
                });
                if !has_root {
                    new_root_dir = true;
                }
                let dir_segs = if entry_kind == UploadEntryKind::Directory {
                    &components[1..]
                } else {
                    &components[1..components.len().saturating_sub(1)]
                };
                for depth in 1..=dir_segs.len() {
                    let prefix = dir_segs[..depth].to_vec();
                    let already = existing_dest.is_some_and(|b| {
                        matches!(
                            &b.dest,
                            BatchDest::PaneCwd { reserved_dirs, .. }
                            if reserved_dirs.contains(&(root_idx, prefix.clone()))
                        )
                    });
                    if !already {
                        new_nested_dirs.push(prefix);
                    }
                }
            }
            let new_stage_dir = u64::from(existing.is_none());
            let new_dirs_count =
                new_stage_dir + u64::from(new_root_dir) + new_nested_dirs.len() as u64;
            let slot_file_inode = u64::from(entry_kind == UploadEntryKind::File);
            let slot_inodes = new_dirs_count.saturating_add(slot_file_inode);
            let slot_bytes = new_dirs_count
                .saturating_mul(block())
                .saturating_add(if entry_kind == UploadEntryKind::File {
                    charge(size)
                } else {
                    0
                });

            let (pending_bytes, pending_inodes) = pending_on_fs(&st.batches, fs_id);
            if let Some(free_inodes) = free_files_fd(check_fd.as_raw_fd(), &check_dir)? {
                let needed_inodes = MIN_FREE_FILES
                    .saturating_add(pending_inodes)
                    .saturating_add(slot_inodes);
                if free_inodes < needed_inodes {
                    return Err(format!(
                        "this host's disk can take too few more files ({free_inodes} left)"
                    ));
                }
            }
            let free_bytes = free_space_fd(check_fd.as_raw_fd(), &check_dir)?;
            let needed_bytes = MIN_FREE
                .saturating_add(pending_bytes)
                .saturating_add(slot_bytes);
            if free_bytes < needed_bytes {
                return Err(format!(
                    "not enough free space in {} for {name}: {} MiB free, and {} GiB must stay free",
                    check_dir.display(),
                    free_bytes >> 20,
                    MIN_FREE >> 30
                ));
            }

            let serial = existing.unwrap_or_else(|| {
                st.next += 1;
                st.next
            });
            let claimant = principal.clone();
            let ticket = daemon.streams.reserve(
                Kind::Upload {
                    batch: serial,
                    index,
                },
                client,
                principal,
            )?;
            let release = || {
                let _ = daemon.streams.claim(&ticket.0, &claimant);
            };

            let created = existing.is_none();
            if let Some((cwd_path, cwd_fd, cwd_dev, cwd_ino)) = new_cwd {
                let (stage_name, stage_fd, stage_dev, stage_ino) =
                    match create_private_stage_dir_at(cwd_fd.as_raw_fd()) {
                        Ok(s) => s,
                        Err(e) => {
                            release();
                            return Err(e);
                        }
                    };
                st.batches.insert(
                    serial,
                    Batch {
                        pane,
                        client,
                        id,
                        fs_id,
                        dest: BatchDest::PaneCwd {
                            dir: cwd_path,
                            dir_fd: cwd_fd,
                            cwd_dev,
                            cwd_ino,
                            stage_name,
                            stage_fd: Arc::new(stage_fd),
                            stage_dev,
                            stage_ino,
                            roots: BTreeMap::new(),
                            reserved_dirs: HashSet::new(),
                            uncreated_dirs: Arc::new(AtomicU64::new(0)),
                            dir_rename_probed: false,
                            total_bytes: 0,
                        },
                        count,
                        files: BTreeMap::new(),
                        names: HashSet::new(),
                        phase: BatchPhase::Receiving,
                        abort_reason: None,
                        outcome: None,
                        pulse: Pulse::new(self.epoch),
                        writers: Vec::new(),
                    },
                );
            }

            let slot_res: Result<SlotTarget, String> = (|| {
                let b = st.batches.get_mut(&serial).expect("batch just inserted");
                let BatchDest::PaneCwd {
                    stage_fd,
                    roots,
                    reserved_dirs,
                    uncreated_dirs,
                    dir_rename_probed,
                    total_bytes,
                    ..
                } = &mut b.dest
                else {
                    unreachable!("PaneCwd batch")
                };
                if is_top_file {
                    let file_stage = Arc::new(Mutex::new(CwdFileStage {
                        original_name: components[0].clone(),
                        stage_name: format!("f{root_idx}"),
                        staged_id: None,
                        published: None,
                    }));
                    roots.insert(root_idx, CwdRoot::File(file_stage.clone()));
                    *total_bytes = next_total;
                    Ok(SlotTarget::CwdTopFile {
                        mode: file_mode,
                        stage_fd: stage_fd.clone(),
                        file_stage,
                    })
                } else {
                    if !*dir_rename_probed {
                        probe_dir_rename_noreplace_at(stage_fd.as_raw_fd())?;
                        *dir_rename_probed = true;
                    }
                    let root_stage = if let Some(CwdRoot::Dir { stage, .. }) = roots.get(&root_idx)
                    {
                        stage.clone()
                    } else {
                        let stage_name = format!("r{root_idx}");
                        let (dev, ino) =
                            create_staged_root_dir_at(stage_fd.as_raw_fd(), &stage_name)?;
                        let mut dirs_by_path = HashMap::new();
                        dirs_by_path.insert(
                            Vec::new(),
                            CwdDirEntry {
                                dev,
                                ino,
                                rel_path: Vec::new(),
                            },
                        );
                        let mut path_by_inode = HashMap::new();
                        path_by_inode.insert((dev, ino), Vec::new());
                        let stage = Arc::new(Mutex::new(CwdRootStage {
                            stage_name,
                            dev,
                            ino,
                            dirs_by_path,
                            path_by_inode,
                            dir_modes: HashMap::new(),
                            created_files: Vec::new(),
                            published_name: None,
                        }));
                        roots.insert(
                            root_idx,
                            CwdRoot::Dir {
                                original_name: components[0].clone(),
                                stage: stage.clone(),
                            },
                        );
                        stage
                    };
                    for prefix in &new_nested_dirs {
                        reserved_dirs.insert((root_idx, prefix.clone()));
                    }
                    if !new_nested_dirs.is_empty() {
                        uncreated_dirs.fetch_add(new_nested_dirs.len() as u64, Ordering::Relaxed);
                    }
                    *total_bytes = next_total;
                    let sub_path = components[1..].to_vec();
                    if entry_kind == UploadEntryKind::Directory {
                        Ok(SlotTarget::CwdDir {
                            sub_path,
                            mode: dir_mode,
                            stage_fd: stage_fd.clone(),
                            uncreated_dirs: uncreated_dirs.clone(),
                            root_stage,
                        })
                    } else {
                        Ok(SlotTarget::CwdNestedFile {
                            sub_path,
                            mode: file_mode,
                            stage_fd: stage_fd.clone(),
                            uncreated_dirs: uncreated_dirs.clone(),
                            root_stage,
                        })
                    }
                }
            })();

            let target = match slot_res {
                Ok(t) => t,
                Err(e) => {
                    if created && let Some(b) = st.batches.remove(&serial) {
                        b.dest.cleanup();
                    }
                    release();
                    return Err(e);
                }
            };

            let b = st.batches.get_mut(&serial).expect("batch just found");
            b.files.insert(
                index,
                Slot {
                    target,
                    size,
                    is_dir: entry_kind == UploadEntryKind::Directory,
                    written: Arc::new(AtomicU64::new(0)),
                    pending_file_inode: Arc::new(AtomicBool::new(
                        entry_kind == UploadEntryKind::File,
                    )),
                    state: SlotState::Reserved,
                    reserved: Instant::now(),
                },
            );
            b.pulse.touch(self.epoch);
            return Ok(ticket);
        }

        // Legacy / Drops destination: <state>/drops/<pane>/<batch>/<name>.
        make_private_dir(&self.root)?;
        let drops_fs_id = std::fs::metadata(&self.root)
            .map(|m| m.dev())
            .map_err(|e| format!("cannot inspect {}: {e}", self.root.display()))?;
        // Validate strict shell-quoting compatibility before allocating a ticket or receiving bytes.
        let cleaned_drop_name = clean_drop_name(name);
        crate::shell::try_shell_quote_strict(&self.root.join(&cleaned_drop_name).to_string_lossy())
            .map_err(str::to_owned)?;
        // What files on their way on this filesystem have yet to take: all of one not started,
        // the rest of one being written (what it wrote is out of the free space already), across
        // both Drops and PaneCwd batches sharing the same mount.
        let (pending, pending_inodes) = pending_on_fs(&st.batches, drops_fs_id);
        // Everything on its way or landed in a batch still open counts, with this file, against
        // what is kept: older drops make room, and what cannot fit is refused before a byte.
        let active: u64 = st
            .batches
            .values()
            .filter(|b| b.dest.is_drops())
            .flat_map(|b| b.files.values().filter(move |f| b.occupies(f)))
            .map(|f| charge(f.size))
            .sum();
        // A batch on its way is not among the drops kept: its directories (its own and its
        // parts') and the record it leaves once complete count here, beside its files.
        let on_way = st
            .batches
            .values()
            .filter(|b| b.dest.is_drops() && b.busy())
            .count() as u64;
        let on_way_dirs = on_way.saturating_mul(3 * block());
        // With its directories and its record, should it be the batch's first.
        let dir_cost = if existing.is_none() { 2 * block() } else { 0 };
        let record = if existing.is_none() { block() } else { 0 };
        let incoming = active
            .saturating_add(on_way_dirs)
            .saturating_add(charge(size))
            .saturating_add(dir_cost)
            .saturating_add(record);
        let too_much = || {
            format!(
                "{name} does not fit in what this host keeps of sent files ({} MiB)",
                self.max_kept >> 20
            )
        };
        if incoming > self.max_kept {
            return Err(too_much());
        }
        // The disk keeps its floor: kept drops may give way for it, but only if enough of them
        // can, and only once the file is admitted.
        let need = charge(size)
            .saturating_add(dir_cost)
            .saturating_add(pending)
            .saturating_add(MIN_FREE);
        // Drops past their time go first (`kept` deletes them): the space and files they leave
        // count before any are found missing. Only kept drops that can actually be deleted count
        // toward what admitting this file may still reclaim from them.
        let kept_now = self.kept(&mut st);
        let kept_checked: Vec<(Kept, bool)> = kept_now
            .into_iter()
            .map(|k| {
                let can_delete = deletable(&k.dir);
                (k, can_delete)
            })
            .collect();
        let recoverable: u64 = kept_checked
            .iter()
            .filter(|(_, del)| *del)
            .map(|(k, _)| k.reclaimable)
            .sum();
        let recoverable_files: u64 = kept_checked
            .iter()
            .filter(|(_, del)| *del)
            .map(|(k, _)| k.files)
            .sum();
        // A new batch's directory and its parts directory (and its pane's, for the pane's first),
        // and its record of being complete; the file and its part.
        let new_dirs = if existing.is_none() {
            2 + u64::from(std::fs::symlink_metadata(self.root.join(pane.to_string())).is_err())
        } else {
            0
        };
        let files_needed = new_dirs + u64::from(existing.is_none()) + 2 + pending_inodes;
        let files_avail = free_files(&self.root)?;
        let files_short = files_avail
            .map_or(0, |files| (MIN_FREE_FILES + files_needed).saturating_sub(files));
        let too_few_files =
            |files: u64| format!("this host's disk can take too few more files ({files} left)");
        if let Some(files) = files_avail
            && files_short > recoverable_files
        {
            return Err(too_few_files(files));
        }
        let free = free_space(&self.root)?;
        let short = need.saturating_sub(free);
        let no_space = |free: u64| {
            format!(
                "not enough free space for {name}: {} MiB free, and {} GiB must stay free",
                free >> 20,
                MIN_FREE >> 30
            )
        };
        if short > recoverable {
            return Err(no_space(free));
        }
        // A new batch's number is used up here, whatever follows: a ticket left by a refusal
        // below names a file that does not exist (its stream is refused), never another batch's.
        let serial = existing.unwrap_or_else(|| {
            st.next += 1;
            st.next
        });
        let claimant = principal.clone();
        let ticket = daemon.streams.reserve(
            Kind::Upload {
                batch: serial,
                index,
            },
            client,
            principal,
        )?;
        // A refusal from here on gives the ticket back (claimed and dropped): refused uploads
        // retried do not use up the client's tickets.
        let release = || {
            let _ = daemon.streams.claim(&ticket.0, &claimant);
        };
        // A new batch's directory first: if it cannot be made, nothing kept was deleted for it.
        let created = existing.is_none();
        if created {
            let dir = match self.new_batch_dir(pane) {
                Ok(dir) => dir,
                Err(e) => {
                    release();
                    return Err(e);
                }
            };
            st.batches.insert(
                serial,
                Batch {
                    pane,
                    client,
                    id,
                    fs_id: drops_fs_id,
                    dest: BatchDest::Drops { dir },
                    count,
                    files: BTreeMap::new(),
                    names: HashSet::from([PARTS.to_owned(), DONE.to_owned()]),
                    phase: BatchPhase::Receiving,
                    abort_reason: None,
                    outcome: None,
                    pulse: Pulse::new(self.epoch),
                    writers: Vec::new(),
                },
            );
        }
        let undo = |st: &mut State| {
            if created && let Some(b) = st.batches.remove(&serial) {
                b.dest.cleanup();
            }
            release();
        };
        // Only an admitted file makes older drops give way, and only what was deleted counts.
        // The drops looked at above, not walked again: the new batch is not among them.
        // Drops on their way count toward the drops kept, this new one included.
        let busy = st
            .batches
            .values()
            .filter(|b| b.dest.is_drops() && b.busy())
            .count();
        let (room, deleted) =
            self.make_room_checked(kept_checked, busy, incoming, short, files_short);
        // The walk stands for the next file unless something in it went.
        if deleted {
            st.kept_seen = None;
        }
        if !room {
            undo(&mut st);
            if files_short > 0
                && let Ok(Some(files)) = free_files(&self.root)
                && files < MIN_FREE_FILES + files_needed
            {
                return Err(too_few_files(files));
            }
            if short > 0
                && let Ok(free) = free_space(&self.root)
                && free < need
            {
                return Err(no_space(free));
            }
            return Err(too_much());
        }
        if files_short > 0 {
            match free_files(&self.root) {
                // The new batch's directories are made already: the rest remain.
                Ok(None) => {}
                Ok(Some(files)) if files >= MIN_FREE_FILES + files_needed - new_dirs => {}
                Ok(Some(files)) => {
                    undo(&mut st);
                    return Err(too_few_files(files));
                }
                Err(e) => {
                    undo(&mut st);
                    return Err(e);
                }
            }
        }
        if short > 0 {
            let free = match free_space(&self.root) {
                Ok(free) => free,
                Err(e) => {
                    undo(&mut st);
                    return Err(e);
                }
            };
            // The new batch's directories are on the disk already.
            if free.saturating_add(dir_cost) < need {
                undo(&mut st);
                return Err(no_space(free));
            }
        }
        let b = st.batches.get_mut(&serial).expect("batch just found");
        let name = unique_name(&mut b.names, &cleaned_drop_name);
        let path = b.dest.drops_dir().expect("drops batch").join(&name);
        b.files.insert(
            index,
            Slot {
                target: SlotTarget::Drops { path },
                size,
                is_dir: false,
                written: Arc::new(AtomicU64::new(0)),
                pending_file_inode: Arc::new(AtomicBool::new(true)),
                state: SlotState::Reserved,
                reserved: Instant::now(),
            },
        );
        b.pulse.touch(self.epoch);
        Ok(ticket)
    }

    /// [`thurm_proto::Request::DownloadBegin`]: checks the file and reserves a stream to send
    /// it, unless the caller has this version already.
    #[allow(clippy::too_many_arguments)]
    pub fn download_begin(
        &self,
        daemon: &Daemon,
        client: u64,
        principal: Principal,
        pane: PaneId,
        path: &str,
        cwd: Option<&str>,
        home: Option<&str>,
        if_version: Option<&str>,
        max_size: Option<u64>,
    ) -> Result<DownloadInfo, String> {
        let abs = resolve(path, cwd, home)?;
        let file = open_nonblocking(&abs).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
                format!("{path}: {}", thurm_proto::DOWNLOAD_NOT_FOUND)
            }
            _ => format!("cannot open {path}: {e}"),
        })?;
        let meta = file
            .metadata()
            .map_err(|e| format!("cannot read {path}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{path} is not a regular file"));
        }
        // Before any stream is reserved: a file over the limit is not sent at all.
        if let Some(max) = max_size.filter(|max| meta.len() > *max) {
            return Err(format!(
                "{path} is too large to send (at most {} GiB)",
                max >> 30
            ));
        }
        let info = DownloadInfo {
            ticket: None,
            expires_ms: 0,
            name: abs
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path: abs.display().to_string(),
            size: meta.len(),
            modified: modified_ms(&meta),
            version: version(&meta),
            not_modified: false,
        };
        if if_version.is_some() && info.version.as_deref() == if_version {
            return Ok(DownloadInfo {
                not_modified: true,
                ..info
            });
        }
        if self.state.lock().downloads.get(&pane).copied().unwrap_or(0) >= MAX_DOWNLOADS_PER_PANE {
            return Err(format!(
                "too many downloads from this pane at once (at most {MAX_DOWNLOADS_PER_PANE})"
            ));
        }
        let (ticket, expires_ms) = daemon.streams.reserve(
            Kind::Download {
                pane,
                path: abs,
                size: info.size,
                stamp: stamp(&meta),
            },
            client,
            principal,
        )?;
        Ok(DownloadInfo {
            ticket: Some(ticket),
            expires_ms,
            ..info
        })
    }

    /// [`thurm_proto::Request::CopyTo`]: checks where the file goes and reserves a stream to
    /// write it there.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_to_begin(
        &self,
        daemon: &Daemon,
        client: u64,
        principal: Principal,
        path: &str,
        name: &str,
        size: u64,
        mode: u32,
        replace: bool,
        home: Option<&str>,
    ) -> Result<(String, u32, String), String> {
        if size > MAX_FILE {
            return Err(format!(
                "{name} is too large to send (at most {} GiB)",
                MAX_FILE >> 30
            ));
        }
        let dest = copy_dest(path, name, home)?;
        let shown = dest.display().to_string();
        match std::fs::symlink_metadata(&dest) {
            Ok(m) if !m.is_file() => {
                return Err(format!(
                    "{} is not a regular file; it is not replaced",
                    dest.display()
                ));
            }
            Ok(_) if !replace => return Err(format!("{} {COPY_EXISTS}", dest.display())),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot read {}: {e}", dest.display())),
        }
        let dir = dest.parent().unwrap_or(Path::new("/"));
        if !dir.is_dir() {
            return Err(format!("{} is not a folder", dir.display()));
        }
        if free_space(dir)? < size {
            return Err(format!("not enough space in {} for {name}", dir.display()));
        }
        daemon
            .streams
            .reserve(
                Kind::Put {
                    path: dest,
                    size,
                    mode: mode & 0o777,
                    replace,
                },
                client,
                principal,
            )
            .map(|(ticket, expires_ms)| (ticket, expires_ms, shown))
    }

    /// [`thurm_proto::Request::CopyFrom`]: as a download, of a path that is the daemon's
    /// user's own rather than a pane's, and of a file no larger than a copy the other way takes.
    pub fn copy_from_begin(
        &self,
        daemon: &Daemon,
        client: u64,
        principal: Principal,
        path: &str,
        home: Option<&str>,
    ) -> Result<DownloadInfo, String> {
        self.download_begin(
            daemon,
            client,
            principal,
            NO_PANE,
            path,
            home,
            home,
            None,
            Some(MAX_FILE),
        )
    }

    /// Writes the stream's file beside `path`, then moves it there.
    fn serve_put<R: Read>(
        &self,
        path: &Path,
        size: u64,
        mode: u32,
        replace: bool,
        mut reader: R,
        mut writer: DaemonStream,
    ) {
        // A part of this copy's own making: a name that is taken (a part left by a daemon
        // that had this one's process id, a file put there by someone) is another's, neither
        // written into nor removed.
        let (part, mut file) = match create_part(path) {
            Ok(made) => made,
            Err(e) => return close(&mut writer, StreamClose::Internal(e)),
        };
        // A sender that stops mid-file is not waited on for ever.
        let _ = writer.set_read_timeout(Some(self.idle));
        let placed = receive_into(&mut reader, &mut file, &part, size, |_| true).and_then(|()| {
            let unwritable = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
            // Through the file that was written, not its name: in a folder others can change,
            // the name may lead elsewhere by now, and a file of the user's must not get these
            // bits in its place.
            file.set_permissions(std::fs::Permissions::from_mode(mode))
                .map_err(unwritable)?;
            if !names(&part, &file) {
                return Err(format!(
                    "{} was changed while the file was written; nothing was copied",
                    part.display()
                ));
            }
            if replace {
                // Only a regular file gives way, as when the copy was asked for: a folder or a
                // link put there since is kept.
                match std::fs::symlink_metadata(path) {
                    Ok(m) if !m.is_file() => {
                        return Err(format!(
                            "{} is not a regular file; it is not replaced",
                            path.display()
                        ));
                    }
                    _ => {}
                }
                std::fs::rename(&part, path)
                    .map_err(|e| format!("cannot write {}: {e}", path.display()))
            } else {
                // Into its place without replacing a file that came there meanwhile.
                std::fs::hard_link(&part, path).map_err(|e| match e.kind() {
                    std::io::ErrorKind::AlreadyExists => {
                        format!("{} {COPY_EXISTS}", path.display())
                    }
                    _ => format!("cannot write {}: {e}", path.display()),
                })
            }
        });
        let _ = writer.set_read_timeout(None);
        // Moved into place, the part's name is gone; linked there, or failed, it is not. Only
        // while the name is still this copy's file: what someone put in its place is theirs.
        if names(&part, &file) {
            let _ = std::fs::remove_file(&part);
        }
        match placed {
            Ok(()) => close(&mut writer, StreamClose::Ok),
            Err(e) => close(&mut writer, StreamClose::Internal(e)),
        }
    }

    /// The connection `client` is gone: its batches still on their way are dropped.
    pub fn client_gone(&self, client: u64) {
        let mut st = self.state.lock();
        let gone: Vec<u64> = st
            .batches
            .iter()
            .filter(|(_, b)| b.client == client && b.waiting())
            .map(|(serial, _)| *serial)
            .collect();
        for serial in gone {
            self.fail(
                &mut st,
                serial,
                "the app sending the files went away".into(),
            );
        }
    }

    /// Fails a claimed upload batch if its stream disconnected before entering [`serve`].
    pub(crate) fn fail_claimed(&self, kind: &crate::streams::Kind, why: &str) {
        if let crate::streams::Kind::Upload { batch, .. } = kind {
            let mut st = self.state.lock();
            self.fail(&mut st, *batch, why.to_owned());
        }
    }

    /// Ends batch `serial` with `why`, cleaning up unpublished staging entries; during
    /// [`BatchPhase::Preparing`], records `abort_reason` so the finalizer aborts before committing
    /// and defers cleanup until finalization exits; no-op once decided or in
    /// [`BatchPhase::Committing`].
    fn fail(&self, st: &mut State, serial: u64, why: String) {
        let Some(b) = st.batches.get_mut(&serial) else {
            return;
        };
        if !b.waiting() || b.phase == BatchPhase::Committing {
            return;
        }
        if b.phase == BatchPhase::Preparing {
            if b.abort_reason.is_none() {
                b.abort_reason = Some(why);
            }
            b.pulse.on_way.store(false, Ordering::Relaxed);
            b.pulse.touch(self.epoch);
            return;
        }
        st.kept_seen = None;
        let Some(b) = st.batches.get_mut(&serial) else {
            return;
        };
        log::info!("upload to pane {} failed: {why}", b.pane);
        b.outcome = Some(Err(why));
        b.pulse.on_way.store(false, Ordering::Relaxed);
        b.pulse.touch(self.epoch);
        // Streams still writing stop taking bytes now; the directory goes when the last lets go
        // (`writer_done`), its bytes counted until then.
        for (_, socket) in &b.writers {
            let _ = socket.shutdown(std::net::Shutdown::Read);
        }
        if b.writers.is_empty() {
            b.dest.cleanup();
            b.release_resources();
        }
        self.changed.notify_all();
    }

    /// Fails stalled batches and forgets decided ones nobody waits for any more.
    fn sweep(&self, st: &mut State) {
        let stalled: Vec<u64> = st
            .batches
            .iter()
            .filter(|(_, b)| {
                b.waiting()
                    && b.phase == BatchPhase::Receiving
                    && b.pulse.idle(self.epoch) > self.idle
            })
            .map(|(serial, _)| *serial)
            .collect();
        for serial in stalled {
            self.fail(st, serial, "the upload stalled".into());
        }
        // A file whose ticket ran out unused can never come (its stream never opened): its
        // batch goes now, not when it would stall.
        let lapsed = self.ticket_ttl + Duration::from_millis(200);
        let never: Vec<u64> = st
            .batches
            .iter()
            .filter(|(_, b)| b.waiting() && b.phase == BatchPhase::Receiving)
            .filter(|(_, b)| {
                b.files
                    .values()
                    .any(|f| f.state == SlotState::Reserved && f.reserved.elapsed() > lapsed)
            })
            .map(|(serial, _)| *serial)
            .collect();
        for serial in never {
            self.fail(st, serial, "a file of the upload never came".into());
        }
        st.batches
            .retain(|_, b| b.busy() || b.pulse.idle(self.epoch) <= self.idle);
    }

    /// Gives a file the name `taken` was refused for (the disk holds a file it takes for the
    /// same, by case or Unicode form): the next free one in its batch. Its new path, or `None`
    /// once the batch is gone.
    fn rename_slot(&self, serial: u64, index: u32, taken: &Path) -> Option<PathBuf> {
        let mut st = self.state.lock();
        let b = st.batches.get_mut(&serial)?;
        let dir = b.dest.drops_dir()?.to_path_buf();
        let name = taken.file_name()?.to_string_lossy().into_owned();
        let renamed = unique_name(&mut b.names, &name);
        let path = dir.join(renamed);
        if let SlotTarget::Drops { path: slot_path } = &mut b.files.get_mut(&index)?.target {
            *slot_path = path.clone();
            Some(path)
        } else {
            None
        }
    }

    /// The writer of file `index` of batch `serial` let go: a failed batch's file stops
    /// counting, its unpublished staging directory goes with the last writer, and once finalized
    /// with no remaining writers its descriptors are released immediately.
    fn writer_done(&self, serial: u64, index: u32) {
        let mut st = self.state.lock();
        let Some(b) = st.batches.get_mut(&serial) else {
            return;
        };
        b.writers.retain(|(i, _)| *i != index);
        // A batch whose last writer left is no longer in use: a walk of the kept drops that
        // left it out is stale.
        st.kept_seen = None;
        let Some(b) = st.batches.get_mut(&serial) else {
            return;
        };
        let failed = matches!(b.outcome, Some(Err(_)));
        if failed {
            if let Some(f) = b.files.get_mut(&index) {
                f.state = SlotState::Gone;
            }
            if b.writers.is_empty() && b.phase == BatchPhase::Receiving {
                b.dest.cleanup();
                b.release_resources();
            }
        } else if b.outcome.is_some() && b.writers.is_empty() && b.phase == BatchPhase::Receiving {
            b.release_resources();
        }
        if failed {
            st.kept_seen = None;
        }
    }

    /// A new directory for a batch to `pane`.
    fn new_batch_dir(&self, pane: PaneId) -> Result<PathBuf, String> {
        self.new_batch_dir_with(pane, |parts| {
            std::fs::DirBuilder::new().mode(0o700).create(parts)
        })
    }

    /// [`Transfers::new_batch_dir`], making the parts directory with `make_parts` (tests).
    fn new_batch_dir_with(
        &self,
        pane: PaneId,
        make_parts: impl Fn(&Path) -> std::io::Result<()>,
    ) -> Result<PathBuf, String> {
        let pane_dir = self.root.join(pane.to_string());
        make_private_dir(&pane_dir)?;
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default();
        for n in 0..1000u32 {
            let dir = pane_dir.join(format!("{stamp}-{n}"));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {
                    // A batch directory without its parts is no batch: it goes, not kept to
                    // count against the drops that are.
                    if let Err(e) = make_parts(&dir.join(PARTS)) {
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err(format!("cannot create {}: {e}", dir.display()));
                    }
                    return Ok(dir);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("cannot create {}: {e}", dir.display())),
            }
        }
        Err("no free directory name for the upload".into())
    }

    /// The kept batches on disk, oldest first, with their sizes; those past their time
    /// (`keep`) are deleted on the way. Batches in use are left out.
    fn kept(&self, st: &mut State) -> Vec<Kept> {
        if let Some((at, kept)) = &st.kept_seen
            && at.elapsed() < KEPT_FRESH
        {
            return kept.clone();
        }
        let kept = self.walk_kept(st);
        st.kept_seen = Some((Instant::now(), kept.clone()));
        kept
    }

    /// [`Transfers::kept`], walking the disk.
    fn walk_kept(&self, st: &State) -> Vec<Kept> {
        let busy: HashSet<&Path> = st
            .batches
            .values()
            .filter(|b| b.busy())
            .filter_map(|b| b.dest.drops_dir())
            .collect();
        let mut kept = Vec::new();
        if let Ok(panes) = std::fs::read_dir(&self.root) {
            // Only the tree's own directories: a link put in a pane's or a batch's place is not
            // followed, so nothing outside it is walked or deleted.
            let is_dir = |e: &std::fs::DirEntry| e.file_type().is_ok_and(|t| t.is_dir());
            for pane in panes.flatten().filter(is_dir) {
                let Ok(batches) = std::fs::read_dir(pane.path()) else {
                    continue;
                };
                for batch in batches.flatten().filter(is_dir) {
                    let dir = batch.path();
                    if busy.contains(dir.as_path()) {
                        continue;
                    }
                    // One pass over it: what it takes, in bytes and files, and when it was last
                    // written; aged from when it was complete, if it was.
                    let seen = survey(&dir);
                    let since = done_at(&dir).unwrap_or(seen.latest);
                    let old = since.elapsed().is_ok_and(|age| age > self.keep);
                    if !(old && remove_batch(&dir)) {
                        kept.push(Kept {
                            since,
                            size: seen.size,
                            reclaimable: seen.reclaimable,
                            files: seen.files + 1,
                            dir,
                        });
                    }
                }
                // Gone once empty (a closed pane's).
                let _ = std::fs::remove_dir(pane.path());
            }
        }
        kept.sort_by_key(|k| k.since);
        kept
    }

    /// Deletes the oldest kept batches until `incoming` more bytes stay within the kept limit
    /// and at least `free` bytes and `files` files were freed. A batch that could not be deleted
    /// still counts. Whether all hold now.
    /// `busy` drops on their way (on disk, not among `kept`) count toward the drops kept.
    /// Returns whether all hold now, and whether any was deleted.
    fn make_room(
        &self,
        kept: Vec<Kept>,
        busy: usize,
        incoming: u64,
        free: u64,
        files: u64,
    ) -> (bool, bool) {
        let checked = kept
            .into_iter()
            .map(|k| {
                let can_delete = deletable(&k.dir);
                (k, can_delete)
            })
            .collect();
        self.make_room_checked(checked, busy, incoming, free, files)
    }

    fn make_room_checked(
        &self,
        kept: Vec<(Kept, bool)>,
        busy: usize,
        incoming: u64,
        free: u64,
        files: u64,
    ) -> (bool, bool) {
        let mut total: u64 = kept.iter().map(|(k, _)| k.size).sum();
        let (mut freed, mut freed_files) = (0u64, 0u64);
        let mut count = kept.len();
        let fits = |total: u64, freed: u64, freed_files: u64, count: usize| {
            total.saturating_add(incoming) <= self.max_kept
                && freed >= free
                && freed_files >= files
                && count + busy <= self.max_drops
        };
        // Planned first, oldest first, from the drops that can be deleted: if they are not
        // enough, nothing is deleted for a file that is refused all the same.
        let mut doomed = Vec::new();
        for (k, can_delete) in kept {
            if fits(total, freed, freed_files, count) {
                break;
            }
            if can_delete {
                total = total.saturating_sub(k.size);
                freed += k.reclaimable;
                freed_files += k.files;
                count -= 1;
                doomed.push(k);
            }
        }
        if !fits(total, freed, freed_files, count) {
            return (false, false);
        }
        let mut deleted = false;
        let mut ok = true;
        for k in doomed {
            if remove_batch(&k.dir) {
                deleted = true;
            } else {
                // Deletable as far as could be told, and still not deleted: it counts.
                ok = false;
            }
        }
        (ok, deleted)
    }

    /// File `index` of batch `serial` arrived whole at its place. When it is the last, runs
    /// cancellable private preparation, checks for cancellation before committing, and then
    /// publishes and types the batch's paths into its pane.
    fn landed(&self, daemon: &Daemon, serial: u64, index: u32) {
        {
            let mut st = self.state.lock();
            let Some(b) = st.batches.get_mut(&serial) else {
                return;
            };
            if let Some(f) = b.files.get_mut(&index) {
                f.state = SlotState::Landed;
            }
            b.pulse.touch(self.epoch);
        }
        if !self.paste_delay.is_zero() {
            std::thread::sleep(self.paste_delay);
        }
        // Phase 1: enter `Preparing` under the lock `fail` takes. Cancellations or disconnects
        // arriving during `Preparing` record `abort_reason` and defer cleanup until this
        // finalizer leaves `Preparing`, ensuring cancellation is honored before publishing any
        // root and cleanup never races with staging operations.
        let mut st = self.state.lock();
        let Some(b) = st.batches.get_mut(&serial) else {
            return;
        };
        let all = b.files.len() == b.count as usize
            && b.files.values().all(|f| f.state == SlotState::Landed);
        if !all || !b.waiting() || b.phase != BatchPhase::Receiving {
            return;
        }
        b.phase = BatchPhase::Preparing;
        let publish_plan = match &b.dest {
            BatchDest::Drops { .. } => PublishPlan::Drops(
                b.files
                    .values()
                    .filter_map(|f| match &f.target {
                        SlotTarget::Drops { path } => Some(path.display().to_string()),
                        _ => None,
                    })
                    .collect(),
            ),
            BatchDest::PaneCwd {
                dir,
                dir_fd,
                cwd_dev,
                cwd_ino,
                stage_name,
                stage_fd,
                stage_dev,
                stage_ino,
                roots,
                ..
            } => PublishPlan::PaneCwd(CwdPublishPlan {
                initial_dir: dir.clone(),
                cwd_fd: dir_fd.clone(),
                cwd_dev: *cwd_dev,
                cwd_ino: *cwd_ino,
                stage_name: stage_name.clone(),
                stage_fd: stage_fd.clone(),
                stage_dev: *stage_dev,
                stage_ino: *stage_ino,
                roots: roots.values().cloned().collect(),
            }),
            BatchDest::Released => return,
        };
        let (client, pane, pulse) = (b.client, b.pane, b.pulse.clone());
        drop(st);

        let shell = daemon.pane_shell(pane);
        match publish_plan {
            PublishPlan::PaneCwd(plan) => {
                if let Err(e) =
                    prepare_cwd_batch(&plan, shell.as_deref(), &pulse, self.finalize_delay)
                {
                    let mut st = self.state.lock();
                    if let Some(b) = st.batches.get_mut(&serial) {
                        let reason = b.abort_reason.take().unwrap_or(e);
                        b.phase = BatchPhase::Receiving;
                        self.fail(&mut st, serial, reason);
                    }
                    return;
                }
                // Serialize final sender liveness + pane check, the commit gate, publication, and
                // paste under a single `client.exit` guard so `remove_client` cannot race between
                // preflight and commit. `self.state` is only held briefly at the commit gate.
                let outcome = daemon.commit_and_paste_for(client, pane, || {
                    {
                        let mut st = self.state.lock();
                        let Some(b) = st.batches.get_mut(&serial) else {
                            return crate::daemon::CommitAction::Aborted;
                        };
                        if let Some(reason) = b.abort_reason.take() {
                            b.phase = BatchPhase::Receiving;
                            self.fail(&mut st, serial, reason);
                            return crate::daemon::CommitAction::Aborted;
                        }
                        b.phase = BatchPhase::Committing;
                    }
                    let CommitOutcome {
                        result: prepared_paths,
                        published_names,
                    } = commit_cwd_batch(&plan);
                    match prepared_paths {
                        Ok(paths) => match quote_paths_for_shell(&paths, shell.as_deref()) {
                            Ok(quoted) => {
                                let text = quoted.join(" ") + " ";
                                crate::daemon::CommitAction::Paste {
                                    value: paths,
                                    published: published_names,
                                    text,
                                }
                            }
                            Err(error) => crate::daemon::CommitAction::Failed {
                                error,
                                published: published_names,
                            },
                        },
                        Err(error) => crate::daemon::CommitAction::Failed {
                            error,
                            published: published_names,
                        },
                    }
                });
                match outcome {
                    crate::daemon::CommitAndPasteOutcome::AbortedBeforeCommit => {}
                    crate::daemon::CommitAndPasteOutcome::PreflightFailed(e) => {
                        let mut st = self.state.lock();
                        if let Some(b) = st.batches.get_mut(&serial) {
                            let reason = b.abort_reason.take().unwrap_or(e);
                            b.phase = BatchPhase::Receiving;
                            self.fail(&mut st, serial, reason);
                        }
                    }
                    crate::daemon::CommitAndPasteOutcome::Pasted(paths) => {
                        let mut st = self.state.lock();
                        let mut uploaded = false;
                        if let Some(b) = st.batches.get_mut(&serial) {
                            b.phase = BatchPhase::Receiving;
                            b.pulse.touch(self.epoch);
                            b.outcome = Some(Ok(()));
                            b.release_resources();
                            self.changed.notify_all();
                            uploaded = true;
                        }
                        drop(st);
                        if uploaded {
                            daemon.files_uploaded(pane, paths);
                        }
                    }
                    crate::daemon::CommitAndPasteOutcome::FailedAfterCommit { error, published } => {
                        let mut st = self.state.lock();
                        if let Some(b) = st.batches.get_mut(&serial) {
                            b.phase = BatchPhase::Receiving;
                            b.pulse.touch(self.epoch);
                            let msg = format_partial_publish_error(error, &published);
                            self.fail(&mut st, serial, msg);
                        }
                    }
                }
            }
            PublishPlan::Drops(paths) => {
                let prep_res: Result<(), String> = if !pulse.on_way.load(Ordering::Relaxed) {
                    Err("the upload was cancelled".into())
                } else {
                    quote_paths_for_shell(&paths, shell.as_deref()).map(|_| ())
                };
                {
                    let mut st = self.state.lock();
                    let Some(b) = st.batches.get_mut(&serial) else {
                        return;
                    };
                    if let Some(reason) = b.abort_reason.take() {
                        b.phase = BatchPhase::Receiving;
                        self.fail(&mut st, serial, reason);
                        return;
                    }
                    if let Err(e) = prep_res {
                        b.phase = BatchPhase::Receiving;
                        self.fail(&mut st, serial, e);
                        return;
                    }
                    b.phase = BatchPhase::Committing;
                }
                let typed = match quote_paths_for_shell(&paths, shell.as_deref()) {
                    Ok(quoted) => {
                        let text = quoted.join(" ") + " ";
                        daemon.paste_for(client, pane, &text)
                    }
                    Err(e) => Err(e),
                };
                let mut st = self.state.lock();
                let mut uploaded = false;
                let mut clear_kept = false;
                if let Some(b) = st.batches.get_mut(&serial) {
                    b.phase = BatchPhase::Receiving;
                    b.pulse.touch(self.epoch);
                    match typed {
                        Ok(()) => {
                            if let BatchDest::Drops { dir } = &b.dest {
                                record_done(dir);
                                clear_kept = true;
                            }
                            b.outcome = Some(Ok(()));
                            b.release_resources();
                            self.changed.notify_all();
                            uploaded = true;
                        }
                        Err(e) => self.fail(&mut st, serial, e),
                    }
                }
                if clear_kept {
                    st.kept_seen = None;
                }
                drop(st);
                // Only once the paths were typed: a batch that failed, or whose sender left, is not.
                if uploaded {
                    daemon.files_uploaded(pane, paths);
                }
            }
        }
    }

    /// Waits until batch `serial` is decided.
    fn outcome(&self, serial: u64) -> Result<(), String> {
        let mut st = self.state.lock();
        loop {
            let Some(b) = st.batches.get(&serial) else {
                return Err("the upload was cancelled".into());
            };
            if let Some(outcome) = &b.outcome {
                return outcome.clone();
            }
            if b.phase == BatchPhase::Receiving && b.pulse.idle(self.epoch) > self.idle {
                self.fail(&mut st, serial, "the upload stalled".into());
                continue;
            }
            self.changed.wait_for(&mut st, Duration::from_millis(500));
        }
    }

    fn serve_upload<R: Read + Send>(
        &self,
        daemon: &Daemon,
        serial: u64,
        index: u32,
        mut reader: R,
        mut writer: DaemonStream,
        open: OpenStream,
    ) {
        let slot = {
            let mut st = self.state.lock();
            match st.batches.get_mut(&serial) {
                None => Err("the upload was cancelled".to_owned()),
                Some(b) => match (&b.outcome, b.files.get_mut(&index)) {
                    (Some(Err(e)), _) => Err(e.clone()),
                    (None, Some(f)) if f.state == SlotState::Reserved => match writer.try_clone() {
                        Ok(socket) => {
                            f.state = SlotState::Writing;
                            b.pulse.touch(self.epoch);
                            b.writers.push((index, socket));
                            Ok((
                                f.target.clone(),
                                f.size,
                                f.written.clone(),
                                f.pending_file_inode.clone(),
                                b.pulse.clone(),
                            ))
                        }
                        Err(e) => Err(format!("cannot take the file: {e}")),
                    },
                    _ => Err("that file is not expected".to_owned()),
                },
            }
        };
        let (target, size, slot_written, pending_file_inode, pulse) = match slot {
            Ok(slot) => slot,
            Err(e) => return close(&mut writer, StreamClose::Refused(e)),
        };
        // A sender that stops mid-file is not waited on past the batch's idle time.
        let _ = writer.set_read_timeout(Some(self.idle));
        let alive_bytes = |written: u64| {
            slot_written.store(written, Ordering::Relaxed);
            pulse.touch(self.epoch);
            pulse.on_way.load(Ordering::Relaxed)
        };
        let alive = || {
            pulse.touch(self.epoch);
            pulse.on_way.load(Ordering::Relaxed)
        };
        let received = match target {
            SlotTarget::Drops { path } => {
                let part = path
                    .parent()
                    .unwrap_or(Path::new("/"))
                    .join(PARTS)
                    .join(index.to_string());
                let res = receive(&mut reader, &part, size, &pending_file_inode, alive_bytes)
                    .and_then(|()| {
                        // Into its place without replacing anything there: a name the disk takes for
                        // one already kept (case, Unicode form) is numbered on, as names that match are.
                        let mut path = path.clone();
                        for _ in 0..100 {
                            match std::fs::hard_link(&part, &path) {
                                Ok(()) => {
                                    let _ = std::fs::remove_file(&part);
                                    return Ok(());
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                                    path = self
                                        .rename_slot(serial, index, &path)
                                        .ok_or("the upload was cancelled")?;
                                }
                                Err(e) => {
                                    return Err(format!("cannot keep {}: {e}", path.display()));
                                }
                            }
                        }
                        Err(format!("no free name for {}", path.display()))
                    });
                if res.is_err() {
                    let _ = std::fs::remove_file(&part);
                }
                res
            }
            SlotTarget::CwdTopFile {
                mode,
                stage_fd,
                file_stage,
            } => receive_to_cwd_staged_file(
                &mut reader,
                stage_fd.as_raw_fd(),
                &file_stage,
                size,
                mode,
                &slot_written,
                &pending_file_inode,
                &pulse,
                self.epoch,
            ),
            SlotTarget::CwdNestedFile {
                sub_path,
                mode,
                stage_fd,
                uncreated_dirs,
                root_stage,
            } => receive_to_cwd_nested(
                &mut reader,
                stage_fd.as_raw_fd(),
                &root_stage,
                &uncreated_dirs,
                &sub_path,
                size,
                mode,
                &slot_written,
                &pending_file_inode,
                &pulse,
                self.epoch,
            ),
            SlotTarget::CwdDir {
                sub_path,
                mode,
                stage_fd,
                uncreated_dirs,
                root_stage,
            } => receive_empty(&mut reader, alive).and_then(|()| {
                if !pulse.on_way.load(Ordering::Relaxed) {
                    return Err("the upload was cancelled".into());
                }
                if !sub_path.is_empty() {
                    let _ = ensure_subdir_chain_tracked(
                        stage_fd.as_raw_fd(),
                        &root_stage,
                        &uncreated_dirs,
                        &sub_path,
                        &pulse,
                    )?;
                }
                // Record the requested mode regardless of stream arrival order; modes are applied
                // bottom-up once all descendants are staged and before publishing the tree.
                root_stage.lock().dir_modes.insert(sub_path, mode);
                Ok(())
            }),
        };
        let _ = writer.set_read_timeout(None);
        // Waiting for the rest of the batch holds no stream slot: a batch may be as large as
        // the daemon's limit on open streams.
        drop(open);
        // From here on the sender may still give up: an abort on this stream ends the batch,
        // the last file's too while its paths wait to be typed (`landed` decides under the lock
        // `fail` takes). A connection that merely closes does not (the sender only waits on its
        // last file's stream).
        std::thread::scope(|scope| {
            let watching = std::thread::Builder::new()
                .name("upload-abort".into())
                .spawn_scoped(scope, || {
                    // An abort, not a close a sender may send once all is said: only that ends
                    // the batch.
                    if let Ok(Some(StreamFrame::Close(why))) = stream::read_frame(&mut reader)
                        && why != StreamClose::Ok
                    {
                        let mut st = self.state.lock();
                        self.fail(&mut st, serial, "the upload was cancelled".into());
                    }
                });
            // Without a way to hear a cancel, the batch is not kept waiting on one.
            if let Err(e) = watching {
                let mut st = self.state.lock();
                self.fail(&mut st, serial, format!("cannot watch the upload: {e}"));
            }
            match received {
                Ok(()) => self.landed(daemon, serial, index),
                Err(e) => {
                    let mut st = self.state.lock();
                    self.fail(&mut st, serial, e);
                }
            }
            self.writer_done(serial, index);
            match self.outcome(serial) {
                Ok(()) => close(&mut writer, StreamClose::Ok),
                Err(e) => close(&mut writer, StreamClose::Internal(e)),
            }
        });
    }

    fn serve_download<R: Read>(
        &self,
        pane: PaneId,
        path: &Path,
        size: u64,
        stamp: u64,
        mut reader: R,
        mut writer: DaemonStream,
    ) {
        {
            let mut st = self.state.lock();
            let n = st.downloads.entry(pane).or_default();
            if *n >= MAX_DOWNLOADS_PER_PANE {
                drop(st);
                return close(
                    &mut writer,
                    StreamClose::Refused(format!(
                        "too many downloads from this pane at once (at most {MAX_DOWNLOADS_PER_PANE})"
                    )),
                );
            }
            *n += 1;
        }
        // The slot is the stream's until it ends, its caller's answer awaited included.
        struct Slot<'a>(&'a Transfers, PaneId);
        impl Drop for Slot<'_> {
            fn drop(&mut self) {
                let mut st = self.0.state.lock();
                if let Some(n) = st.downloads.get_mut(&self.1) {
                    *n -= 1;
                    if *n == 0 {
                        st.downloads.remove(&self.1);
                    }
                }
            }
        }
        let _slot = Slot(self, pane);
        let sent = send_file(&mut writer, path, size, stamp);
        if let Err(e) = sent {
            return close(&mut writer, StreamClose::Internal(e));
        }
        // The caller says it has it all, or gives up; one that says nothing is not waited on
        // for ever, holding the pane's download slot, nor one that keeps sending something
        // else, a frame at a time or a byte at a time: the wait has one deadline, not one per
        // frame or per read.
        let ended = {
            let mut until = Until {
                inner: &mut reader,
                socket: &writer,
                deadline: Instant::now() + self.ack,
            };
            loop {
                match stream::read_frame(&mut until) {
                    Ok(Some(StreamFrame::Data(_))) => {}
                    other => break matches!(other, Ok(Some(StreamFrame::End))),
                }
            }
        };
        if ended {
            close(&mut writer, StreamClose::Ok);
        } else {
            let _ = writer.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Reads from `inner` only until `deadline`, however the bytes trickle in: each read waits on
/// `socket` (the one `inner` reads) for no more than what is left.
struct Until<'a, R> {
    inner: R,
    socket: &'a DaemonStream,
    deadline: Instant,
}

impl<R: Read> Read for Until<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.socket.set_read_timeout(Some(left))?;
        self.inner.read(buf)
    }
}

/// Lets the daemon hold as many descriptors as its uploads may need: each file of a batch keeps
/// its stream until the batch is complete, and up to [`MAX_WAITING_FILES`] may wait, beyond the
/// 256 a process often starts with. The soft limit is raised as far as the hard one allows (at
/// most 10 240, what macOS takes).
pub fn raise_fd_limit() {
    let mut rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } != 0 {
        return;
    }
    let wanted = rl.rlim_max.min(10_240);
    if rl.rlim_cur >= wanted {
        return;
    }
    rl.rlim_cur = wanted;
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &rl) } != 0 {
        log::warn!(
            "cannot raise the open-file limit: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// Prunes kept uploads now, and then every [`PRUNE_EVERY`] (`THURM_TRANSFER_PRUNE_MS` in
/// tests) for as long as the daemon runs.
pub fn start_pruning(daemon: &Arc<Daemon>) {
    let every = env_ms("THURM_TRANSFER_PRUNE_MS", PRUNE_EVERY);
    let weak = Arc::downgrade(daemon);
    let started = std::thread::Builder::new()
        .name("transfer-prune".into())
        .spawn(move || {
            while let Some(daemon) = weak.upgrade() {
                daemon.transfers.prune();
                drop(daemon);
                std::thread::sleep(every);
            }
        });
    if let Err(e) = started {
        log::warn!("kept uploads are pruned only when files are sent: {e}");
    }
}

/// Carries an opened upload or download stream (see [`crate::streams::serve`] for TCP).
pub(crate) fn serve<R: Read + Send>(
    daemon: &Arc<Daemon>,
    kind: Kind,
    reader: R,
    mut writer: DaemonStream,
    open: OpenStream,
) {
    let t = &daemon.transfers;
    match kind {
        Kind::Upload { batch, index } => t.serve_upload(daemon, batch, index, reader, writer, open),
        Kind::Download {
            pane,
            path,
            size,
            stamp,
        } => t.serve_download(pane, &path, size, stamp, reader, writer),
        Kind::Put {
            path,
            size,
            mode,
            replace,
        } => t.serve_put(&path, size, mode, replace, reader, writer),
        Kind::Tcp { .. } | Kind::TcpAt { .. } => close(
            &mut writer,
            StreamClose::Internal("not a file stream".into()),
        ),
    }
}

fn close(writer: &mut DaemonStream, why: StreamClose) {
    let _ = stream::write_frame(writer, &StreamFrame::Close(why));
    let _ = writer.shutdown(std::net::Shutdown::Both);
}

/// Writes the stream's data to `part` (a new private file) until `End`: exactly `size` bytes.
fn receive<R: Read>(
    reader: &mut R,
    part: &Path,
    size: u64,
    pending_file_inode: &AtomicBool,
    progress: impl FnMut(u64) -> bool,
) -> Result<(), String> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(part)
        .map_err(|e| format!("cannot write {}: {e}", part.display()))?;
    pending_file_inode.store(false, Ordering::Relaxed);
    receive_into(reader, &mut file, part, size, progress)
}

/// A new private file beside `dest` for a copy to write until whole, under a name no file has:
/// one that is taken is left as it is and the next tried.
fn create_part(dest: &Path) -> Result<(PathBuf, File), String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..1000 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let part = dest.with_file_name(format!(".thurm-{}-{n}.part", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&part)
        {
            Ok(file) => return Ok((part, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot write {}: {e}", part.display())),
        }
    }
    Err(format!("no free name beside {}", dest.display()))
}

/// Whether `path` is still the name of `file` (not a link, nor another file, put in its place).
fn names(path: &Path, file: &File) -> bool {
    match (std::fs::symlink_metadata(path), file.metadata()) {
        (Ok(at), Ok(ours)) => at.is_file() && (at.dev(), at.ino()) == (ours.dev(), ours.ino()),
        _ => false,
    }
}

fn write_part_error(part: &Path, e: std::io::Error) -> String {
    if matches!(e.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EDQUOT)) {
        format!("not enough free space on this host: {e}")
    } else {
        format!("cannot write {}: {e}", part.display())
    }
}

/// Writes the stream's data to `file` (`part` in errors) until `End`: exactly `size` bytes.
fn receive_into<R: Read>(
    reader: &mut R,
    file: &mut File,
    part: &Path,
    size: u64,
    mut progress: impl FnMut(u64) -> bool,
) -> Result<(), String> {
    let mut written = 0u64;
    loop {
        match stream::read_frame(reader) {
            Ok(Some(StreamFrame::Data(data))) => {
                written += data.len() as u64;
                if written > size {
                    return Err(format!("more than the {size} bytes announced arrived"));
                }
                file.write_all(&data)
                    .map_err(|e| write_part_error(part, e))?;
                if !progress(written) {
                    return Err("the upload was cancelled".into());
                }
            }
            Ok(Some(StreamFrame::End)) => {
                if written != size {
                    return Err(format!("{written} of the {size} bytes announced arrived"));
                }
                return file.sync_all().map_err(|e| write_part_error(part, e));
            }
            Ok(Some(StreamFrame::Close(_))) => return Err("the upload was cancelled".into()),
            Ok(None) | Err(_) => return Err("the connection was lost".into()),
        }
    }
}

/// Sends the `size` bytes of `path`, then `End`: only while it is the file stamped `expected`
/// when asked for, before and after it is read, so new bytes never go out under the old
/// version.
fn send_file(
    writer: &mut DaemonStream,
    path: &Path,
    size: u64,
    expected: u64,
) -> Result<(), String> {
    let file =
        open_nonblocking(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || stamp(&meta) != expected {
        return Err(format!("{} changed since it was asked for", path.display()));
    }
    let mut file = file.take(size);
    let mut buf = vec![0u8; MAX_DATA];
    let mut sent = 0u64;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        stream::write_data(writer, &buf[..n]).map_err(|e| e.to_string())?;
        sent += n as u64;
    }
    if sent != size {
        return Err(format!(
            "{} got shorter while it was sent ({sent} of {size} bytes)",
            path.display()
        ));
    }
    let after = file.get_ref().metadata().map_err(|e| e.to_string())?;
    if stamp(&after) != expected {
        return Err(format!("{} changed while it was sent", path.display()));
    }
    stream::write_frame(writer, &StreamFrame::End).map_err(|e| e.to_string())
}

/// Opens `path` to read without blocking on a FIFO or device put in its place.
fn open_nonblocking(path: &Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// `path` as the pane sees it: `~` is `home`, a relative path is under `cwd`.
fn resolve(path: &str, cwd: Option<&str>, home: Option<&str>) -> Result<PathBuf, String> {
    if path.is_empty() || path.contains('\0') {
        return Err("no file named".into());
    }
    let home = || {
        home.filter(|h| h.starts_with('/'))
            .ok_or("the home directory is not known")
    };
    if path == "~" {
        return Ok(PathBuf::from(home()?));
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return Ok(Path::new(home()?).join(rest));
    }
    if path.starts_with('~') {
        return Err(format!("{path}: only your own home directory (~) is known"));
    }
    if path.starts_with('/') {
        return Ok(PathBuf::from(path));
    }
    let cwd = cwd
        .filter(|c| c.starts_with('/'))
        .ok_or("the pane's working directory is not known; use an absolute path")?;
    Ok(Path::new(cwd).join(path))
}

/// How the error for a copy onto a file that is there ends, when it may not replace it.
const COPY_EXISTS: &str = "is there already";

/// Where [`thurm_proto::Request::CopyTo`] writes: `path` with `~` and relative paths under
/// `home`, and inside it under `name` when it is a folder (which a `path` ending in `/` must be).
fn copy_dest(path: &str, name: &str, home: Option<&str>) -> Result<PathBuf, String> {
    let at = resolve(path, home, home).map_err(|e| {
        if path.starts_with('/') || path.starts_with('~') {
            e
        } else {
            "the home directory is not known; use an absolute path".into()
        }
    })?;
    if at.is_dir() {
        return Ok(at.join(clean_name(name)));
    }
    if path.ends_with('/') {
        return Err(format!("{path} is not a folder"));
    }
    Ok(at)
}

fn modified_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

/// The file's device, inode, size, modification and change times, hashed. A write changes the
/// change time even when the modification time is set back afterwards.
pub(crate) fn stamp(meta: &std::fs::Metadata) -> u64 {
    // FNV-1a: stable across builds, unlike the standard library's hasher.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for word in [
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime() as u64,
        meta.mtime_nsec() as u64,
        meta.ctime() as u64,
        meta.ctime_nsec() as u64,
    ] {
        for b in word.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// [`stamp`] as a version; `None` when the file was modified or changed in the last second
/// (another write may follow within the clock's resolution).
fn version(meta: &std::fs::Metadata) -> Option<String> {
    let changed = SystemTime::UNIX_EPOCH
        + Duration::new(
            meta.ctime().max(0) as u64,
            meta.ctime_nsec().clamp(0, 999_999_999) as u32,
        );
    let recent = [meta.modified().ok(), Some(changed)].into_iter().any(|t| {
        t.and_then(|t| t.elapsed().ok())
            .is_none_or(|age| age < Duration::from_secs(1))
    });
    if recent {
        return None;
    }
    Some(format!("{:016x}", stamp(meta)))
}

/// The name a file gets for `thurm cp`: its last path component without control characters,
/// at most [`NAME_MAX`] bytes; `file` when nothing is left. Preserves non-control Unicode scalars
/// (such as ZWJ) since copy destinations are never pasted into a PTY.
pub fn clean_name(name: &str) -> String {
    clean_name_with(name, false)
}

/// The name a file gets for Private Drops (whose path is pasted into a PTY): strips both control
/// characters and unsafe invisible/format shell scalars before applying basename cleanup.
pub fn clean_drop_name(name: &str) -> String {
    clean_name_with(name, true)
}

fn clean_name_with(name: &str, strip_unsafe_shell: bool) -> String {
    let last = name.rsplit('/').next().unwrap_or_default();
    let cleaned: String = last
        .chars()
        .filter(|c| !c.is_control() && (!strip_unsafe_shell || !crate::shell::is_unsafe_shell_scalar(*c)))
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return "file".into();
    }
    let (stem, ext) = split_ext(cleaned);
    fit(stem, ext, "")
}

/// `name`, or with `-2`, `-3`… before its extension when taken; recorded in `taken`.
///
/// Names are told apart without regard to case (`taken` holds them lowercased): a host's disk
/// may not tell `Photo.jpg` from `photo.jpg`, nor `.Done` from the batch's `.done`.
fn unique_name(taken: &mut HashSet<String>, name: &str) -> String {
    let (stem, ext) = split_ext(name);
    let mut candidate = name.to_owned();
    let mut n = 1u32;
    while taken.contains(&candidate.to_lowercase()) {
        n += 1;
        candidate = fit(stem, ext, &format!("-{n}"));
    }
    taken.insert(candidate.to_lowercase());
    candidate
}

/// `name` split before its extension (`.png`); a leading dot is part of the stem.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 16 => name.split_at(i),
        _ => (name, ""),
    }
}

/// `stem` + `suffix` + `ext` in at most [`NAME_MAX`] bytes, shortening the stem.
fn fit(stem: &str, ext: &str, suffix: &str) -> String {
    let room = NAME_MAX.saturating_sub(ext.len() + suffix.len());
    let mut end = stem.len().min(room);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}{ext}", &stem[..end])
}

/// Records that the batch in `dir` is complete now ([`DONE`]), for as long as it is kept.
fn record_done(dir: &Path) {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dir.join(DONE))
        .and_then(|mut f| {
            f.write_all(now.to_string().as_bytes())?;
            f.sync_all()
        });
    if let Err(e) = written {
        log::warn!("{}: cannot record when it was complete: {e}", dir.display());
    }
}

/// When the batch in `dir` was complete ([`DONE`]); `None` for one that never was (a daemon
/// stopped while it came) or whose record cannot be read: it is aged from its last write.
fn done_at(dir: &Path) -> Option<SystemTime> {
    std::fs::read_to_string(dir.join(DONE))
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok())
        .map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms))
}

/// What a directory holds, found in one pass: what it takes on disk (as [`dir_size`] counts),
/// what deleting it would actually reclaim on disk, the files and directories in it, and when
/// it or anything in it was last written.
struct Survey {
    size: u64,
    reclaimable: u64,
    files: u64,
    latest: SystemTime,
}

fn survey(dir: &Path) -> Survey {
    let test_free = block() < 512 || std::env::var_os("THURM_TRANSFER_FREE_BYTES").is_some();
    let dir_meta = std::fs::metadata(dir);
    let dir_reclaimable = if test_free {
        block()
    } else {
        dir_meta
            .as_ref()
            .map_or(0, |m| m.blocks().saturating_mul(512))
    };
    let mut seen = Survey {
        size: block(),
        reclaimable: dir_reclaimable,
        files: 0,
        latest: dir_meta
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH),
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return seen;
    };
    for e in entries.flatten() {
        let Ok(m) = e.metadata() else {
            continue;
        };
        seen.files += 1;
        if m.is_dir() {
            let inner = survey(&e.path());
            seen.size += inner.size;
            seen.reclaimable += inner.reclaimable;
            seen.files += inner.files;
            seen.latest = seen.latest.max(inner.latest);
        } else {
            let sz = file_charge(&e.file_name(), &m);
            seen.size += sz;
            seen.reclaimable += if test_free {
                sz
            } else {
                m.blocks().saturating_mul(512)
            };
            seen.latest = seen
                .latest
                .max(m.modified().unwrap_or(SystemTime::UNIX_EPOCH));
        }
    }
    seen
}

/// What a file counts as taking on disk: whole blocks of its length, or what the disk
/// allocated if more; the completion record, a few bytes, a block.
fn file_charge(name: &std::ffi::OsStr, m: &std::fs::Metadata) -> u64 {
    if name == DONE {
        return block();
    }
    // What the disk allocated, when it is more (counted in bytes in tests).
    let allocated = if block() >= 512 {
        m.blocks().saturating_mul(512)
    } else {
        0
    };
    charge(m.len()).max(allocated)
}

/// Whether this process can delete the batch in `dir`: write and search on it, on every
/// directory in it, and on the directory holding it.
fn deletable(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let can = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            .is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) } == 0)
    };
    fn dirs_ok(dir: &Path, can: &dyn Fn(&Path) -> bool) -> bool {
        can(dir)
            && std::fs::read_dir(dir).is_ok_and(|entries| {
                entries
                    .flatten()
                    .all(|e| !e.file_type().is_ok_and(|t| t.is_dir()) || dirs_ok(&e.path(), can))
            })
    }
    dir.parent().is_some_and(can) && dirs_ok(dir, &can)
}

/// Deletes a kept batch; whether it is gone. What could not be deleted is logged and kept.
fn remove_batch(dir: &Path) -> bool {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => {
            log::warn!("cannot delete kept upload {}: {e}", dir.display());
            false
        }
    }
}

/// Makes `dir` (and what leads to it) private; `dir` itself must be a directory, not a link to
/// one: what goes in it stays in the tree.
fn make_private_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .and_then(|()| {
            if std::fs::symlink_metadata(dir)?.is_dir() {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            } else {
                Err(std::io::Error::other("not a directory"))
            }
        })
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let inside: u64 = entries
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some(if m.is_dir() {
                dir_size(&e.path())
            } else {
                file_charge(&e.file_name(), &m)
            })
        })
        .sum();
    inside.saturating_add(block())
}

/// What a file of `len` bytes is counted as taking: whole blocks, one at least.
fn charge(len: u64) -> u64 {
    len.div_ceil(block()).max(1).saturating_mul(block())
}

enum PublishPlan {
    Drops(Vec<String>),
    PaneCwd(CwdPublishPlan),
}

struct CwdPublishPlan {
    initial_dir: PathBuf,
    cwd_fd: Arc<OwnedFd>,
    cwd_dev: u64,
    cwd_ino: u64,
    stage_name: String,
    stage_fd: Arc<OwnedFd>,
    stage_dev: u64,
    stage_ino: u64,
    roots: Vec<CwdRoot>,
}

/// Remaining unwritten bytes and unallocated inodes across all active uploads (both `Drops` and
/// `PaneCwd`) targeting filesystem `fs_id`.
///
/// Uncreated nested directories (tracked once per `PaneCwd` batch) and pending file inodes remain
/// reserved across both `Reserved` and `Writing` slots until `mkdirat`/`openat` creates them on
/// disk.
fn pending_on_fs(batches: &HashMap<u64, Batch>, fs_id: u64) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut inodes = 0u64;
    for b in batches.values() {
        if b.fs_id != fs_id {
            continue;
        }
        // Keep directory reservations counted while the batch is busy (receiving, finalizing, or
        // still has active writers that may allocate directories even after cancellation).
        if b.busy()
            && let BatchDest::PaneCwd { uncreated_dirs, .. } = &b.dest
        {
            let dirs = uncreated_dirs.load(Ordering::Relaxed);
            bytes = bytes.saturating_add(dirs.saturating_mul(block()));
            inodes = inodes.saturating_add(dirs);
        }
        for f in b.files.values() {
            if !b.occupies(f) || f.state == SlotState::Landed {
                continue;
            }
            let file_inode_pending = f.pending_file_inode.load(Ordering::Relaxed);
            let slot_bytes = match f.state {
                SlotState::Writing => {
                    if f.is_dir {
                        0
                    } else if file_inode_pending {
                        charge(f.size)
                    } else {
                        let written = f.written.load(Ordering::Relaxed);
                        let rem = f.size.saturating_sub(written);
                        if rem == 0 { 0 } else { charge(rem) }
                    }
                }
                SlotState::Reserved => {
                    if f.is_dir {
                        0
                    } else {
                        charge(f.size)
                    }
                }
                SlotState::Gone | SlotState::Landed => 0,
            };
            bytes = bytes.saturating_add(slot_bytes);
            if file_inode_pending {
                inodes = inodes.saturating_add(1);
            }
        }
    }
    (bytes, inodes)
}

/// Extracts the available inode count from `statvfs`, returning `None` for filesystems without a
/// fixed inode pool (such as Linux Btrfs, which leaves `f_files`, `f_ffree`, and `f_favail` zero).
fn statvfs_free_files(s: &libc::statvfs) -> Option<u64> {
    #[allow(clippy::unnecessary_cast)]
    let total = s.f_files as u64;
    #[allow(clippy::unnecessary_cast)]
    let free = s.f_ffree as u64;
    #[allow(clippy::unnecessary_cast)]
    let avail = s.f_favail as u64;
    if total == 0 && free == 0 && avail == 0 {
        None
    } else {
        Some(avail)
    }
}

/// How many more files the disk holding `dir` can take (`None` when the filesystem reports no
/// fixed inode pool); `THURM_TRANSFER_FREE_FILES` in tests is always treated as a known count.
fn free_files(dir: &Path) -> Result<Option<u64>, String> {
    if let Some(free) = std::env::var("THURM_TRANSFER_FREE_FILES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Ok(Some(free.saturating_sub(count_entries(dir))));
    }
    statvfs(dir).map(|s| statvfs_free_files(&s))
}

fn fstatvfs_fd(fd: libc::c_int, display: &Path) -> Result<libc::statvfs, String> {
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatvfs(fd, &mut s) } != 0 {
        return Err(format!(
            "cannot tell the free space of {}: {}",
            display.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(s)
}

/// How many more files the disk holding anchored `fd` can take (`None` when the filesystem reports
/// no fixed inode pool); honors `THURM_TRANSFER_FREE_FILES` in tests as a known count.
fn free_files_fd(fd: libc::c_int, display: &Path) -> Result<Option<u64>, String> {
    if let Some(free) = std::env::var("THURM_TRANSFER_FREE_FILES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Ok(Some(free.saturating_sub(count_entries(display))));
    }
    fstatvfs_fd(fd, display).map(|s| statvfs_free_files(&s))
}

/// Bytes free for this user on the disk holding anchored `fd`; honors `THURM_TRANSFER_FREE_BYTES`
/// in tests and queries `fstatvfs` directly on `fd` in production.
fn free_space_fd(fd: libc::c_int, display: &Path) -> Result<u64, String> {
    if let Some(free) = std::env::var("THURM_TRANSFER_FREE_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Ok(free.saturating_sub(dir_size(display)));
    }
    let s = fstatvfs_fd(fd, display)?;
    #[allow(clippy::unnecessary_cast)]
    Ok((s.f_bavail as u64).saturating_mul(s.f_frsize as u64))
}

fn count_entries(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| {
            1 + if e.file_type().is_ok_and(|t| t.is_dir()) {
                count_entries(&e.path())
            } else {
                0
            }
        })
        .sum()
}

fn statvfs(dir: &Path) -> Result<libc::statvfs, String> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(format!(
            "cannot tell the free space of {}: {}",
            dir.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(s)
}

/// Bytes free for this user on the disk holding `dir`; `THURM_TRANSFER_FREE_BYTES` in tests.
fn free_space(dir: &Path) -> Result<u64, String> {
    // Tests: the disk's free bytes with no uploads kept; what is kept takes from it.
    if let Some(free) = std::env::var("THURM_TRANSFER_FREE_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Ok(free.saturating_sub(dir_size(dir)));
    }
    let s = statvfs(dir)?;
    #[allow(clippy::unnecessary_cast)]
    Ok((s.f_bavail as u64).saturating_mul(s.f_frsize as u64))
}

/// Opens `raw_cwd` as an anchored directory descriptor, optionally verifies it against an
/// authoritative `(dev, ino)` identity (e.g. from Linux `/proc/<pid>/cwd`), verifies it is
/// writable by this user, and returns its path, descriptor, and `(dev, ino)` identity.
fn open_writable_cwd(
    raw_cwd: &str,
    expected_id: Option<(u64, u64)>,
) -> Result<(PathBuf, OwnedFd, u64, u64), String> {
    let c_cwd = CString::new(raw_cwd.as_bytes())
        .map_err(|_| "working directory contains NUL byte".to_owned())?;
    let fd = unsafe {
        libc::open(
            c_cwd.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return Err(format!("cannot upload to {raw_cwd}: {e}"));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        let e = std::io::Error::last_os_error();
        return Err(format!("cannot inspect {raw_cwd}: {e}"));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(format!("{raw_cwd} is not a directory"));
    }
    #[allow(clippy::unnecessary_cast)]
    let (dev, ino) = (st.st_dev as u64, st.st_ino as u64);
    if let Some(expected) = expected_id
        && (dev, ino) != expected
    {
        return Err(
            "the pane's working directory is no longer reachable at its path; cannot upload files here"
                .into(),
        );
    }
    if unsafe { libc::faccessat(owned.as_raw_fd(), c".".as_ptr(), libc::W_OK | libc::X_OK, 0) } != 0
    {
        let e = std::io::Error::last_os_error();
        return Err(format!("cannot write to {raw_cwd}: {e}"));
    }
    Ok((PathBuf::from(raw_cwd), owned, dev, ino))
}

/// Collision-free candidate name for a file: `name`, `stem (2).ext`, `stem (3).ext`…
fn collision_free_file_name(name: &str, attempt: u32) -> String {
    if attempt == 0 {
        let (stem, ext) = split_ext(name);
        return fit(stem, ext, "");
    }
    let (stem, ext) = split_ext(name);
    fit(stem, ext, &format!(" ({})", attempt + 1))
}

/// Collision-free candidate name for a folder: `name`, `name (2)`, `name (3)`…
fn collision_free_dir_name(name: &str, attempt: u32) -> String {
    if attempt == 0 {
        return fit(name, "", "");
    }
    fit(name, "", &format!(" ({})", attempt + 1))
}

/// Creates a private `0o700` staging directory inside `cwd_fd` for assembling an upload batch
/// before atomic publication.
fn create_private_stage_dir_at(cwd_fd: libc::c_int) -> Result<(String, OwnedFd, u64, u64), String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let uid = unsafe { libc::geteuid() };
    for _ in 0..1000 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!(".thurm-upload-{}-{n}.stage", std::process::id());
        let c_name = CString::new(name.as_bytes()).map_err(|e| e.to_string())?;
        if unsafe { libc::mkdirat(cwd_fd, c_name.as_ptr(), 0o700) } == 0 {
            let fd = unsafe {
                libc::openat(
                    cwd_fd,
                    c_name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let e = std::io::Error::last_os_error();
                unsafe { libc::unlinkat(cwd_fd, c_name.as_ptr(), libc::AT_REMOVEDIR) };
                return Err(format!("cannot open upload staging directory: {e}"));
            }
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
                let e = std::io::Error::last_os_error();
                drop(owned);
                unsafe { libc::unlinkat(cwd_fd, c_name.as_ptr(), libc::AT_REMOVEDIR) };
                return Err(format!("cannot inspect upload staging directory: {e}"));
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_uid != uid {
                drop(owned);
                return Err("upload staging directory was replaced unexpectedly".into());
            }
            if unsafe { libc::fchmod(owned.as_raw_fd(), 0o700) } != 0 {
                let e = std::io::Error::last_os_error();
                drop(owned);
                unsafe { libc::unlinkat(cwd_fd, c_name.as_ptr(), libc::AT_REMOVEDIR) };
                return Err(format!(
                    "cannot set permissions on upload staging directory: {e}"
                ));
            }
            #[allow(clippy::unnecessary_cast)]
            return Ok((name, owned, st.st_dev as u64, st.st_ino as u64));
        }
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            continue;
        }
        if matches!(e.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EDQUOT)) {
            return Err(format!("not enough free space on this host: {e}"));
        }
        return Err(format!("cannot create upload staging directory: {e}"));
    }
    Err("no free upload staging directory name".into())
}

/// Creates a `0o700` per-root folder directory inside the batch's private staging directory and
/// returns its `(dev, ino)` identity without holding an open descriptor permanently.
fn create_staged_root_dir_at(stage_fd: libc::c_int, name: &str) -> Result<(u64, u64), String> {
    let uid = unsafe { libc::geteuid() };
    let c_name = CString::new(name.as_bytes()).map_err(|e| e.to_string())?;
    if unsafe { libc::mkdirat(stage_fd, c_name.as_ptr(), 0o700) } != 0 {
        let e = std::io::Error::last_os_error();
        if matches!(e.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EDQUOT)) {
            return Err(format!("not enough free space on this host: {e}"));
        }
        return Err(format!("cannot create staged folder {name}: {e}"));
    }
    let fd = unsafe {
        libc::openat(
            stage_fd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        unsafe { libc::unlinkat(stage_fd, c_name.as_ptr(), libc::AT_REMOVEDIR) };
        return Err(format!("cannot open staged folder {name}: {e}"));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        let e = std::io::Error::last_os_error();
        drop(owned);
        unsafe { libc::unlinkat(stage_fd, c_name.as_ptr(), libc::AT_REMOVEDIR) };
        return Err(format!("cannot inspect staged folder {name}: {e}"));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_uid != uid {
        drop(owned);
        return Err(format!("staged folder {name} was replaced unexpectedly"));
    }
    #[allow(clippy::unnecessary_cast)]
    Ok((st.st_dev as u64, st.st_ino as u64))
}

/// Probes whether the filesystem holding private `stage_fd` supports atomic exclusive directory
/// renames (`rename_noreplace_at`) before accepting a folder upload's payload.
fn probe_dir_rename_noreplace_at(stage_fd: libc::c_int) -> Result<(), String> {
    probe_dir_rename_noreplace_with(stage_fd, rename_noreplace_at)
}

fn is_unsupported_rename_noreplace_error(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::Unsupported
        || matches!(
            e.raw_os_error(),
            Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::EOPNOTSUPP) | Some(libc::ENOTSUP)
        )
}

fn probe_dir_rename_noreplace_with(
    stage_fd: libc::c_int,
    rename_fn: impl FnOnce(libc::c_int, &str, libc::c_int, &str) -> std::io::Result<()>,
) -> Result<(), String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let src = format!(".probe-src-{n}");
    let dst = format!(".probe-dst-{n}");
    let c_src = CString::new(src.as_bytes()).map_err(|e| e.to_string())?;
    let c_dst = CString::new(dst.as_bytes()).map_err(|e| e.to_string())?;
    if unsafe { libc::mkdirat(stage_fd, c_src.as_ptr(), 0o700) } != 0 {
        let e = std::io::Error::last_os_error();
        if matches!(e.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EDQUOT)) {
            return Err(format!("not enough free space on this host: {e}"));
        }
        return Err(format!(
            "cannot verify folder publication on this filesystem: {e}"
        ));
    }
    let res = rename_fn(stage_fd, &src, stage_fd, &dst);
    // Always remove whichever probe directory remains on disk.
    unsafe {
        libc::unlinkat(stage_fd, c_dst.as_ptr(), libc::AT_REMOVEDIR);
        libc::unlinkat(stage_fd, c_src.as_ptr(), libc::AT_REMOVEDIR);
    }
    match res {
        Ok(()) => Ok(()),
        Err(e) if is_unsupported_rename_noreplace_error(&e) => Err(
            "this filesystem does not support atomic exclusive folder publication; cannot upload folders here"
                .into(),
        ),
        Err(e) => Err(format!(
            "cannot verify folder publication on this filesystem: {e}"
        )),
    }
}

/// Opens a staged root folder under `stage_fd` with `O_NOFOLLOW | O_DIRECTORY` and verifies its
/// `(dev, ino)` identity against `(expected_dev, expected_ino)`.
fn open_staged_root_fd(
    stage_fd: libc::c_int,
    root_name: &str,
    expected_dev: u64,
    expected_ino: u64,
) -> Result<OwnedFd, String> {
    let c_root =
        CString::new(root_name.as_bytes()).map_err(|_| "staged folder name contains NUL".to_owned())?;
    let fd = unsafe {
        libc::openat(
            stage_fd,
            c_root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return Err(format!("cannot open staged folder {root_name}: {e}"));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    #[allow(clippy::unnecessary_cast)]
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || (st.st_dev as u64, st.st_ino as u64) != (expected_dev, expected_ino)
    {
        return Err(format!(
            "staged folder {root_name} was replaced unexpectedly"
        ));
    }
    Ok(owned)
}

/// Ensures every directory segment in `segments` exists inside `root_stage` (anchored under
/// `stage_fd`), creating missing directories owner-only (`0o700`), tracking exact source paths and
/// `(dev, ino)` identities without retaining permanent FDs, decrementing `uncreated_dirs` on each
/// newly created directory, and rejecting collisions where two distinct source paths map to the
/// same directory inode (e.g. `Data` and `data` on a case-insensitive filesystem).
fn ensure_subdir_chain_tracked(
    stage_fd: libc::c_int,
    root_stage: &Mutex<CwdRootStage>,
    uncreated_dirs: &AtomicU64,
    segments: &[String],
    pulse: &Pulse,
) -> Result<OwnedFd, String> {
    if !pulse.on_way.load(Ordering::Relaxed) {
        return Err("the upload was cancelled".into());
    }
    let mut stage = root_stage.lock();
    let mut current_fd = open_staged_root_fd(stage_fd, &stage.stage_name, stage.dev, stage.ino)?;
    let mut prefix: Vec<String> = Vec::with_capacity(segments.len());
    for seg in segments {
        if !pulse.on_way.load(Ordering::Relaxed) {
            return Err("the upload was cancelled".into());
        }
        prefix.push(seg.clone());
        let c_seg = CString::new(seg.as_bytes())
            .map_err(|_| "subdirectory name contains NUL byte".to_owned())?;
        if let Some(existing) = stage.dirs_by_path.get(&prefix) {
            let next_fd = unsafe {
                libc::openat(
                    current_fd.as_raw_fd(),
                    c_seg.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_fd < 0 {
                let e = std::io::Error::last_os_error();
                return Err(format!("cannot open subdirectory {seg}: {e}"));
            }
            let next = unsafe { OwnedFd::from_raw_fd(next_fd) };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            #[allow(clippy::unnecessary_cast)]
            if unsafe { libc::fstat(next.as_raw_fd(), &mut st) } != 0
                || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                || (st.st_dev as u64, st.st_ino as u64) != (existing.dev, existing.ino)
            {
                return Err(format!(
                    "staged subdirectory {} was replaced unexpectedly",
                    prefix.join("/")
                ));
            }
            current_fd = next;
            continue;
        }
        let created = unsafe { libc::mkdirat(current_fd.as_raw_fd(), c_seg.as_ptr(), 0o700) } == 0;
        if !created {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                if matches!(e.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EDQUOT)) {
                    return Err(format!("not enough free space on this host: {e}"));
                }
                return Err(format!("cannot create subdirectory {seg}: {e}"));
            }
        }
        let next_fd = unsafe {
            libc::openat(
                current_fd.as_raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            let e = std::io::Error::last_os_error();
            return Err(format!("cannot open subdirectory {seg}: {e}"));
        }
        let next = unsafe { OwnedFd::from_raw_fd(next_fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(next.as_raw_fd(), &mut st) } != 0
            || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
        {
            return Err(format!("{seg} is not a directory"));
        }
        #[allow(clippy::unnecessary_cast)]
        let id = (st.st_dev as u64, st.st_ino as u64);
        if let Some(existing_path) = stage.path_by_inode.get(&id) {
            if existing_path != &prefix {
                return Err(format!(
                    "folder upload has conflicting directory names on this filesystem: {} and {}",
                    existing_path.join("/"),
                    prefix.join("/")
                ));
            }
        } else if !created {
            return Err(format!(
                "unexpected existing directory at {} during folder upload",
                prefix.join("/")
            ));
        }
        stage.path_by_inode.insert(id, prefix.clone());
        stage.dirs_by_path.insert(
            prefix.clone(),
            CwdDirEntry {
                dev: id.0,
                ino: id.1,
                rel_path: prefix.clone(),
            },
        );
        if created {
            let mut cur = uncreated_dirs.load(Ordering::Relaxed);
            while cur > 0 {
                match uncreated_dirs.compare_exchange_weak(
                    cur,
                    cur - 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(next) => cur = next,
                }
            }
        }
        current_fd = next;
    }
    Ok(current_fd)
}

/// Creates a new hidden staging file inside `dir_fd` using `O_CREAT | O_EXCL | O_NOFOLLOW`.
fn create_part_at(dir_fd: libc::c_int) -> Result<(String, File, u64, u64), String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..1000 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!(".thurm-upload-{}-{n}.part", std::process::id());
        let c_name = CString::new(name.as_bytes()).map_err(|e| e.to_string())?;
        let fd = unsafe {
            libc::openat(
                dir_fd,
                c_name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd >= 0 {
            let file = unsafe { File::from_raw_fd(fd) };
            let meta = file
                .metadata()
                .map_err(|e| format!("cannot inspect staging file {name}: {e}"))?;
            return Ok((name, file, meta.dev(), meta.ino()));
        }
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            continue;
        }
        if matches!(e.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EDQUOT)) {
            return Err(format!("not enough free space on this host: {e}"));
        }
        return Err(format!("cannot create staging file: {e}"));
    }
    Err("no free staging file name".into())
}

fn fstatat_matches_file(dir_fd: libc::c_int, name: &str, dev: u64, ino: u64) -> bool {
    let Ok(c_name) = CString::new(name.as_bytes()) else {
        return false;
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir_fd, c_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return false;
    }
    #[allow(clippy::unnecessary_cast)]
    let same_id = (st.st_dev as u64, st.st_ino as u64) == (dev, ino);
    (st.st_mode & libc::S_IFMT) == libc::S_IFREG && same_id
}

fn fstatat_matches_dir(dir_fd: libc::c_int, name: &str, dev: u64, ino: u64) -> bool {
    let Ok(c_name) = CString::new(name.as_bytes()) else {
        return false;
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir_fd, c_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return false;
    }
    #[allow(clippy::unnecessary_cast)]
    let same_id = (st.st_dev as u64, st.st_ino as u64) == (dev, ino);
    (st.st_mode & libc::S_IFMT) == libc::S_IFDIR && same_id
}

fn unlink_if_same_file_at(dir_fd: libc::c_int, name: &str, dev: u64, ino: u64) {
    if !fstatat_matches_file(dir_fd, name, dev, ino) {
        return;
    }
    if let Ok(c_name) = CString::new(name.as_bytes()) {
        unsafe { libc::unlinkat(dir_fd, c_name.as_ptr(), 0) };
    }
}

fn rmdir_if_same_dir_at(parent_fd: libc::c_int, name: &str, dev: u64, ino: u64) {
    if !fstatat_matches_dir(parent_fd, name, dev, ino) {
        return;
    }
    if let Ok(c_name) = CString::new(name.as_bytes()) {
        // `AT_REMOVEDIR` succeeds only if the directory is empty; any unowned file added by
        // another process causes `ENOTEMPTY` and stays untouched.
        unsafe { libc::unlinkat(parent_fd, c_name.as_ptr(), libc::AT_REMOVEDIR) };
    }
}

/// Opens a tracked directory path relative to `root_fd` verifying every component's `(dev, ino)`
/// against `dirs_by_path` and never following symlinks.
fn open_tracked_subdir_at(
    root_fd: libc::c_int,
    dirs_by_path: &HashMap<Vec<String>, CwdDirEntry>,
    segments: &[String],
) -> Option<OwnedFd> {
    let dup_fd = unsafe { libc::fcntl(root_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return None;
    }
    let mut current = unsafe { OwnedFd::from_raw_fd(dup_fd) };
    let mut prefix = Vec::with_capacity(segments.len());
    for seg in segments {
        prefix.push(seg.clone());
        let expected = dirs_by_path.get(&prefix)?;
        let c_seg = CString::new(seg.as_bytes()).ok()?;
        let next_fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            return None;
        }
        let next = unsafe { OwnedFd::from_raw_fd(next_fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(next.as_raw_fd(), &mut st) } != 0
            || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
        {
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        if (st.st_dev as u64, st.st_ino as u64) != (expected.dev, expected.ino) {
            return None;
        }
        current = next;
    }
    Some(current)
}

/// Cleans up an **unpublished** staged folder root inside the private `0o700` staging directory
/// (`stage_fd`). Restores `0o700` permissions top-down first so read-only directory modes applied
/// during preparation never prevent rollback, then unlinks tracked upload-created files and
/// removes tracked subdirectories bottom-up via `rmdir`.
fn cleanup_staged_root_at(stage_fd: libc::c_int, root_name: &str, stage: &CwdRootStage) {
    let Ok(root_fd) = open_staged_root_fd(stage_fd, root_name, stage.dev, stage.ino) else {
        return;
    };

    // 1. Restore owner rwx top-down inside private staging so read-only folders remain removable.
    unsafe { libc::fchmod(root_fd.as_raw_fd(), 0o700) };
    let mut dirs_top_down: Vec<&CwdDirEntry> = stage
        .dirs_by_path
        .values()
        .filter(|e| !e.rel_path.is_empty())
        .collect();
    dirs_top_down.sort_by_key(|a| a.rel_path.len());
    for d in &dirs_top_down {
        if let Some(dir_fd) =
            open_tracked_subdir_at(root_fd.as_raw_fd(), &stage.dirs_by_path, &d.rel_path)
        {
            unsafe { libc::fchmod(dir_fd.as_raw_fd(), 0o700) };
        }
    }

    // 2. Unlink only files created by this upload.
    for f in &stage.created_files {
        let Some((leaf, parent_segs)) = f.rel_path.split_last() else {
            continue;
        };
        if let Some(dir_fd) =
            open_tracked_subdir_at(root_fd.as_raw_fd(), &stage.dirs_by_path, parent_segs)
        {
            unlink_if_same_file_at(dir_fd.as_raw_fd(), leaf, f.dev, f.ino);
        }
    }

    // 3. Remove tracked subdirectories bottom-up only when empty.
    for d in dirs_top_down.into_iter().rev() {
        let Some((leaf, parent_segs)) = d.rel_path.split_last() else {
            continue;
        };
        if let Some(dir_fd) =
            open_tracked_subdir_at(root_fd.as_raw_fd(), &stage.dirs_by_path, parent_segs)
        {
            rmdir_if_same_dir_at(dir_fd.as_raw_fd(), leaf, d.dev, d.ino);
        }
    }

    drop(root_fd);
    // 4. Remove the staged root directory itself only if empty.
    rmdir_if_same_dir_at(stage_fd, root_name, stage.dev, stage.ino);
}

/// Atomically renames `from_name` in `from_fd` to `to_name` in `to_fd` without replacing any
/// existing entry (`RENAME_EXCL` on macOS, `renameat2(RENAME_NOREPLACE)` on Linux).
fn rename_noreplace_at(
    from_fd: libc::c_int,
    from_name: &str,
    to_fd: libc::c_int,
    to_name: &str,
) -> std::io::Result<()> {
    let c_from = CString::new(from_name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in source name"))?;
    let c_to = CString::new(to_name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in dest name"))?;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let r = unsafe {
        libc::renameatx_np(
            from_fd,
            c_from.as_ptr(),
            to_fd,
            c_to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(target_os = "linux")]
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from_fd,
            c_from.as_ptr(),
            to_fd,
            c_to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
    let r = {
        let _ = (&c_from, &c_to, from_fd, to_fd);
        return Err(std::io::ErrorKind::Unsupported.into());
    };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Atomically publishes a completed staged file (`from_name` in `from_fd`) to `to_name` in `to_fd`
/// without overwriting any existing entry or exposing partial bytes.
///
/// Uses `linkat` + `unlinkat` first; when hard links are unsupported on the mount (`EPERM`,
/// `EOPNOTSUPP`, `EXDEV`), falls back to atomic `rename_noreplace_at`. Fails if neither atomic
/// no-replace primitive is supported.
fn publish_new_file_at(
    from_fd: libc::c_int,
    from_name: &str,
    to_fd: libc::c_int,
    to_name: &str,
) -> std::io::Result<()> {
    let c_from = CString::new(from_name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in part name"))?;
    let c_to = CString::new(to_name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in dest name"))?;
    if unsafe { libc::linkat(from_fd, c_from.as_ptr(), to_fd, c_to.as_ptr(), 0) } == 0 {
        unsafe { libc::unlinkat(from_fd, c_from.as_ptr(), 0) };
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if !matches!(
        err.raw_os_error(),
        Some(libc::EPERM) | Some(libc::EOPNOTSUPP) | Some(libc::EXDEV)
    ) {
        return Err(err);
    }
    rename_noreplace_at(from_fd, from_name, to_fd, to_name)
}

/// Queries the OS for the current canonical pathname of open directory descriptor `fd`.
fn current_path_for_fd(fd: libc::c_int) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } != 0 {
            return None;
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if end == 0 {
            return None;
        }
        buf.truncate(end);
        Some(PathBuf::from(OsString::from_vec(buf)))
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = fd;
        None
    }
}

/// Resolves and verifies the current absolute pathname of anchored `cwd_fd` against `(cwd_dev,
/// cwd_ino)`. Preserves `initial_dir` when it still names the same directory (keeping symlink
/// spellings the shell knows), resolves the moved pathname if renamed, and fails if the current
/// path cannot be verified or is not valid UTF-8.
fn resolve_verified_cwd_path(
    cwd_fd: libc::c_int,
    initial_dir: &Path,
    cwd_dev: u64,
    cwd_ino: u64,
) -> Result<PathBuf, String> {
    let matches_cwd = |p: &Path| -> bool {
        std::fs::metadata(p)
            .is_ok_and(|m| m.is_dir() && (m.dev(), m.ino()) == (cwd_dev, cwd_ino))
    };
    if matches_cwd(initial_dir) {
        return Ok(initial_dir.to_path_buf());
    }
    let resolved = current_path_for_fd(cwd_fd).ok_or_else(|| {
        "the pane's working directory moved or was removed before the upload completed".to_owned()
    })?;
    let s = resolved.to_str().ok_or_else(|| {
        "the pane's working directory moved to a non-UTF-8 path before the upload completed"
            .to_owned()
    })?;
    if !s.starts_with('/') || !matches_cwd(&resolved) {
        return Err(
            "the pane's working directory moved or was removed before the upload completed".into(),
        );
    }
    Ok(resolved)
}

fn quote_paths_for_shell(paths: &[String], shell: Option<&str>) -> Result<Vec<String>, String> {
    paths
        .iter()
        .map(|p| {
            match shell {
                Some(sh) => crate::shell::try_quote_for_shell_strict(sh, p),
                None => crate::shell::try_shell_quote_strict(p),
            }
            .map_err(str::to_owned)
        })
        .collect()
}

fn close_internal_frame_fits(msg: &str) -> bool {
    thurm_proto::codec::encode(&StreamFrame::Close(StreamClose::Internal(msg.to_owned())))
        .is_ok_and(|enc| enc.len().saturating_sub(4) <= thurm_proto::stream::MAX_FRAME)
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn format_partial_publish_error(err: String, published_names: &[String]) -> String {
    // Postcard framing for `StreamFrame::Close(StreamClose::Internal(String))` adds at most 5
    // bytes (2 enum tags + up to 3-byte varint length); reserve 16 bytes for headroom and verify
    // against the exact encoded frame limit.
    let max_bytes = thurm_proto::stream::MAX_FRAME.saturating_sub(16);
    if published_names.is_empty() {
        return if close_internal_frame_fits(&err) {
            err
        } else {
            truncate_utf8_prefix(&err, max_bytes).to_owned()
        };
    }
    let total = published_names.len();
    let full = format!(
        "{err} ({total} already published in working directory: {})",
        published_names.join(", ")
    );
    if full.len() <= max_bytes && close_internal_frame_fits(&full) {
        return full;
    }

    let prefix = format!("{err} ({total} already published in working directory: ");
    let mut out = String::with_capacity(max_bytes.min(full.len()));
    out.push_str(&prefix);
    let mut included = 0usize;
    for (idx, name) in published_names.iter().enumerate() {
        let sep = if idx == 0 { "" } else { ", " };
        let omitted = total - (idx + 1);
        let suffix = if omitted == 0 {
            ")".to_owned()
        } else {
            format!(", and {omitted} more)")
        };
        if out.len() + sep.len() + name.len() + suffix.len() <= max_bytes {
            out.push_str(sep);
            out.push_str(name);
            included += 1;
        } else {
            break;
        }
    }
    if included > 0 {
        let omitted = total - included;
        if omitted > 0 {
            out.push_str(&format!(", and {omitted} more)"));
        } else {
            out.push(')');
        }
        if close_internal_frame_fits(&out) {
            return out;
        }
    }

    let note = format!(" ({total} already published in working directory)");
    let summary = format!("{err}{note}");
    if summary.len() <= max_bytes && close_internal_frame_fits(&summary) {
        return summary;
    }
    let err_budget = max_bytes.saturating_sub(note.len());
    format!("{}{note}", truncate_utf8_prefix(&err, err_budget))
}

/// Phase 1 (cancellable, strictly inside private staging): verifies CWD reachability and strict
/// shell-quoting compatibility, applies recorded directory permissions bottom-up across every
/// staged folder root, and observes cancellation before any root is published.
fn prepare_cwd_batch(
    plan: &CwdPublishPlan,
    shell: Option<&str>,
    pulse: &Pulse,
    finalize_delay: Duration,
) -> Result<(), String> {
    if !pulse.on_way.load(Ordering::Relaxed) {
        return Err("the upload was cancelled".into());
    }

    // Verify CWD path and shell-quoting compatibility BEFORE publishing a single root.
    let verified_cwd = resolve_verified_cwd_path(
        plan.cwd_fd.as_raw_fd(),
        &plan.initial_dir,
        plan.cwd_dev,
        plan.cwd_ino,
    )?;
    let mut preview_paths = Vec::with_capacity(plan.roots.len());
    for root in &plan.roots {
        let name = match root {
            CwdRoot::File(file_stage) => {
                let fs = file_stage.lock();
                if fs.staged_id.is_none() {
                    return Err("uploaded file did not finish staging".into());
                }
                fs.original_name.clone()
            }
            CwdRoot::Dir { original_name, .. } => original_name.clone(),
        };
        let full = verified_cwd.join(&name);
        let s = full.into_os_string().into_string().map_err(|_| {
            "the uploaded file path is not valid UTF-8 and cannot be pasted".to_owned()
        })?;
        preview_paths.push(s);
    }
    let _ = quote_paths_for_shell(&preview_paths, shell)?;

    // Apply recorded directory permissions bottom-up inside private staging.
    for root in &plan.roots {
        if !pulse.on_way.load(Ordering::Relaxed) {
            return Err("the upload was cancelled".into());
        }
        if let CwdRoot::Dir { stage, .. } = root {
            let s = stage.lock();
            let root_fd = open_staged_root_fd(
                plan.stage_fd.as_raw_fd(),
                &s.stage_name,
                s.dev,
                s.ino,
            )?;
            let mut dirs: Vec<&CwdDirEntry> = s.dirs_by_path.values().collect();
            dirs.sort_by_key(|a| std::cmp::Reverse(a.rel_path.len()));
            for d in dirs {
                if !pulse.on_way.load(Ordering::Relaxed) {
                    return Err("the upload was cancelled".into());
                }
                let mode = s.dir_modes.get(&d.rel_path).copied().unwrap_or(0o755);
                let dir_fd = open_tracked_subdir_at(
                    root_fd.as_raw_fd(),
                    &s.dirs_by_path,
                    &d.rel_path,
                )
                .ok_or_else(|| {
                    "staged folder directory was replaced before finalization".to_owned()
                })?;
                if unsafe { libc::fchmod(dir_fd.as_raw_fd(), mode as libc::mode_t) } != 0 {
                    return Err(format!(
                        "cannot set permissions on uploaded folder: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
        }
    }

    if !finalize_delay.is_zero() {
        let deadline = Instant::now() + finalize_delay;
        while Instant::now() < deadline {
            if !pulse.on_way.load(Ordering::Relaxed) {
                return Err("the upload was cancelled".into());
            }
            let step = Duration::from_millis(10)
                .min(deadline.saturating_duration_since(Instant::now()));
            if !step.is_zero() {
                std::thread::sleep(step);
            }
        }
    }

    if !pulse.on_way.load(Ordering::Relaxed) {
        return Err("the upload was cancelled".into());
    }
    Ok(())
}

struct CommitOutcome {
    result: Result<Vec<String>, String>,
    published_names: Vec<String>,
}

/// Phase 2 (non-cancellable commit): atomically publishes all top-level roots from private staging
/// into `cwd_fd` without overwriting existing entries, removes the empty private staging
/// directory, and verifies every resulting absolute path before typing.
///
/// On partial failure, leaves already-published roots untouched (never unlinking by name in
/// mutable `cwd_fd`) and returns the error together with `published_names`.
fn commit_cwd_batch(plan: &CwdPublishPlan) -> CommitOutcome {
    let mut published_roots: Vec<(String, u64, u64, bool)> = Vec::with_capacity(plan.roots.len());
    let mut published_names: Vec<String> = Vec::with_capacity(plan.roots.len());
    for root in &plan.roots {
        match root {
            CwdRoot::File(file_stage) => {
                let mut fs = file_stage.lock();
                let Some((dev, ino)) = fs.staged_id else {
                    return CommitOutcome {
                        result: Err("uploaded file did not finish staging".to_owned()),
                        published_names,
                    };
                };
                let mut placed = None;
                for attempt in 0..10_000u32 {
                    let candidate = collision_free_file_name(&fs.original_name, attempt);
                    match publish_new_file_at(
                        plan.stage_fd.as_raw_fd(),
                        &fs.stage_name,
                        plan.cwd_fd.as_raw_fd(),
                        &candidate,
                    ) {
                        Ok(()) => {
                            placed = Some(candidate);
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => {
                            return CommitOutcome {
                                result: Err(write_part_error(
                                    &plan.initial_dir.join(&candidate),
                                    e,
                                )),
                                published_names,
                            };
                        }
                    }
                }
                let Some(candidate) = placed else {
                    return CommitOutcome {
                        result: Err(format!("no free file name for {}", fs.original_name)),
                        published_names,
                    };
                };
                fs.staged_id = None;
                fs.published = Some(CreatedFile {
                    name: candidate.clone(),
                    dev,
                    ino,
                });
                published_names.push(candidate.clone());
                published_roots.push((candidate, dev, ino, false));
            }
            CwdRoot::Dir {
                original_name,
                stage,
            } => {
                let mut s = stage.lock();
                let mut placed = None;
                for attempt in 0..10_000u32 {
                    let candidate = collision_free_dir_name(original_name, attempt);
                    match rename_noreplace_at(
                        plan.stage_fd.as_raw_fd(),
                        &s.stage_name,
                        plan.cwd_fd.as_raw_fd(),
                        &candidate,
                    ) {
                        Ok(()) => {
                            placed = Some(candidate);
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => {
                            return CommitOutcome {
                                result: Err(format!("cannot publish folder {candidate}: {e}")),
                                published_names,
                            };
                        }
                    }
                }
                let Some(candidate) = placed else {
                    return CommitOutcome {
                        result: Err(format!("no free folder name for {original_name}")),
                        published_names,
                    };
                };
                s.published_name = Some(candidate.clone());
                published_names.push(candidate.clone());
                published_roots.push((candidate, s.dev, s.ino, true));
            }
        }
    }

    // Remove the now-empty private staging directory before pasting paths into the pane.
    rmdir_if_same_dir_at(
        plan.cwd_fd.as_raw_fd(),
        &plan.stage_name,
        plan.stage_dev,
        plan.stage_ino,
    );

    // Verify the current CWD pathname and every published root's identity before pasting.
    let verified_cwd = match resolve_verified_cwd_path(
        plan.cwd_fd.as_raw_fd(),
        &plan.initial_dir,
        plan.cwd_dev,
        plan.cwd_ino,
    ) {
        Ok(cwd) => cwd,
        Err(e) => {
            return CommitOutcome {
                result: Err(e),
                published_names,
            };
        }
    };
    let mut paths = Vec::with_capacity(published_roots.len());
    for (name, expected_dev, expected_ino, expected_is_dir) in published_roots {
        let full = verified_cwd.join(&name);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            return CommitOutcome {
                result: Err(
                    "the uploaded files could not be verified at the pane's working directory"
                        .to_owned(),
                ),
                published_names,
            };
        };
        if meta.file_type().is_symlink()
            || meta.file_type().is_dir() != expected_is_dir
            || (meta.dev(), meta.ino()) != (expected_dev, expected_ino)
        {
            return CommitOutcome {
                result: Err(
                    "the uploaded files could not be verified at the pane's working directory"
                        .into(),
                ),
                published_names,
            };
        }
        let Ok(s) = full.into_os_string().into_string() else {
            return CommitOutcome {
                result: Err(
                    "the uploaded file path is not valid UTF-8 and cannot be pasted".to_owned(),
                ),
                published_names,
            };
        };
        paths.push(s);
    }
    CommitOutcome {
        result: Ok(paths),
        published_names,
    }
}

#[allow(clippy::too_many_arguments)]
fn receive_to_cwd_staged_file<R: Read>(
    reader: &mut R,
    stage_fd: libc::c_int,
    file_stage: &Mutex<CwdFileStage>,
    size: u64,
    mode: u32,
    slot_written: &AtomicU64,
    pending_file_inode: &AtomicBool,
    pulse: &Pulse,
    epoch: Instant,
) -> Result<(), String> {
    let (stage_name, original_name) = {
        let fs = file_stage.lock();
        (fs.stage_name.clone(), fs.original_name.clone())
    };
    let c_name = CString::new(stage_name.as_bytes()).map_err(|e| e.to_string())?;
    let fd = unsafe {
        libc::openat(
            stage_fd,
            c_name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return Err(write_part_error(Path::new(&original_name), e));
    }
    pending_file_inode.store(false, Ordering::Relaxed);
    let mut part_file = unsafe { File::from_raw_fd(fd) };
    let meta = part_file
        .metadata()
        .map_err(|e| format!("cannot inspect staging file for {original_name}: {e}"))?;
    let (dev, ino) = (meta.dev(), meta.ino());
    // Record immediately so private-stage cleanup unlinks the staged file even if writes fail halfway.
    file_stage.lock().staged_id = Some((dev, ino));

    let part_display = PathBuf::from(&original_name);
    let alive = |written: u64| {
        slot_written.store(written, Ordering::Relaxed);
        pulse.touch(epoch);
        pulse.on_way.load(Ordering::Relaxed)
    };
    let res = (|| -> Result<(), String> {
        receive_into(reader, &mut part_file, &part_display, size, alive)?;
        if !pulse.on_way.load(Ordering::Relaxed) {
            return Err("the upload was cancelled".into());
        }
        part_file
            .set_permissions(std::fs::Permissions::from_mode(mode & 0o777))
            .map_err(|e| format!("cannot set permissions on {original_name}: {e}"))?;
        if !fstatat_matches_file(stage_fd, &stage_name, dev, ino) {
            return Err(format!(
                "{original_name} staging file was replaced during upload"
            ));
        }
        Ok(())
    })();
    drop(part_file);
    if res.is_err() {
        unlink_if_same_file_at(stage_fd, &stage_name, dev, ino);
        file_stage.lock().staged_id = None;
    }
    res
}

#[allow(clippy::too_many_arguments)]
fn receive_to_cwd_nested<R: Read>(
    reader: &mut R,
    stage_fd: libc::c_int,
    root_stage: &Mutex<CwdRootStage>,
    uncreated_dirs: &AtomicU64,
    sub_path: &[String],
    size: u64,
    mode: u32,
    slot_written: &AtomicU64,
    pending_file_inode: &AtomicBool,
    pulse: &Pulse,
    epoch: Instant,
) -> Result<(), String> {
    let (file_name, dirs) = sub_path
        .split_last()
        .ok_or_else(|| "missing file name in folder upload".to_owned())?;
    let parent_fd =
        ensure_subdir_chain_tracked(stage_fd, root_stage, uncreated_dirs, dirs, pulse)?;
    let (part_name, mut part_file, part_dev, part_ino) = create_part_at(parent_fd.as_raw_fd())?;
    pending_file_inode.store(false, Ordering::Relaxed);
    let part_display = PathBuf::from(sub_path.join("/"));
    let alive = |written: u64| {
        slot_written.store(written, Ordering::Relaxed);
        pulse.touch(epoch);
        pulse.on_way.load(Ordering::Relaxed)
    };
    let result = (|| -> Result<(), String> {
        receive_into(reader, &mut part_file, &part_display, size, alive)?;
        if !pulse.on_way.load(Ordering::Relaxed) {
            return Err("the upload was cancelled".into());
        }
        part_file
            .set_permissions(std::fs::Permissions::from_mode(mode & 0o777))
            .map_err(|e| format!("cannot set permissions on {file_name}: {e}"))?;
        if !fstatat_matches_file(parent_fd.as_raw_fd(), &part_name, part_dev, part_ino) {
            return Err(format!(
                "{file_name} staging file was replaced during upload"
            ));
        }
        publish_new_file_at(
            parent_fd.as_raw_fd(),
            &part_name,
            parent_fd.as_raw_fd(),
            file_name,
        )
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!("duplicate file in folder upload: {}", sub_path.join("/"))
            } else {
                write_part_error(&part_display, e)
            }
        })?;
        root_stage.lock().created_files.push(CwdCreatedFile {
            rel_path: sub_path.to_vec(),
            dev: part_dev,
            ino: part_ino,
        });
        Ok(())
    })();
    drop(part_file);
    unlink_if_same_file_at(parent_fd.as_raw_fd(), &part_name, part_dev, part_ino);
    result
}

/// Drains a 0-byte directory stream until `End`.
fn receive_empty<R: Read>(
    reader: &mut R,
    mut progress: impl FnMut() -> bool,
) -> Result<(), String> {
    match stream::read_frame(reader) {
        Ok(Some(StreamFrame::End)) => {
            if !progress() {
                return Err("the upload was cancelled".into());
            }
            Ok(())
        }
        Ok(Some(StreamFrame::Data(_))) => Err("more than the 0 bytes announced arrived".into()),
        Ok(Some(StreamFrame::Close(_))) => Err("the upload was cancelled".into()),
        Ok(None) | Err(_) => Err("the connection was lost".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_directory_that_cannot_be_made_whole_is_not_left() {
        let root = std::env::temp_dir().join(format!("thurm-batch-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let t = Transfers::new(root.clone());
        let e = t
            .new_batch_dir_with(3, |_| Err(std::io::Error::other("no inodes left")))
            .unwrap_err();
        assert!(e.contains("no inodes left"), "{e}");
        let left: Vec<_> = std::fs::read_dir(root.join("3"))
            .unwrap()
            .flatten()
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let dir = t.new_batch_dir(3).unwrap();
        assert!(dir.join(PARTS).is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn links_in_the_tree_are_not_followed_to_what_they_point_at() {
        let base = std::env::temp_dir().join(format!("thurm-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("drops");
        let outside = base.join("outside");
        std::fs::create_dir_all(outside.join("victim")).unwrap();
        std::fs::write(outside.join("victim/file"), b"keep me").unwrap();
        std::fs::create_dir_all(root.join("8/old")).unwrap();
        // A pane's directory, and a batch's, put back as links to a folder elsewhere; and a
        // kept batch holding a link to itself.
        std::os::unix::fs::symlink(&outside, root.join("7")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("8/linked")).unwrap();
        std::os::unix::fs::symlink(".", root.join("8/old/loop")).unwrap();
        let mut t = Transfers::new(root.clone());
        t.keep = Duration::ZERO;
        t.prune();
        assert_eq!(
            std::fs::read(outside.join("victim/file")).unwrap(),
            b"keep me"
        );
        assert!(!root.join("8/old").exists());
        // Nor is a batch made through a pane's directory that is a link.
        let e = t.new_batch_dir(7).unwrap_err();
        assert!(e.contains("not a directory"), "{e}");
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            1,
            "a batch was made outside the tree"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn making_room_says_whether_anything_went() {
        let root = std::env::temp_dir().join(format!("thurm-make-room-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let t = Transfers::new(root.clone());
        let old = root.join("1/old");
        std::fs::create_dir_all(&old).unwrap();
        let kept = || {
            vec![Kept {
                since: SystemTime::UNIX_EPOCH,
                size: 10,
                reclaimable: 10,
                files: 1,
                dir: old.clone(),
            }]
        };
        // Room already: nothing deleted, so a walk of the drops still stands.
        assert_eq!(t.make_room(kept(), 0, 10, 0, 0), (true, false));
        assert!(old.exists());
        // Room only once it goes.
        assert_eq!(t.make_room(kept(), 0, MAX_KEPT, 0, 0), (true, true));
        assert!(!old.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn names_differing_only_in_case_are_kept_apart() {
        let mut taken = HashSet::from([PARTS.to_owned(), DONE.to_owned()]);
        assert_eq!(unique_name(&mut taken, "Photo.jpg"), "Photo.jpg");
        assert_eq!(unique_name(&mut taken, "photo.jpg"), "photo-2.jpg");
        assert_eq!(unique_name(&mut taken, "PHOTO.JPG"), "PHOTO-3.JPG");
        assert_eq!(unique_name(&mut taken, ".Done"), ".Done-2");
    }

    #[test]
    fn the_open_file_limit_is_raised() {
        raise_fd_limit();
        let mut rl = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) }, 0);
        assert!(
            rl.rlim_cur >= rl.rlim_max.min(10_240),
            "{} of {}",
            rl.rlim_cur,
            rl.rlim_max
        );
    }

    #[test]
    fn names_keep_their_last_component_without_control_characters() {
        assert_eq!(clean_name("../../etc/passwd"), "passwd");
        assert_eq!(clean_name("a\nb\x1b[31m.txt"), "ab[31m.txt");
        assert_eq!(clean_name("dir/"), "file");
        assert_eq!(clean_name(".."), "file");
        assert_eq!(clean_name("  "), "file");
        assert_eq!(clean_name(".bashrc"), ".bashrc");
    }

    #[test]
    fn long_names_are_cut_on_a_character_keeping_the_extension() {
        let long = format!("{}.png", "é".repeat(200));
        let name = clean_name(&long);
        assert!(name.len() <= NAME_MAX, "{}", name.len());
        assert!(name.ends_with(".png"));
        let mut taken = HashSet::from([name.clone()]);
        let second = unique_name(&mut taken, &name);
        assert!(second.len() <= NAME_MAX);
        assert!(second.ends_with("-2.png"), "{second}");
    }

    #[test]
    fn colliding_names_get_a_number() {
        let mut taken = HashSet::from([PARTS.to_owned(), DONE.to_owned()]);
        assert_eq!(unique_name(&mut taken, "a.txt"), "a.txt");
        assert_eq!(unique_name(&mut taken, "a.txt"), "a-2.txt");
        assert_eq!(unique_name(&mut taken, "a.txt"), "a-3.txt");
        assert_eq!(unique_name(&mut taken, "Makefile"), "Makefile");
        assert_eq!(unique_name(&mut taken, "Makefile"), "Makefile-2");
        assert_eq!(unique_name(&mut taken, ".parts"), ".parts-2");
    }

    #[test]
    fn paths_resolve_as_the_pane_sees_them() {
        let (cwd, home) = (Some("/work"), Some("/home/me"));
        assert_eq!(
            resolve("a.txt", cwd, home).unwrap(),
            Path::new("/work/a.txt")
        );
        assert_eq!(
            resolve("/etc/hosts", None, None).unwrap(),
            Path::new("/etc/hosts")
        );
        assert_eq!(resolve("~", cwd, home).unwrap(), Path::new("/home/me"));
        assert_eq!(resolve("~/x", cwd, home).unwrap(), Path::new("/home/me/x"));
        assert!(resolve("~root/x", cwd, home).is_err());
        assert!(resolve("a.txt", None, home).is_err());
        assert!(resolve("~/x", cwd, None).is_err());
        assert!(resolve("", cwd, home).is_err());
    }

    #[test]
    fn write_part_error_tags_enospc_and_edquot_as_no_space() {
        let part = Path::new("/tmp/part");
        let enospc = write_part_error(part, std::io::Error::from_raw_os_error(libc::ENOSPC));
        assert!(
            enospc.contains("not enough free space"),
            "expected free space tag for ENOSPC, got: {enospc}"
        );
        let edquot = write_part_error(part, std::io::Error::from_raw_os_error(libc::EDQUOT));
        assert!(
            edquot.contains("not enough free space"),
            "expected free space tag for EDQUOT, got: {edquot}"
        );
        let eio = write_part_error(part, std::io::Error::from_raw_os_error(libc::EIO));
        assert!(
            eio.contains("cannot write /tmp/part"),
            "expected generic cannot write error for EIO, got: {eio}"
        );
    }

    #[test]
    fn clean_drop_name_strips_unsafe_format_scalars_while_clean_name_preserves_for_copy() {
        assert_eq!(clean_drop_name("hello\u{200B}world.txt"), "helloworld.txt");
        assert_eq!(clean_drop_name("evil\u{202E}txt.exe"), "eviltxt.exe");
        assert_eq!(clean_drop_name("line\u{2028}sep.txt"), "linesep.txt");
        assert_eq!(clean_drop_name("\u{200B}\u{FEFF}"), "file");
        assert!(crate::shell::try_shell_quote_strict(&clean_drop_name("a\u{200B}b.txt")).is_ok());

        // `copy_dest` (`thurm cp`) uses `clean_name` and must NOT strip format scalars like ZWJ
        // into another existing basename.
        let dir = std::env::temp_dir().join(format!(
            "thurm-copy-dest-zwj-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = copy_dest(dir.to_str().unwrap(), "a\u{200D}b.txt", None).unwrap();
        assert_eq!(dest, dir.join("a\u{200D}b.txt"));
        assert_ne!(dest, dir.join("ab.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_never_unlinks_published_roots_or_replacements_and_removes_readonly_staged_dirs() {
        let base = std::env::temp_dir().join(format!(
            "thurm-rollback-p0-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let (cwd_path, cwd_fd, cwd_dev, cwd_ino) =
            open_writable_cwd(base.to_str().unwrap(), None).unwrap();
        let cwd_fd = Arc::new(cwd_fd);
        let (stage_name, stage_fd, stage_dev, stage_ino) =
            create_private_stage_dir_at(cwd_fd.as_raw_fd()).unwrap();
        let stage_fd = Arc::new(stage_fd);
        let uncreated_dirs = Arc::new(AtomicU64::new(0));

        // Root 0: published folder root where a user replaces a published file at the same name.
        let (pub_dev, pub_ino) = create_staged_root_dir_at(stage_fd.as_raw_fd(), "r0").unwrap();
        let mut pub_dirs = HashMap::new();
        pub_dirs.insert(
            Vec::new(),
            CwdDirEntry {
                dev: pub_dev,
                ino: pub_ino,
                rel_path: Vec::new(),
            },
        );
        let mut pub_by_ino = HashMap::new();
        pub_by_ino.insert((pub_dev, pub_ino), Vec::new());
        let pub_stage = Arc::new(Mutex::new(CwdRootStage {
            stage_name: "r0".into(),
            dev: pub_dev,
            ino: pub_ino,
            dirs_by_path: pub_dirs,
            path_by_inode: pub_by_ino,
            dir_modes: HashMap::new(),
            created_files: Vec::new(),
            published_name: None,
        }));
        let pulse = Pulse::new(Instant::now());
        let sub_fd = ensure_subdir_chain_tracked(
            stage_fd.as_raw_fd(),
            &pub_stage,
            &uncreated_dirs,
            &["sub".to_string()],
            &pulse,
        )
        .unwrap();
        let (part, mut file, fdev, fino) = create_part_at(sub_fd.as_raw_fd()).unwrap();
        file.write_all(b"uploaded").unwrap();
        drop(file);
        publish_new_file_at(sub_fd.as_raw_fd(), &part, sub_fd.as_raw_fd(), "item.txt").unwrap();
        drop(sub_fd);
        pub_stage.lock().created_files.push(CwdCreatedFile {
            rel_path: vec!["sub".to_string(), "item.txt".to_string()],
            dev: fdev,
            ino: fino,
        });
        rename_noreplace_at(
            stage_fd.as_raw_fd(),
            "r0",
            cwd_fd.as_raw_fd(),
            "visible_proj",
        )
        .unwrap();
        pub_stage.lock().published_name = Some("visible_proj".into());
        // Simulate another process replacing `item.txt` at the published name.
        let published_item = base.join("visible_proj/sub/item.txt");
        std::fs::remove_file(&published_item).unwrap();
        std::fs::write(&published_item, b"user-replacement").unwrap();

        // Root 1: published top-level file replaced by another process at the same name.
        let top_file_stage = Arc::new(Mutex::new(CwdFileStage {
            original_name: "top.txt".into(),
            stage_name: "f1".into(),
            staged_id: None,
            published: None,
        }));
        let top_path = base.join("top.txt");
        std::fs::write(&top_path, b"user-top-replacement").unwrap();
        let top_meta = std::fs::metadata(&top_path).unwrap();
        top_file_stage.lock().published = Some(CreatedFile {
            name: "top.txt".into(),
            dev: top_meta.dev(),
            ino: top_meta.ino(),
        });

        // Root 2: UNPUBLISHED staged folder with read-only (`0o555`) nonempty subdirectory.
        let (unpub_dev, unpub_ino) = create_staged_root_dir_at(stage_fd.as_raw_fd(), "r2").unwrap();
        let mut unpub_dirs = HashMap::new();
        unpub_dirs.insert(
            Vec::new(),
            CwdDirEntry {
                dev: unpub_dev,
                ino: unpub_ino,
                rel_path: Vec::new(),
            },
        );
        let mut unpub_by_ino = HashMap::new();
        unpub_by_ino.insert((unpub_dev, unpub_ino), Vec::new());
        let unpub_stage = Arc::new(Mutex::new(CwdRootStage {
            stage_name: "r2".into(),
            dev: unpub_dev,
            ino: unpub_ino,
            dirs_by_path: unpub_dirs,
            path_by_inode: unpub_by_ino,
            dir_modes: HashMap::new(),
            created_files: Vec::new(),
            published_name: None,
        }));
        let ro_fd = ensure_subdir_chain_tracked(
            stage_fd.as_raw_fd(),
            &unpub_stage,
            &uncreated_dirs,
            &["readonly".to_string()],
            &pulse,
        )
        .unwrap();
        let (ro_part, mut ro_file, ro_fdev, ro_fino) = create_part_at(ro_fd.as_raw_fd()).unwrap();
        ro_file.write_all(b"staged-secret").unwrap();
        drop(ro_file);
        publish_new_file_at(ro_fd.as_raw_fd(), &ro_part, ro_fd.as_raw_fd(), "secret.txt").unwrap();
        unpub_stage.lock().created_files.push(CwdCreatedFile {
            rel_path: vec!["readonly".to_string(), "secret.txt".to_string()],
            dev: ro_fdev,
            ino: ro_fino,
        });
        // Lock down the staged subdirectory to read-only `0o555` before cleanup.
        assert_eq!(unsafe { libc::fchmod(ro_fd.as_raw_fd(), 0o555) }, 0);
        drop(ro_fd);

        let mut roots = BTreeMap::new();
        roots.insert(
            0,
            CwdRoot::Dir {
                original_name: "visible_proj".into(),
                stage: pub_stage,
            },
        );
        roots.insert(1, CwdRoot::File(top_file_stage));
        roots.insert(
            2,
            CwdRoot::Dir {
                original_name: "unpublished".into(),
                stage: unpub_stage,
            },
        );
        let stage_path = base.join(&stage_name);
        let dest = BatchDest::PaneCwd {
            dir: cwd_path,
            dir_fd: cwd_fd,
            cwd_dev,
            cwd_ino,
            stage_name,
            stage_fd,
            stage_dev,
            stage_ino,
            roots,
            reserved_dirs: HashSet::new(),
            uncreated_dirs,
            dir_rename_probed: true,
            total_bytes: 0,
        };

        dest.cleanup();
        // Published roots (and any replacement files at published names) MUST stay untouched.
        assert_eq!(std::fs::read(&published_item).unwrap(), b"user-replacement");
        assert_eq!(std::fs::read(&top_path).unwrap(), b"user-top-replacement");
        // Unpublished read-only staged root and private stage directory MUST be completely gone.
        assert!(
            !stage_path.exists(),
            "private staging directory and read-only unpublished root must be cleaned up"
        );
        // Partial publication error formatter clearly reports which roots remain published.
        let msg = format_partial_publish_error(
            "cannot publish folder second: ENOSPC".into(),
            &["visible_proj".into(), "top.txt".into()],
        );
        assert!(msg.contains("visible_proj"), "{msg}");
        assert!(msg.contains("top.txt"), "{msg}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_writable_cwd_refuses_identity_mismatch_without_fallback() {
        let base = std::env::temp_dir().join(format!(
            "thurm-cwd-id-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let real_dir = base.join("real");
        let decoy_dir = base.join("real (deleted)");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::create_dir_all(&decoy_dir).unwrap();
        let real_meta = std::fs::metadata(&real_dir).unwrap();
        let real_id = (real_meta.dev(), real_meta.ino());

        // Matching identity succeeds.
        assert!(open_writable_cwd(real_dir.to_str().unwrap(), Some(real_id)).is_ok());
        // Opening a different writable directory (like a decoy `real (deleted)`) with `real_id`
        // MUST fail closed.
        let err = open_writable_cwd(decoy_dir.to_str().unwrap(), Some(real_id)).unwrap_err();
        assert!(
            err.contains("no longer reachable"),
            "expected identity mismatch error, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn statvfs_free_files_distinguishes_unreported_btrfs_pool_from_exhausted_pool() {
        let mut btrfs_like: libc::statvfs = unsafe { std::mem::zeroed() };
        btrfs_like.f_files = 0;
        btrfs_like.f_ffree = 0;
        btrfs_like.f_favail = 0;
        assert_eq!(statvfs_free_files(&btrfs_like), None);

        let mut exhausted: libc::statvfs = unsafe { std::mem::zeroed() };
        exhausted.f_files = 100_000;
        exhausted.f_ffree = 0;
        exhausted.f_favail = 0;
        assert_eq!(statvfs_free_files(&exhausted), Some(0));

        let mut healthy: libc::statvfs = unsafe { std::mem::zeroed() };
        healthy.f_files = 100_000;
        healthy.f_ffree = 50_000;
        healthy.f_favail = 45_000;
        assert_eq!(statvfs_free_files(&healthy), Some(45_000));
    }

    #[test]
    fn probe_dir_rename_noreplace_cleans_up_on_success_and_unsupported_error() {
        let base = std::env::temp_dir().join(format!(
            "thurm-probe-rename-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let (_, cwd_fd, _, _) = open_writable_cwd(base.to_str().unwrap(), None).unwrap();
        let (stage_name, stage_fd, _, _) = create_private_stage_dir_at(cwd_fd.as_raw_fd()).unwrap();
        let stage_path = base.join(&stage_name);

        // Real filesystem probe succeeds and leaves no probe entries behind.
        probe_dir_rename_noreplace_at(stage_fd.as_raw_fd()).unwrap();
        assert_eq!(std::fs::read_dir(&stage_path).unwrap().count(), 0);

        // Simulated Linux NFS `EINVAL` returns a clear filesystem-specific error and cleans up.
        for code in [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP] {
            let err = probe_dir_rename_noreplace_with(stage_fd.as_raw_fd(), |_, _, _, _| {
                Err(std::io::Error::from_raw_os_error(code))
            })
            .unwrap_err();
            assert!(
                err.contains("does not support atomic exclusive folder publication"),
                "unexpected error for errno {code}: {err}"
            );
            assert_eq!(
                std::fs::read_dir(&stage_path).unwrap().count(),
                0,
                "probe entries leaked after errno {code}"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pending_on_fs_tracks_uncreated_dirs_and_pending_file_inodes_across_writing() {
        let epoch = Instant::now();
        let make_slot = |size: u64, written: u64, inode_pending: bool, is_dir: bool, state: SlotState| Slot {
            target: SlotTarget::Drops {
                path: PathBuf::from("/tmp/x"),
            },
            size,
            is_dir,
            written: Arc::new(AtomicU64::new(written)),
            pending_file_inode: Arc::new(AtomicBool::new(inode_pending)),
            state,
            reserved: Instant::now(),
        };
        let mut batches = HashMap::new();
        // Batch 1 on mount 100 (Drops): 8192 bytes, file created, 4096 written -> 4096 remaining, 0 inodes.
        let mut files1 = BTreeMap::new();
        files1.insert(0, make_slot(8192, 4096, false, false, SlotState::Writing));
        batches.insert(
            1,
            Batch {
                pane: 1,
                client: 1,
                id: None,
                fs_id: 100,
                dest: BatchDest::Drops {
                    dir: PathBuf::from("/tmp/d1"),
                },
                count: 1,
                files: files1,
                names: HashSet::new(),
                phase: BatchPhase::Receiving,
                abort_reason: None,
                outcome: None,
                pulse: Pulse::new(epoch),
                writers: Vec::new(),
            },
        );
        // Batch 2 on mount 100 (Reserved): 4096 bytes, 1 pending file inode.
        let mut files2 = BTreeMap::new();
        files2.insert(0, make_slot(4096, 0, true, false, SlotState::Reserved));
        batches.insert(
            2,
            Batch {
                pane: 2,
                client: 1,
                id: None,
                fs_id: 100,
                dest: BatchDest::Drops {
                    dir: PathBuf::from("/tmp/d2"),
                },
                count: 1,
                files: files2,
                names: HashSet::new(),
                phase: BatchPhase::Receiving,
                abort_reason: None,
                outcome: None,
                pulse: Pulse::new(epoch),
                writers: Vec::new(),
            },
        );
        // Batch 3 on mount 100 (PaneCwd): Writing dir slot waiting for End with 3 uncreated dirs +
        // a Writing file slot whose openat has not run yet (size 4096).
        let base = std::env::temp_dir().join(format!("thurm-pending-fs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let (cwd_path, cwd_fd, cwd_dev, cwd_ino) =
            open_writable_cwd(base.to_str().unwrap(), None).unwrap();
        let cwd_fd = Arc::new(cwd_fd);
        let (stage_name, stage_fd, stage_dev, stage_ino) =
            create_private_stage_dir_at(cwd_fd.as_raw_fd()).unwrap();
        let uncreated = Arc::new(AtomicU64::new(3));
        let mut files3 = BTreeMap::new();
        files3.insert(0, make_slot(0, 0, false, true, SlotState::Writing));
        files3.insert(1, make_slot(4096, 0, true, false, SlotState::Writing));
        batches.insert(
            3,
            Batch {
                pane: 3,
                client: 1,
                id: None,
                fs_id: 100,
                dest: BatchDest::PaneCwd {
                    dir: cwd_path,
                    dir_fd: cwd_fd,
                    cwd_dev,
                    cwd_ino,
                    stage_name,
                    stage_fd: Arc::new(stage_fd),
                    stage_dev,
                    stage_ino,
                    roots: BTreeMap::new(),
                    reserved_dirs: HashSet::new(),
                    uncreated_dirs: uncreated.clone(),
                    dir_rename_probed: true,
                    total_bytes: 4096,
                },
                count: 2,
                files: files3,
                names: HashSet::new(),
                phase: BatchPhase::Receiving,
                abort_reason: None,
                outcome: None,
                pulse: Pulse::new(epoch),
                writers: Vec::new(),
            },
        );
        // Batch 4 on independent mount 200: 1_000_000 bytes, must not affect mount 100.
        let mut files4 = BTreeMap::new();
        files4.insert(0, make_slot(1_000_000, 0, true, false, SlotState::Reserved));
        batches.insert(
            4,
            Batch {
                pane: 4,
                client: 1,
                id: None,
                fs_id: 200,
                dest: BatchDest::Drops {
                    dir: PathBuf::from("/tmp/d4"),
                },
                count: 1,
                files: files4,
                names: HashSet::new(),
                phase: BatchPhase::Receiving,
                abort_reason: None,
                outcome: None,
                pulse: Pulse::new(epoch),
                writers: Vec::new(),
            },
        );

        let (bytes_100, inodes_100) = pending_on_fs(&batches, 100);
        // Batch 1: charge(4096), 0 inodes. Batch 2: charge(4096), 1 inode.
        // Batch 3: 3 * block() + charge(4096), 3 + 1 = 4 inodes.
        assert_eq!(
            bytes_100,
            charge(4096) + charge(4096) + 3 * block() + charge(4096)
        );
        assert_eq!(inodes_100, 5);

        // Once 2 dirs are created on disk, only 1 dir remains reserved.
        uncreated.store(1, Ordering::Relaxed);
        let (bytes_after, inodes_after) = pending_on_fs(&batches, 100);
        assert_eq!(bytes_after, bytes_100 - 2 * block());
        assert_eq!(inodes_after, 3);

        let (bytes_200, inodes_200) = pending_on_fs(&batches, 200);
        assert_eq!(bytes_200, charge(1_000_000));
        assert_eq!(inodes_200, 1);

        let (bytes_300, inodes_300) = pending_on_fs(&batches, 300);
        assert_eq!((bytes_300, inodes_300), (0, 0));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ensure_subdir_chain_tracked_rejects_case_colliding_directories() {
        let base = std::env::temp_dir().join(format!(
            "thurm-case-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let (_, cwd_fd, _, _) = open_writable_cwd(base.to_str().unwrap(), None).unwrap();
        let (_, stage_fd, _, _) = create_private_stage_dir_at(cwd_fd.as_raw_fd()).unwrap();
        let (root_dev, root_ino) = create_staged_root_dir_at(stage_fd.as_raw_fd(), "r0").unwrap();
        let mut dirs_by_path = HashMap::new();
        dirs_by_path.insert(
            Vec::new(),
            CwdDirEntry {
                dev: root_dev,
                ino: root_ino,
                rel_path: Vec::new(),
            },
        );
        let mut path_by_inode = HashMap::new();
        path_by_inode.insert((root_dev, root_ino), Vec::new());
        let root_stage = Mutex::new(CwdRootStage {
            stage_name: "r0".into(),
            dev: root_dev,
            ino: root_ino,
            dirs_by_path,
            path_by_inode,
            dir_modes: HashMap::new(),
            created_files: Vec::new(),
            published_name: None,
        });
        let uncreated_dirs = AtomicU64::new(1);

        let pulse = Pulse::new(Instant::now());
        let first = ensure_subdir_chain_tracked(
            stage_fd.as_raw_fd(),
            &root_stage,
            &uncreated_dirs,
            &["Data".to_string()],
            &pulse,
        )
        .unwrap();
        assert_eq!(uncreated_dirs.load(Ordering::Relaxed), 0);
        // Same exact path is idempotent and returns a descriptor to the same inode.
        let same = ensure_subdir_chain_tracked(
            stage_fd.as_raw_fd(),
            &root_stage,
            &uncreated_dirs,
            &["Data".to_string()],
            &pulse,
        )
        .unwrap();
        let mut st1: libc::stat = unsafe { std::mem::zeroed() };
        let mut st2: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(first.as_raw_fd(), &mut st1) }, 0);
        assert_eq!(unsafe { libc::fstat(same.as_raw_fd(), &mut st2) }, 0);
        assert_eq!((st1.st_dev, st1.st_ino), (st2.st_dev, st2.st_ino));
        drop(first);
        drop(same);

        // Check whether the host filesystem is case-insensitive; if so, `data` MUST fail with a
        // conflicting directory error instead of silently merging into `Data`.
        let is_case_insensitive = std::fs::metadata(base.join(".thurm-upload-probe-upper")).is_err()
            && {
                let probe = base.join("CaseProbeDir");
                let _ = std::fs::create_dir(&probe);
                let ci = base.join("caseprobedir").exists();
                let _ = std::fs::remove_dir(&probe);
                ci
            };
        if is_case_insensitive {
            let err = ensure_subdir_chain_tracked(
                stage_fd.as_raw_fd(),
                &root_stage,
                &uncreated_dirs,
                &["data".to_string()],
                &pulse,
            )
            .unwrap_err();
            assert!(
                err.contains("conflicting directory names"),
                "expected case-collision error on case-insensitive FS, got: {err}"
            );
        } else {
            // Even on case-sensitive Linux, verify that an already-present colliding inode under
            // a different source path is rejected rather than merged.
            let mut st = root_stage.lock();
            let data_entry = st.dirs_by_path.get(&vec!["Data".to_string()]).unwrap();
            let (dev, ino) = (data_entry.dev, data_entry.ino);
            st.path_by_inode
                .insert((dev, ino), vec!["Other".to_string()]);
            st.dirs_by_path.remove(&vec!["Data".to_string()]);
            drop(st);
            let err = ensure_subdir_chain_tracked(
                stage_fd.as_raw_fd(),
                &root_stage,
                &uncreated_dirs,
                &["Data".to_string()],
                &pulse,
            )
            .unwrap_err();
            assert!(
                err.contains("conflicting directory names"),
                "expected conflicting directory error, got: {err}"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pending_on_fs_keeps_uncreated_dirs_until_cancelled_writers_finish() {
        let base = std::env::temp_dir().join(format!(
            "thurm-pending-cancelled-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let (cwd_path, cwd_fd, cwd_dev, cwd_ino) =
            open_writable_cwd(base.to_str().unwrap(), None).unwrap();
        let (stage_name, stage_fd, stage_dev, stage_ino) =
            create_private_stage_dir_at(cwd_fd.as_raw_fd()).unwrap();
        let (writer_a, _writer_b) = std::os::unix::net::UnixStream::pair().unwrap();

        let uncreated_dirs = Arc::new(AtomicU64::new(3));
        let mut batches = HashMap::new();
        batches.insert(
            1,
            Batch {
                pane: 1,
                client: 1,
                id: Some("cancelled-dir-batch".into()),
                fs_id: cwd_dev,
                dest: BatchDest::PaneCwd {
                    dir: cwd_path,
                    dir_fd: Arc::new(cwd_fd),
                    cwd_dev,
                    cwd_ino,
                    stage_name,
                    stage_fd: Arc::new(stage_fd),
                    stage_dev,
                    stage_ino,
                    roots: BTreeMap::new(),
                    reserved_dirs: HashSet::new(),
                    uncreated_dirs: uncreated_dirs.clone(),
                    dir_rename_probed: true,
                    total_bytes: 0,
                },
                count: 1,
                files: BTreeMap::new(),
                names: HashSet::new(),
                phase: BatchPhase::Receiving,
                abort_reason: None,
                // Cancelled (`waiting() == false`), but a writer stream is still active.
                outcome: Some(Err("the upload was cancelled".into())),
                pulse: Pulse::new(Instant::now()),
                writers: vec![(0, DaemonStream::Unix(writer_a))],
            },
        );

        let (bytes, inodes) = pending_on_fs(&batches, cwd_dev);
        assert_eq!(
            (bytes, inodes),
            (3 * block(), 3),
            "uncreated_dirs must stay reserved while a cancelled writer is still active"
        );

        // Once all cancelled writers exit (`writer_done`), `busy()` becomes false and
        // reservations are released.
        batches.get_mut(&1).unwrap().writers.clear();
        let (bytes_after, inodes_after) = pending_on_fs(&batches, cwd_dev);
        assert_eq!((bytes_after, inodes_after), (0, 0));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn format_partial_publish_error_fits_256_max_length_names_within_stream_frame() {
        let names: Vec<String> = (0..256)
            .map(|i| {
                let prefix = format!("entry-{i:03}-");
                format!("{prefix}{}", "a".repeat(255 - prefix.len()))
            })
            .collect();
        assert!(names.iter().all(|n| n.len() == 255));

        let msg = format_partial_publish_error("This terminal has closed.".into(), &names);
        assert!(msg.starts_with("This terminal has closed."));
        assert!(msg.contains("256 already published in working directory"));
        assert!(msg.contains("entry-000-"));
        assert!(msg.contains(" more)"), "expected omitted-count note: {msg}");

        let frame = StreamFrame::Close(StreamClose::Internal(msg.clone()));
        let mut wire = Vec::new();
        stream::write_frame(&mut wire, &frame)
            .expect("partial-publish close frame must fit within stream::MAX_FRAME");
        let mut cursor = wire.as_slice();
        let decoded = stream::read_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded, frame);
    }
}
