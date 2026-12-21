//! Full-pane Lua plugin blocks registry with bounded capacity, atomic state persistence,
//! and reload/restart restoration.
//!
//! Locking discipline:
//! - Lock order when persisting: `Ext::blocks_save_lock` -> `Ext::blocks`.
//! - Never perform disk I/O while holding `Ext::blocks`.
//! - Never acquire `Daemon::clients` or `Daemon::panes` while holding `Ext::blocks`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thurm_proto::PaneId;
use thurm_proto::ext::{
    BLOCK_MAX_ARGS_BYTES, BLOCK_MAX_OPEN_PER_PLUGIN, BLOCK_MAX_OPEN_TOTAL,
    BLOCK_MAX_SAVED_STATE_BYTES, BLOCK_MAX_TYPES_PER_PLUGIN, BlockClosedNotice, BlockEventParams,
    BlockInfo, BlockInvokeClose, BlockInvokeEvent, BlockInvokeInit, BlockInvokeKey, BlockKeyParams,
    BlockOpenParams, BlockRenderParams, BlockStateSaveParams, BlockTypeDef, BlockTypeInfo,
    BlockTypesChangedNotice, WIDGET_MAX_TITLE_BYTES, validate_block_event_params,
    validate_block_key_params, validate_block_open_params, validate_block_render_params,
    validate_block_state_save_params, validate_block_type_def, validate_widget_icon,
    validate_widget_id, validate_widget_text,
};

use super::widgets::{TokenBucket, json_exceeds_bytes};

const BLOCKS_FILE: &str = "blocks.json";
/// Per-entry JSON metadata/escaping headroom above `saved` and `args`.
const BLOCK_PERSISTED_OVERHEAD_BYTES: usize = 4096;
/// Maximum persisted snapshot size: guaranteed to hold `BLOCK_MAX_OPEN_TOTAL` max-size entries.
const MAX_BLOCKS_FILE_BYTES: u64 = 64
    + (BLOCK_MAX_OPEN_TOTAL
        * (BLOCK_MAX_SAVED_STATE_BYTES + BLOCK_MAX_ARGS_BYTES + BLOCK_PERSISTED_OVERHEAD_BYTES))
        as u64;
static NEXT_BLOCK_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedBlock {
    id: String,
    plugin: String,
    kind: String,
    title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pane: Option<PaneId>,
    #[serde(default)]
    args: Value,
    #[serde(default)]
    saved: Value,
}

#[derive(Serialize, Deserialize, Default)]
struct PersistedBlocksFile {
    #[serde(default)]
    blocks: Vec<PersistedBlock>,
}

/// Maximum interactions buffered while a `defer_input` block finishes startup `init`.
pub(super) const BLOCK_MAX_PENDING_INPUTS: usize = 64;

/// Maximum forwarded interactions awaiting consumption acknowledgment from a `defer_input` owner.
/// Matches `BLOCK_MAX_PENDING_INTERACTIONS` in `prelude.lua`.
pub(super) const BLOCK_MAX_IN_FLIGHT_INPUTS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WriteFinish {
    /// Snapshot renamed and directory `fsync` succeeded.
    Synced,
    /// Snapshot renamed (live on disk) but directory `fsync` failed; retry durability later.
    RenamedNeedsSync,
    /// Failed before rename; previous `blocks.json` remains intact.
    FailedBeforeRename,
}

#[derive(Debug)]
pub(super) enum WriteBlocksError {
    /// Failed before `renameat`; the previous `blocks.json` remains intact on disk.
    PreRename(io::Error),
    /// `renameat` succeeded (new snapshot is live), but `fsync(dir_fd)` failed.
    PostRenameSync(io::Error),
}

impl std::fmt::Display for WriteBlocksError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PreRename(e) => write!(f, "{e}"),
            Self::PostRenameSync(e) => write!(f, "directory sync after rename failed: {e}"),
        }
    }
}

enum PendingBlockInput {
    Event(BlockInvokeEvent),
    Key(BlockInvokeKey),
}

pub(super) enum PendingBlockDispatch {
    Event(BlockInvokeEvent),
    Key(BlockInvokeKey),
}

pub(super) enum DispatchOutcome<T> {
    SendNow(T),
    Queued,
}

struct BlockTypeRecord {
    owner_client_id: u64,
    persistable: bool,
    defer_input: bool,
    info: BlockTypeInfo,
}

struct BlockRecord {
    owner_client_id: u64,
    generation: u64,
    persistable: bool,
    ready: bool,
    track_in_flight: bool,
    in_flight_inputs: usize,
    pending_inputs: VecDeque<PendingBlockInput>,
    info: BlockInfo,
    args: Value,
    saved: Value,
}

pub(super) struct OpenedBlock {
    pub(super) info: BlockInfo,
    pub(super) owner_client_id: u64,
    pub(super) init: BlockInvokeInit,
    /// `false` when `blocks.open` matched an already-live block (must not re-send `init`).
    pub(super) newly_opened: bool,
    pub(super) split: Option<String>,
    pub(super) background: bool,
}

pub(super) struct ClosedBlock {
    pub(super) owner_client_id: u64,
    pub(super) notice: BlockClosedNotice,
    pub(super) invoke: BlockInvokeClose,
}

pub(super) struct DispatchedBlockEvent {
    pub(super) owner_client_id: u64,
    pub(super) invoke: BlockInvokeEvent,
}

pub(super) struct DispatchedBlockKey {
    pub(super) owner_client_id: u64,
    pub(super) invoke: BlockInvokeKey,
}

pub(super) struct ClientGoneBlocks {
    pub(super) types_changed: Option<BlockTypesChangedNotice>,
    pub(super) closed: Vec<BlockClosedNotice>,
    /// Retained persisted blocks whose owning plugin stopped; UI marks disconnected without
    /// deleting layout placement or saved state.
    pub(super) disconnected: Vec<BlockClosedNotice>,
    pub(super) persist_needed: bool,
}

type PersistedBlockKey = (String, String);

#[derive(Default)]
pub(super) struct BlockRegistry {
    types: HashMap<(u64, String), BlockTypeRecord>,
    blocks: BTreeMap<String, BlockRecord>,
    /// Keyed by `(plugin, id)` so one plugin can never overwrite another plugin's persisted state.
    persisted: BTreeMap<(String, String), PersistedBlock>,
    /// Keys last confirmed written to `blocks.json` on disk (loaded at startup or after a
    /// successful `write_blocks_file` rename). Ensures closing a block that hit disk always
    /// rewrites the snapshot, including after a prior failed persist.
    on_disk: BTreeSet<(String, String)>,
    /// Keys included in an in-flight snapshot captured under `blocks_save_lock` whose disk write
    /// has not finished yet. Closing any key here still requests a rewrite after the write ends.
    pending_on_disk: Option<BTreeSet<(String, String)>>,
    /// Set when `renameat` succeeded (new snapshot is live on disk) but the subsequent directory
    /// `fsync` failed. Stays true until a later snapshot write completes its directory sync, so
    /// retrying a close can still re-attempt durability even after the block is gone from memory
    /// and `on_disk`.
    dir_sync_dirty: bool,
    /// Rate limit budget for lifecycle mutations (`define`, `undefine`, `open`, `close`, `render`,
    /// `save_state`). Kept separate from interaction traffic so key repeat cannot block closing.
    rate_limits: HashMap<u64, TokenBucket>,
    /// Separate per-client rate limit budget for `dispatch_key` and `dispatch_event`.
    interaction_rate_limits: HashMap<u64, TokenBucket>,
    seq: u64,
    generation_seq: u64,
}

impl BlockRegistry {
    pub(super) fn load_from_dir(state_dir: &Path) -> Self {
        let mut reg = Self::default();
        if let Some(raw) = read_blocks_file_safe(state_dir, MAX_BLOCKS_FILE_BYTES) {
            match serde_json::from_slice::<PersistedBlocksFile>(&raw) {
                Ok(file) => {
                    for entry in file.blocks {
                        if reg.persisted.len() >= BLOCK_MAX_OPEN_TOTAL {
                            break;
                        }
                        if !valid_persisted_entry(&entry) {
                            continue;
                        }
                        let key = (entry.plugin.clone(), entry.id.clone());
                        reg.on_disk.insert(key.clone());
                        reg.persisted.insert(key, entry);
                    }
                }
                Err(e) => {
                    log::warn!("ignoring unreadable {}/{BLOCKS_FILE}: {e}", state_dir.display());
                }
            }
        }
        reg
    }

    fn take_rate_token(&mut self, client_id: u64, now: Instant) -> Result<(), String> {
        let bucket = self
            .rate_limits
            .entry(client_id)
            .or_insert_with(|| TokenBucket::new(now));
        bucket
            .take(now)
            .map_err(|_| "block update rate limit exceeded".into())
    }

    fn take_interaction_rate_token(&mut self, client_id: u64, now: Instant) -> Result<(), String> {
        let bucket = self
            .interaction_rate_limits
            .entry(client_id)
            .or_insert_with(|| TokenBucket::new(now));
        bucket
            .take(now)
            .map_err(|_| "block interaction rate limit exceeded".into())
    }

    fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.seq
    }

    fn next_generation(&mut self) -> u64 {
        self.generation_seq = self.generation_seq.saturating_add(1);
        self.generation_seq
    }

    pub(super) fn snapshot_persisted(&self) -> Result<(Vec<u8>, BTreeSet<PersistedBlockKey>), String> {
        let mut map: BTreeMap<(String, String), PersistedBlock> = self.persisted.clone();
        for rec in self.blocks.values() {
            if !rec.persistable {
                continue;
            }
            let key = (rec.info.plugin.clone(), rec.info.id.clone());
            if let Some(existing) = map.get_mut(&key) {
                existing.title = rec.info.title.clone();
                existing.icon = rec.info.icon.clone();
                existing.pane = rec.info.pane;
                existing.args = rec.args.clone();
                existing.saved = rec.saved.clone();
            } else if map.len() < BLOCK_MAX_OPEN_TOTAL {
                map.insert(
                    key,
                    PersistedBlock {
                        id: rec.info.id.clone(),
                        plugin: rec.info.plugin.clone(),
                        kind: rec.info.kind.clone(),
                        title: rec.info.title.clone(),
                        icon: rec.info.icon.clone(),
                        pane: rec.info.pane,
                        args: rec.args.clone(),
                        saved: rec.saved.clone(),
                    },
                );
            }
        }
        let mut entries: Vec<PersistedBlock> = map.into_values().collect();
        entries.sort_by(|a, b| a.plugin.cmp(&b.plugin).then_with(|| a.id.cmp(&b.id)));
        entries.truncate(BLOCK_MAX_OPEN_TOTAL);
        let keys: BTreeSet<(String, String)> = entries
            .iter()
            .map(|e| (e.plugin.clone(), e.id.clone()))
            .collect();
        let bytes = serde_json::to_vec(&PersistedBlocksFile { blocks: entries })
            .map_err(|e| e.to_string())?;
        if (bytes.len() as u64) > MAX_BLOCKS_FILE_BYTES {
            return Err(format!(
                "persisted blocks snapshot exceeds maximum of {MAX_BLOCKS_FILE_BYTES} bytes"
            ));
        }
        Ok((bytes, keys))
    }

    pub(super) fn snapshot_persisted_for_write(
        &mut self,
    ) -> Result<(Vec<u8>, BTreeSet<PersistedBlockKey>), String> {
        let (bytes, keys) = self.snapshot_persisted()?;
        self.pending_on_disk = Some(keys.clone());
        Ok((bytes, keys))
    }

    pub(super) fn finish_persisted_write(
        &mut self,
        keys: BTreeSet<(String, String)>,
        outcome: WriteFinish,
    ) {
        self.pending_on_disk = None;
        match outcome {
            WriteFinish::Synced => {
                self.on_disk = keys;
                self.dir_sync_dirty = false;
            }
            WriteFinish::RenamedNeedsSync => {
                self.on_disk = keys;
                self.dir_sync_dirty = true;
            }
            WriteFinish::FailedBeforeRename => {}
        }
    }

    #[cfg(test)]
    pub(super) fn dir_sync_dirty(&self) -> bool {
        self.dir_sync_dirty
    }

    #[cfg(test)]
    pub(super) fn mark_persisted_on_disk(&mut self, keys: BTreeSet<(String, String)>) {
        self.pending_on_disk = None;
        self.on_disk = keys;
        self.dir_sync_dirty = false;
    }

    fn key_on_or_pending_disk(&self, key: &PersistedBlockKey) -> bool {
        self.on_disk.contains(key)
            || self
                .pending_on_disk
                .as_ref()
                .is_some_and(|pending| pending.contains(key))
    }

    fn id_on_or_pending_disk(&self, id: &str) -> bool {
        self.on_disk.iter().any(|(_, pid)| pid == id)
            || self
                .pending_on_disk
                .as_ref()
                .is_some_and(|pending| pending.iter().any(|(_, pid)| pid == id))
    }

    fn has_stale_disk_entry_for_id(&self, id: &str) -> bool {
        self.on_disk
            .iter()
            .any(|k| k.1 == id && !self.persisted.contains_key(k))
            || self.pending_on_disk.as_ref().is_some_and(|pending| {
                pending
                    .iter()
                    .any(|k| k.1 == id && !self.persisted.contains_key(k))
            })
    }

    #[cfg(test)]
    pub(super) fn encode_persisted(&self) -> Result<Vec<u8>, String> {
        self.snapshot_persisted().map(|(bytes, _)| bytes)
    }

    pub(super) fn define_type(
        &mut self,
        client_id: u64,
        plugin: String,
        def: BlockTypeDef,
        persistable: bool,
        now: Instant,
    ) -> Result<(BlockTypesChangedNotice, Vec<OpenedBlock>), String> {
        validate_block_type_def(&def)?;
        self.take_rate_token(client_id, now)?;
        let key = (client_id, def.id.clone());
        if !self.types.contains_key(&key) {
            let count = self.types.keys().filter(|(cid, _)| *cid == client_id).count();
            if count >= BLOCK_MAX_TYPES_PER_PLUGIN {
                return Err(format!(
                    "plugin block type limit exceeded (max {BLOCK_MAX_TYPES_PER_PLUGIN})"
                ));
            }
        }
        let defer_input = def.defer_input;
        let info = BlockTypeInfo {
            plugin: plugin.clone(),
            id: def.id.clone(),
            title: def.title,
            icon: def.icon,
            description: def.description,
        };
        self.types.insert(
            key,
            BlockTypeRecord {
                owner_client_id: client_id,
                persistable,
                defer_input,
                info,
            },
        );
        let seq = self.next_seq();
        let notice = BlockTypesChangedNotice {
            seq,
            plugin: Some(plugin.clone()),
        };

        // Restore any persisted blocks matching (plugin, kind) that are not already live.
        // Non-persistable callers (one-shot scripts, ad-hoc socket clients) never restore.
        let to_restore: Vec<PersistedBlock> = if persistable {
            self.persisted
                .values()
                .filter(|p| {
                    p.plugin == plugin && p.kind == def.id && !self.blocks.contains_key(&p.id)
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let mut restored = Vec::new();
        for p in to_restore {
            if self.blocks.len() >= BLOCK_MAX_OPEN_TOTAL {
                break;
            }
            let open_for_plugin = self
                .blocks
                .values()
                .filter(|b| b.owner_client_id == client_id)
                .count();
            if open_for_plugin >= BLOCK_MAX_OPEN_PER_PLUGIN {
                break;
            }
            let seq = self.next_seq();
            let generation = self.next_generation();
            let binfo = BlockInfo {
                id: p.id.clone(),
                plugin: p.plugin.clone(),
                kind: p.kind.clone(),
                title: p.title.clone(),
                icon: p.icon.clone(),
                pane: p.pane,
                nodes: Vec::new(),
                dock: Vec::new(),
                has_rendered: false,
                initializing: defer_input,
                init_failed: false,
                init_error: None,
                updated_seq: seq,
            };
            let init = BlockInvokeInit {
                id: p.id.clone(),
                plugin: p.plugin.clone(),
                kind: p.kind.clone(),
                pane: p.pane,
                args: p.args.clone(),
                saved: p.saved.clone(),
                generation,
            };
            self.blocks.insert(
                p.id.clone(),
                BlockRecord {
                    owner_client_id: client_id,
                    generation,
                    persistable: true,
                    ready: !defer_input,
                    track_in_flight: defer_input,
                    in_flight_inputs: 0,
                    pending_inputs: VecDeque::new(),
                    info: binfo.clone(),
                    args: p.args,
                    saved: p.saved,
                },
            );
            restored.push(OpenedBlock {
                info: binfo,
                owner_client_id: client_id,
                init,
                newly_opened: true,
                split: None,
                background: false,
            });
        }

        Ok((notice, restored))
    }

    pub(super) fn undefine_type(
        &mut self,
        client_id: u64,
        plugin: String,
        id: &str,
        now: Instant,
    ) -> Result<Option<(BlockTypesChangedNotice, Vec<ClosedBlock>)>, String> {
        validate_widget_id(id)?;
        self.take_rate_token(client_id, now)?;
        if self.types.remove(&(client_id, id.to_owned())).is_none() {
            return Ok(None);
        }
        let mut closed = Vec::new();
        let to_close: Vec<String> = self
            .blocks
            .iter()
            .filter(|(_, rec)| rec.owner_client_id == client_id && rec.info.kind == id)
            .map(|(bid, _)| bid.clone())
            .collect();
        for bid in to_close {
            if let Some(rec) = self.blocks.remove(&bid) {
                let seq = self.next_seq();
                closed.push(ClosedBlock {
                    owner_client_id: rec.owner_client_id,
                    notice: BlockClosedNotice {
                        id: rec.info.id.clone(),
                        plugin: rec.info.plugin,
                        kind: rec.info.kind.clone(),
                        seq,
                    },
                    invoke: BlockInvokeClose {
                        id: rec.info.id,
                        kind: rec.info.kind,
                    },
                });
            }
        }
        let seq = self.next_seq();
        Ok(Some((
            BlockTypesChangedNotice {
                seq,
                plugin: Some(plugin),
            },
            closed,
        )))
    }

    pub(super) fn list_types(&self) -> Vec<BlockTypeInfo> {
        let mut out: Vec<BlockTypeInfo> = self.types.values().map(|r| r.info.clone()).collect();
        out.sort_by(|a, b| a.plugin.cmp(&b.plugin).then_with(|| a.id.cmp(&b.id)));
        out
    }

    pub(super) fn list_blocks(&self) -> Vec<BlockInfo> {
        self.blocks.values().map(|r| r.info.clone()).collect()
    }

    pub(super) fn open_block(
        &mut self,
        caller_client_id: u64,
        params: BlockOpenParams,
        now: Instant,
    ) -> Result<OpenedBlock, String> {
        validate_block_open_params(&params)?;
        self.take_rate_token(caller_client_id, now)?;

        let mut matches: Vec<&BlockTypeRecord> = self
            .types
            .values()
            .filter(|r| {
                r.info.id == params.kind
                    && match params.plugin.as_deref() {
                        Some(p) => r.info.plugin == p,
                        None => true,
                    }
            })
            .collect();
        matches.sort_by(|a, b| {
            a.info
                .plugin
                .cmp(&b.info.plugin)
                .then_with(|| a.info.id.cmp(&b.info.id))
        });
        let type_rec = match matches.as_slice() {
            [] => return Err(format!("unknown block type {:?}", params.kind)),
            [only] => *only,
            _ => {
                return Err(format!(
                    "ambiguous block type {:?}; specify plugin explicitly",
                    params.kind
                ));
            }
        };

        let owner_client_id = type_rec.owner_client_id;
        let persistable = type_rec.persistable;
        let defer_input = type_rec.defer_input;
        let plugin = type_rec.info.plugin.clone();
        let default_title = type_rec.info.title.clone();
        let default_icon = type_rec.info.icon.clone();

        let id = match params.id {
            Some(explicit) => explicit,
            None => loop {
                let candidate = format!("blk-{}", NEXT_BLOCK_ID.fetch_add(1, Ordering::Relaxed));
                if !self.blocks.contains_key(&candidate)
                    && !self.persisted.keys().any(|(_, pid)| pid == &candidate)
                {
                    break candidate;
                }
            },
        };

        if let Some(existing) = self.blocks.get(&id) {
            if existing.info.plugin != plugin || existing.info.kind != params.kind {
                return Err(format!("block id {id:?} is already in use"));
            }
            if !existing.info.init_failed {
                return Ok(OpenedBlock {
                    info: existing.info.clone(),
                    owner_client_id: existing.owner_client_id,
                    init: BlockInvokeInit {
                        id: existing.info.id.clone(),
                        plugin: existing.info.plugin.clone(),
                        kind: existing.info.kind.clone(),
                        pane: existing.info.pane,
                        args: existing.args.clone(),
                        saved: existing.saved.clone(),
                        generation: existing.generation,
                    },
                    newly_opened: false,
                    split: params.split,
                    background: params.background,
                });
            }
            // Previous startup init failed terminally: preserve saved state and retry init.
            let prev = self.blocks.remove(&id).expect("checked present above");
            let saved = if persistable {
                self.persisted
                    .get(&(plugin.clone(), id.clone()))
                    .filter(|p| p.kind == params.kind)
                    .map(|p| p.saved.clone())
                    .unwrap_or(prev.saved)
            } else {
                prev.saved
            };
            let args = params.args.unwrap_or(prev.args);
            let title = params.title.unwrap_or(default_title);
            let pane = params.pane.or(prev.info.pane);
            let seq = self.next_seq();
            let generation = self.next_generation();
            let info = BlockInfo {
                id: id.clone(),
                plugin: plugin.clone(),
                kind: params.kind.clone(),
                title,
                icon: default_icon,
                pane,
                nodes: Vec::new(),
                dock: Vec::new(),
                has_rendered: false,
                initializing: defer_input,
                init_failed: false,
                init_error: None,
                updated_seq: seq,
            };
            let init = BlockInvokeInit {
                id: id.clone(),
                plugin,
                kind: params.kind,
                pane,
                args: args.clone(),
                saved: saved.clone(),
                generation,
            };
            self.blocks.insert(
                id,
                BlockRecord {
                    owner_client_id,
                    generation,
                    persistable,
                    ready: !defer_input,
                    track_in_flight: defer_input,
                    in_flight_inputs: 0,
                    pending_inputs: VecDeque::new(),
                    info: info.clone(),
                    args,
                    saved,
                },
            );
            return Ok(OpenedBlock {
                info,
                owner_client_id,
                init,
                newly_opened: true,
                split: params.split,
                background: params.background,
            });
        }

        // Reject explicit ID collision with another plugin/kind's persisted entry.
        if let Some((_, existing_p)) = self
            .persisted
            .iter()
            .find(|((_, pid), p)| pid == &id && (p.plugin != plugin || p.kind != params.kind))
        {
            return Err(format!(
                "block id {id:?} is reserved by persisted block {}/{}",
                existing_p.plugin, existing_p.kind
            ));
        }

        if self.blocks.len() >= BLOCK_MAX_OPEN_TOTAL {
            return Err(format!(
                "open block limit exceeded (max {BLOCK_MAX_OPEN_TOTAL})"
            ));
        }
        let open_for_plugin = self
            .blocks
            .values()
            .filter(|b| b.owner_client_id == owner_client_id)
            .count();
        if open_for_plugin >= BLOCK_MAX_OPEN_PER_PLUGIN {
            return Err(format!(
                "plugin open block limit exceeded (max {BLOCK_MAX_OPEN_PER_PLUGIN})"
            ));
        }

        let saved = if persistable {
            self.persisted
                .get(&(plugin.clone(), id.clone()))
                .filter(|p| p.kind == params.kind)
                .map(|p| p.saved.clone())
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let args = params.args.unwrap_or(Value::Null);
        let title = params.title.unwrap_or(default_title);
        let seq = self.next_seq();
        let generation = self.next_generation();
        let info = BlockInfo {
            id: id.clone(),
            plugin: plugin.clone(),
            kind: params.kind.clone(),
            title,
            icon: default_icon,
            pane: params.pane,
            nodes: Vec::new(),
            dock: Vec::new(),
            has_rendered: false,
            initializing: defer_input,
            init_failed: false,
            init_error: None,
            updated_seq: seq,
        };
        let init = BlockInvokeInit {
            id: id.clone(),
            plugin,
            kind: params.kind,
            pane: params.pane,
            args: args.clone(),
            saved: saved.clone(),
            generation,
        };
        self.blocks.insert(
            id,
            BlockRecord {
                owner_client_id,
                generation,
                persistable,
                ready: !defer_input,
                track_in_flight: defer_input,
                in_flight_inputs: 0,
                pending_inputs: VecDeque::new(),
                info: info.clone(),
                args,
                saved,
            },
        );
        Ok(OpenedBlock {
            info,
            owner_client_id,
            init,
            newly_opened: true,
            split: params.split,
            background: params.background,
        })
    }

    /// Closes a live block and removes its persisted state.
    ///
    /// When `caller_plugin` is `Some(plugin_id)`, live blocks must be owned by
    /// `caller_client_id` and persisted-only blocks must belong to `plugin_id`.
    /// When `live_only` is `true` (ordinary remote/mobile/SSH UI closes), missing
    /// live blocks return `(None, false)` without purging saved-only snapshots.
    /// Local UI/CLI callers pass `(None, false)` and may close any block.
    pub(super) fn close_block(
        &mut self,
        caller_client_id: u64,
        caller_plugin: Option<&str>,
        id: &str,
        live_only: bool,
        now: Instant,
    ) -> Result<(Option<ClosedBlock>, bool), String> {
        validate_widget_id(id)?;
        self.take_rate_token(caller_client_id, now)?;

        if let Some(plugin_id) = caller_plugin {
            if let Some(rec) = self.blocks.get(id)
                && rec.owner_client_id != caller_client_id
            {
                return Err("only the owning plugin may close this block".into());
            }
            if !live_only
                && !self.blocks.contains_key(id)
                && self
                    .persisted
                    .keys()
                    .any(|(p, pid)| pid == id && p != plugin_id)
            {
                return Err("only the owning plugin may close this block".into());
            }
        }

        let Some(rec) = self.blocks.remove(id) else {
            if live_only {
                // Never purge saved-only snapshots for offline plugins on remote closes,
                // while still retrying persistence if an earlier live close left a stale
                // `(plugin, id)` entry on disk (or in flight) or post-rename dir-sync debt.
                let persist_needed = self.has_stale_disk_entry_for_id(id) || self.dir_sync_dirty;
                return Ok((None, persist_needed));
            }
            let persist_needed = if let Some(plugin_id) = caller_plugin {
                let key = (plugin_id.to_owned(), id.to_owned());
                let removed = self.persisted.remove(&key).is_some();
                removed || self.key_on_or_pending_disk(&key) || self.dir_sync_dirty
            } else {
                let before = self.persisted.len();
                self.persisted.retain(|(_, pid), _| pid != id);
                let removed = self.persisted.len() != before;
                removed || self.id_on_or_pending_disk(id) || self.dir_sync_dirty
            };
            return Ok((None, persist_needed));
        };

        let pkey = (rec.info.plugin.clone(), rec.info.id.clone());
        let removed_persisted = self.persisted.remove(&pkey).is_some();
        let persist_needed =
            removed_persisted || self.key_on_or_pending_disk(&pkey) || self.dir_sync_dirty;
        let seq = self.next_seq();
        let closed = ClosedBlock {
            owner_client_id: rec.owner_client_id,
            notice: BlockClosedNotice {
                id: rec.info.id.clone(),
                plugin: rec.info.plugin,
                kind: rec.info.kind.clone(),
                seq,
            },
            invoke: BlockInvokeClose {
                id: rec.info.id,
                kind: rec.info.kind,
            },
        };
        Ok((Some(closed), persist_needed))
    }

    pub(super) fn render_block(
        &mut self,
        client_id: u64,
        params: BlockRenderParams,
        now: Instant,
    ) -> Result<BlockInfo, String> {
        validate_block_render_params(&params)?;
        self.take_rate_token(client_id, now)?;
        let seq = self.next_seq();
        let rec = self
            .blocks
            .get_mut(&params.id)
            .ok_or_else(|| format!("unknown block {:?}", params.id))?;
        if rec.owner_client_id != client_id {
            return Err("only the owning plugin may render this block".into());
        }
        if let Some(title) = params.title {
            rec.info.title = title;
        }
        if let Some(icon) = params.icon {
            rec.info.icon = Some(icon);
        }
        rec.info.nodes = params.nodes;
        rec.info.dock = params.dock;
        rec.info.has_rendered = true;
        rec.info.updated_seq = seq;
        Ok(rec.info.clone())
    }

    pub(super) fn mark_ready(
        &mut self,
        client_id: u64,
        id: &str,
        generation: Option<u64>,
    ) -> Result<(BlockInfo, u64, Vec<PendingBlockDispatch>), String> {
        validate_widget_id(id)?;
        let seq = self.next_seq();
        let rec = self
            .blocks
            .get_mut(id)
            .ok_or_else(|| format!("unknown block {id:?}"))?;
        if rec.owner_client_id != client_id {
            return Err("only the owning plugin may mark this block ready".into());
        }
        if let Some(expected) = generation
            && rec.generation != expected
        {
            return Err("stale block initialization generation".into());
        }
        if rec.info.init_failed {
            return Err("block failed to initialize".into());
        }
        rec.ready = true;
        rec.info.initializing = false;
        rec.info.updated_seq = seq;
        let drained: Vec<PendingBlockDispatch> = rec
            .pending_inputs
            .drain(..)
            .map(|item| match item {
                PendingBlockInput::Event(ev) => PendingBlockDispatch::Event(ev),
                PendingBlockInput::Key(k) => PendingBlockDispatch::Key(k),
            })
            .collect();
        if rec.track_in_flight {
            rec.in_flight_inputs = rec.in_flight_inputs.saturating_add(drained.len());
        }
        Ok((rec.info.clone(), rec.owner_client_id, drained))
    }

    /// Releases `count` in-flight interaction slots after the owning plugin consumes them.
    pub(super) fn ack_inputs(
        &mut self,
        client_id: u64,
        id: &str,
        generation: Option<u64>,
        count: usize,
    ) -> Result<(), String> {
        validate_widget_id(id)?;
        let rec = self
            .blocks
            .get_mut(id)
            .ok_or_else(|| format!("unknown block {id:?}"))?;
        if rec.owner_client_id != client_id {
            return Err("only the owning plugin may acknowledge block input".into());
        }
        if let Some(expected) = generation
            && rec.generation != expected
        {
            return Err("stale block initialization generation".into());
        }
        rec.in_flight_inputs = rec.in_flight_inputs.saturating_sub(count);
        Ok(())
    }

    /// Marks a block's startup `init` as terminally failed: drops queued interactions, refuses
    /// further input, keeps any persisted state intact for retry, and emits an updated snapshot.
    pub(super) fn mark_init_failed(
        &mut self,
        client_id: u64,
        id: &str,
        generation: Option<u64>,
        error: Option<String>,
    ) -> Result<BlockInfo, String> {
        validate_widget_id(id)?;
        let sanitized_error = error
            .map(|s| {
                let mut truncated = String::new();
                for ch in s.chars() {
                    if ch.is_control() && ch != ' ' && ch != '\t' {
                        truncated.push(' ');
                    } else if truncated.len() + ch.len_utf8() <= 512 {
                        truncated.push(ch);
                    } else {
                        break;
                    }
                }
                truncated
            })
            .filter(|s| !s.is_empty());
        let seq = self.next_seq();
        let rec = self
            .blocks
            .get_mut(id)
            .ok_or_else(|| format!("unknown block {id:?}"))?;
        if rec.owner_client_id != client_id {
            return Err("only the owning plugin may report initialization failure".into());
        }
        if let Some(expected) = generation
            && rec.generation != expected
        {
            return Err("stale block initialization generation".into());
        }
        rec.ready = false;
        rec.in_flight_inputs = 0;
        rec.pending_inputs.clear();
        rec.info.initializing = false;
        rec.info.init_failed = true;
        rec.info.init_error = sanitized_error;
        rec.info.updated_seq = seq;
        Ok(rec.info.clone())
    }

    /// Saves `params.state` for a live block. Returns `true` when the block is persistable and
    /// the snapshot should be flushed to disk.
    pub(super) fn save_state(
        &mut self,
        client_id: u64,
        params: BlockStateSaveParams,
        now: Instant,
    ) -> Result<bool, String> {
        validate_block_state_save_params(&params)?;
        self.take_rate_token(client_id, now)?;
        let (owner_client_id, persistable, key) = {
            let rec = self
                .blocks
                .get(&params.id)
                .ok_or_else(|| format!("unknown block {:?}", params.id))?;
            (
                rec.owner_client_id,
                rec.persistable,
                (rec.info.plugin.clone(), rec.info.id.clone()),
            )
        };
        if owner_client_id != client_id {
            return Err("only the owning plugin may save state for this block".into());
        }
        if persistable
            && !self.persisted.contains_key(&key)
            && self.persisted.len() >= BLOCK_MAX_OPEN_TOTAL
        {
            return Err(format!(
                "persisted block limit exceeded (max {BLOCK_MAX_OPEN_TOTAL})"
            ));
        }
        let rec = self
            .blocks
            .get_mut(&params.id)
            .expect("block verified present above");
        rec.saved = params.state.clone();
        if !persistable {
            return Ok(false);
        }
        self.persisted.insert(
            key,
            PersistedBlock {
                id: rec.info.id.clone(),
                plugin: rec.info.plugin.clone(),
                kind: rec.info.kind.clone(),
                title: rec.info.title.clone(),
                icon: rec.info.icon.clone(),
                pane: rec.info.pane,
                args: rec.args.clone(),
                saved: rec.saved.clone(),
            },
        );
        Ok(true)
    }

    pub(super) fn dispatch_event(
        &mut self,
        caller_client_id: u64,
        params: BlockEventParams,
        source: String,
        now: Instant,
    ) -> Result<DispatchOutcome<DispatchedBlockEvent>, String> {
        validate_block_event_params(&params)?;
        self.take_interaction_rate_token(caller_client_id, now)?;
        let rec = self
            .blocks
            .get_mut(&params.id)
            .ok_or_else(|| format!("unknown block {:?}", params.id))?;
        let invoke = BlockInvokeEvent {
            id: rec.info.id.clone(),
            kind: rec.info.kind.clone(),
            event: params,
            source,
            generation: rec.generation,
        };
        if rec.info.init_failed {
            return Err("block failed to initialize; retry opening it".into());
        }
        if !rec.ready {
            if rec.pending_inputs.len() >= BLOCK_MAX_PENDING_INPUTS {
                return Err("block is busy initializing; try again shortly".into());
            }
            rec.pending_inputs
                .push_back(PendingBlockInput::Event(invoke));
            return Ok(DispatchOutcome::Queued);
        }
        if rec.track_in_flight {
            if rec.in_flight_inputs >= BLOCK_MAX_IN_FLIGHT_INPUTS {
                return Err("block is busy processing input; try again shortly".into());
            }
            rec.in_flight_inputs += 1;
        }
        Ok(DispatchOutcome::SendNow(DispatchedBlockEvent {
            owner_client_id: rec.owner_client_id,
            invoke,
        }))
    }

    pub(super) fn dispatch_key(
        &mut self,
        caller_client_id: u64,
        params: BlockKeyParams,
        source: String,
        now: Instant,
    ) -> Result<DispatchOutcome<DispatchedBlockKey>, String> {
        validate_block_key_params(&params)?;
        self.take_interaction_rate_token(caller_client_id, now)?;
        let rec = self
            .blocks
            .get_mut(&params.id)
            .ok_or_else(|| format!("unknown block {:?}", params.id))?;
        let invoke = BlockInvokeKey {
            id: rec.info.id.clone(),
            kind: rec.info.kind.clone(),
            key: params.key,
            modifiers: params.modifiers,
            source,
            generation: rec.generation,
        };
        if rec.info.init_failed {
            return Err("block failed to initialize; retry opening it".into());
        }
        if !rec.ready {
            if rec.pending_inputs.len() >= BLOCK_MAX_PENDING_INPUTS {
                return Err("block is busy initializing; try again shortly".into());
            }
            rec.pending_inputs
                .push_back(PendingBlockInput::Key(invoke));
            return Ok(DispatchOutcome::Queued);
        }
        if rec.track_in_flight {
            if rec.in_flight_inputs >= BLOCK_MAX_IN_FLIGHT_INPUTS {
                return Err("block is busy processing input; try again shortly".into());
            }
            rec.in_flight_inputs += 1;
        }
        Ok(DispatchOutcome::SendNow(DispatchedBlockKey {
            owner_client_id: rec.owner_client_id,
            invoke,
        }))
    }

    pub(super) fn client_gone(&mut self, client_id: u64) -> ClientGoneBlocks {
        self.rate_limits.remove(&client_id);
        self.interaction_rate_limits.remove(&client_id);
        let mut removed_plugin: Option<String> = None;
        let before_types = self.types.len();
        self.types.retain(|(cid, _), rec| {
            if *cid == client_id {
                if removed_plugin.is_none() {
                    removed_plugin = Some(rec.info.plugin.clone());
                }
                false
            } else {
                true
            }
        });
        let types_changed = if self.types.len() != before_types {
            Some(BlockTypesChangedNotice {
                seq: self.next_seq(),
                plugin: removed_plugin.clone(),
            })
        } else {
            None
        };

        let to_remove: Vec<String> = self
            .blocks
            .iter()
            .filter(|(_, rec)| rec.owner_client_id == client_id)
            .map(|(bid, _)| bid.clone())
            .collect();
        let mut closed = Vec::new();
        let mut disconnected = Vec::new();
        let mut persist_needed = false;
        for bid in to_remove {
            if let Some(rec) = self.blocks.remove(&bid) {
                let pkey = (rec.info.plugin.clone(), rec.info.id.clone());
                let is_on_disk = self.key_on_or_pending_disk(&pkey);
                let has_persisted = self.persisted.contains_key(&pkey);
                let should_persist =
                    rec.persistable && (!rec.saved.is_null() || has_persisted || is_on_disk);
                let kept_for_restore =
                    should_persist && (has_persisted || self.persisted.len() < BLOCK_MAX_OPEN_TOTAL);
                if kept_for_restore {
                    self.persisted.insert(
                        pkey,
                        PersistedBlock {
                            id: rec.info.id.clone(),
                            plugin: rec.info.plugin.clone(),
                            kind: rec.info.kind.clone(),
                            title: rec.info.title.clone(),
                            icon: rec.info.icon.clone(),
                            pane: rec.info.pane,
                            args: rec.args.clone(),
                            saved: rec.saved.clone(),
                        },
                    );
                    persist_needed = true;
                    disconnected.push(BlockClosedNotice {
                        id: rec.info.id,
                        plugin: rec.info.plugin,
                        kind: rec.info.kind,
                        seq: self.next_seq(),
                    });
                } else {
                    if is_on_disk {
                        persist_needed = true;
                    }
                    closed.push(BlockClosedNotice {
                        id: rec.info.id,
                        plugin: rec.info.plugin,
                        kind: rec.info.kind,
                        seq: self.next_seq(),
                    });
                }
            }
        }

        ClientGoneBlocks {
            types_changed,
            closed,
            disconnected,
            persist_needed,
        }
    }
}

fn valid_persisted_entry(entry: &PersistedBlock) -> bool {
    if validate_widget_id(&entry.id).is_err() || validate_widget_id(&entry.kind).is_err() {
        return false;
    }
    if entry.plugin.is_empty()
        || validate_widget_text(&entry.plugin, 128, false, "block.plugin").is_err()
    {
        return false;
    }
    if !entry.title.is_empty()
        && validate_widget_text(&entry.title, WIDGET_MAX_TITLE_BYTES, false, "block.title").is_err()
    {
        return false;
    }
    if let Some(ref icon) = entry.icon
        && validate_widget_icon(icon).is_err()
    {
        return false;
    }
    if json_exceeds_bytes(&entry.args, BLOCK_MAX_ARGS_BYTES) {
        return false;
    }
    if json_exceeds_bytes(&entry.saved, BLOCK_MAX_SAVED_STATE_BYTES) {
        return false;
    }
    true
}

fn cstr_from_os(s: &std::ffi::OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        )
    })
}

fn open_dir_nofollow(dir: &Path) -> io::Result<OwnedFd> {
    let c_dir = cstr_from_os(dir.as_os_str())?;
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "state_dir is not a directory",
        ));
    }
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "state_dir has untrusted owner",
        ));
    }
    Ok(owned)
}

fn read_blocks_file_safe(state_dir: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let dir_fd = match open_dir_nofollow(state_dir) {
        Ok(fd) => fd,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                log::warn!("refusing to load {}/{BLOCKS_FILE}: {e}", state_dir.display());
            }
            return None;
        }
    };
    let c_name = CString::new(BLOCKS_FILE).expect("static file name");
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::NotFound {
            log::warn!("refusing to load {}/{BLOCKS_FILE}: {e}", state_dir.display());
        }
        return None;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        let e = io::Error::last_os_error();
        log::warn!("failed to stat {}/{BLOCKS_FILE}: {e}", state_dir.display());
        return None;
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        log::warn!("ignoring non-regular {}/{BLOCKS_FILE}", state_dir.display());
        return None;
    }
    if (st.st_size.max(0) as u64) > max_bytes {
        log::warn!(
            "ignoring oversized {}/{BLOCKS_FILE} ({} bytes > max {max_bytes})",
            state_dir.display(),
            st.st_size
        );
        return None;
    }
    let mut file = File::from(owned);
    let mut buf = Vec::new();
    if let Err(e) = Read::by_ref(&mut file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
    {
        log::warn!("failed to read {}/{BLOCKS_FILE}: {e}", state_dir.display());
        return None;
    }
    if (buf.len() as u64) > max_bytes {
        log::warn!(
            "ignoring oversized {}/{BLOCKS_FILE} (> max {max_bytes} bytes)",
            state_dir.display()
        );
        return None;
    }
    Some(buf)
}

fn ensure_private_state_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing symlinked or non-directory state_dir",
        ));
    }
    if meta.uid() == unsafe { libc::geteuid() } && (meta.mode() & 0o077) != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Atomically writes `bytes` to `<state_dir>/blocks.json` using `openat` (`O_CREAT | O_EXCL |
/// O_NOFOLLOW | O_CLOEXEC`, mode `0o600`), `fsync`, `renameat`, `unlinkat` on error, and
/// `fsync(dir_fd)`.
pub(super) fn write_blocks_file(state_dir: &Path, bytes: &[u8]) -> Result<(), WriteBlocksError> {
    if (bytes.len() as u64) > MAX_BLOCKS_FILE_BYTES {
        return Err(WriteBlocksError::PreRename(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("blocks snapshot exceeds maximum of {MAX_BLOCKS_FILE_BYTES} bytes"),
        )));
    }
    ensure_private_state_dir(state_dir).map_err(WriteBlocksError::PreRename)?;
    let dir_fd = open_dir_nofollow(state_dir).map_err(WriteBlocksError::PreRename)?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{BLOCKS_FILE}.tmp.{}.{}.{}", std::process::id(), ts, seq);
    let c_tmp = CString::new(tmp_name.as_str()).expect("valid tmp name");
    let c_target = CString::new(BLOCKS_FILE).expect("static file name");

    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(WriteBlocksError::PreRename(io::Error::last_os_error()));
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    let write_res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = write_res {
        unsafe {
            libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        return Err(WriteBlocksError::PreRename(e));
    }
    if unsafe {
        libc::renameat(
            dir_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            dir_fd.as_raw_fd(),
            c_target.as_ptr(),
        )
    } != 0
    {
        let err = io::Error::last_os_error();
        unsafe {
            libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        return Err(WriteBlocksError::PreRename(err));
    }
    if unsafe { libc::fsync(dir_fd.as_raw_fd()) } != 0 {
        return Err(WriteBlocksError::PostRenameSync(io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use thurm_proto::ext::{BadgeTone, BlockEventKind, WIDGET_RATE_BURST, WidgetNode};

    use super::*;

    fn fresh_tmp(prefix: &str) -> std::path::PathBuf {
        let tmp = std::env::temp_dir().join(format!(
            "thurm-blocks-{prefix}-{}-{}",
            std::process::id(),
            NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        tmp
    }

    #[test]
    fn block_lifecycle_save_reload_restore_and_close() {
        let tmp = fresh_tmp("lifecycle");
        let now = Instant::now();

        let mut reg = BlockRegistry::default();
        let (tc, restored) = reg
            .define_type(
                10,
                "plugin:demo".into(),
                BlockTypeDef {
                    id: "board".into(),
                    title: "Board".into(),
                    icon: Some("chart.bar".into()),
                    description: Some("Kanban board".into()),
                    ..Default::default()
},
                true,
                now,
            )
            .unwrap();
        assert_eq!(tc.plugin.as_deref(), Some("plugin:demo"));
        assert!(restored.is_empty());

        let opened = reg
            .open_block(
                10,
                BlockOpenParams {
                    kind: "board".into(),
                    id: Some("b-1".into()),
                    args: Some(serde_json::json!({"project": "thurm"})),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
        assert_eq!(opened.info.id, "b-1");
        assert_eq!(opened.owner_client_id, 10);
        assert!(opened.newly_opened);

        // Re-opening an already-live matching block must NOT re-trigger init.
        let reopened = reg
            .open_block(
                10,
                BlockOpenParams {
                    kind: "board".into(),
                    id: Some("b-1".into()),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
        assert!(!reopened.newly_opened);

        // Wrong owner cannot render, save state, or close.
        assert!(
            reg.render_block(
                99,
                BlockRenderParams {
                    id: "b-1".into(),
                    nodes: vec![],
                    ..Default::default()
                },
                now,
            )
            .is_err()
        );
        assert!(
            reg.save_state(
                99,
                BlockStateSaveParams {
                    id: "b-1".into(),
                    state: serde_json::json!({"x": 1}),
                },
                now,
            )
            .is_err()
        );
        assert!(
            reg.close_block(99, Some("plugin:other"), "b-1", false, now)
                .is_err()
        );

        let rendered = reg
            .render_block(
                10,
                BlockRenderParams {
                    id: "b-1".into(),
                    title: Some("Board: Thurm".into()),
                    nodes: vec![WidgetNode::Badge {
                        text: "ready".into(),
                        tone: BadgeTone::Success,
                        icon: None,
                    }],
                    dock: vec![],
                    icon: None,
                },
                now,
            )
            .unwrap();
        assert_eq!(rendered.title, "Board: Thurm");
        assert_eq!(rendered.nodes.len(), 1);

        let DispatchOutcome::SendNow(ev) = reg
            .dispatch_event(
                55,
                BlockEventParams {
                    id: "b-1".into(),
                    kind: BlockEventKind::Tab,
                    control_id: Some("t".into()),
                    tab_id: Some("list".into()),
                    ..Default::default()
                },
                "Thurm.app".into(),
                now,
            )
            .unwrap()
        else {
            panic!("expected immediate event dispatch");
        };
        assert_eq!(ev.owner_client_id, 10);
        assert_eq!(ev.invoke.event.tab_id.as_deref(), Some("list"));

        let DispatchOutcome::SendNow(key) = reg
            .dispatch_key(
                55,
                BlockKeyParams {
                    id: "b-1".into(),
                    key: "Enter".into(),
                    modifiers: vec!["cmd".into()],
                },
                "Thurm.app".into(),
                now,
            )
            .unwrap()
        else {
            panic!("expected immediate key dispatch");
        };
        assert_eq!(key.owner_client_id, 10);

        assert!(
            reg.save_state(
                10,
                BlockStateSaveParams {
                    id: "b-1".into(),
                    state: serde_json::json!({"active_tab": "list"}),
                },
                now,
            )
            .unwrap()
        );
        let (bytes, keys) = reg.snapshot_persisted().unwrap();
        write_blocks_file(&tmp, &bytes).unwrap();
        reg.mark_persisted_on_disk(keys);
        let mode = std::fs::metadata(tmp.join(BLOCKS_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        // Plugin unloads -> live types & blocks cleaned up, persisted snapshot retained,
        // and no BLOCK_CLOSED is emitted so mounted placements survive plugin reload.
        let gone = reg.client_gone(10);
        assert!(gone.types_changed.is_some());
        assert!(gone.closed.is_empty());
        assert!(gone.persist_needed);
        assert!(reg.list_types().is_empty());
        assert!(reg.list_blocks().is_empty());

        // Simulate daemon restart: reload from disk, plugin re-defines type -> block restored.
        let mut reloaded = BlockRegistry::load_from_dir(&tmp);
        assert!(reloaded.list_blocks().is_empty());
        // A remote/live-only close must not purge a saved-only snapshot or request a disk write.
        let (remote_closed, remote_persist) =
            reloaded.close_block(50, None, "b-1", true, now).unwrap();
        assert!(remote_closed.is_none());
        assert!(!remote_persist);
        let (_, restored) = reloaded
            .define_type(
                20,
                "plugin:demo".into(),
                BlockTypeDef {
                    id: "board".into(),
                    title: "Board".into(),
                    ..Default::default()
                },
                true,
                now,
            )
            .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].info.id, "b-1");
        assert_eq!(
            restored[0].init.saved,
            serde_json::json!({"active_tab": "list"})
        );
        assert_eq!(
            restored[0].init.args,
            serde_json::json!({"project": "thurm"})
        );
        assert_eq!(restored[0].owner_client_id, 20);

        // UI/CLI caller (caller_plugin = None) may close any block.
        let (closed, persist) = reloaded.close_block(50, None, "b-1", false, now).unwrap();
        assert!(closed.is_some());
        assert!(persist);
        let (bytes, keys) = reloaded.snapshot_persisted().unwrap();
        write_blocks_file(&tmp, &bytes).unwrap();
        reloaded.mark_persisted_on_disk(keys);
        let mut after_close = BlockRegistry::load_from_dir(&tmp);
        let (_, restored2) = after_close
            .define_type(
                30,
                "plugin:demo".into(),
                BlockTypeDef {
                    id: "board".into(),
                    title: "Board".into(),
                    ..Default::default()
                },
                true,
                now,
            )
            .unwrap();
        assert!(restored2.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cross_plugin_isolation_persisted_collision_and_ambiguous_kind() {
        let now = Instant::now();
        let mut reg = BlockRegistry::default();
        reg.define_type(
            1,
            "plugin:alpha".into(),
            BlockTypeDef {
                id: "panel".into(),
                title: "Alpha".into(),
                ..Default::default()
            },
            true,
            now,
        )
        .unwrap();
        reg.define_type(
            2,
            "plugin:beta".into(),
            BlockTypeDef {
                id: "panel".into(),
                title: "Beta".into(),
                ..Default::default()
            },
            true,
            now,
        )
        .unwrap();

        // Ambiguous kind without explicit plugin is deterministically rejected.
        assert!(
            reg.open_block(
                3,
                BlockOpenParams {
                    kind: "panel".into(),
                    ..Default::default()
                },
                now,
            )
            .is_err()
        );

        // Alpha opens and persists "shared-id".
        reg.open_block(
            1,
            BlockOpenParams {
                plugin: Some("plugin:alpha".into()),
                kind: "panel".into(),
                id: Some("shared-id".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        reg.save_state(
            1,
            BlockStateSaveParams {
                id: "shared-id".into(),
                state: serde_json::json!({"owner": "alpha"}),
            },
            now,
        )
        .unwrap();
        reg.client_gone(1);

        // Beta cannot close Alpha's persisted entry or collide with its explicit ID.
        assert!(
            reg.close_block(2, Some("plugin:beta"), "shared-id", false, now)
                .is_err()
        );
        assert!(
            reg.open_block(
                2,
                BlockOpenParams {
                    plugin: Some("plugin:beta".into()),
                    kind: "panel".into(),
                    id: Some("shared-id".into()),
                    ..Default::default()
                },
                now,
            )
            .is_err()
        );
        assert_eq!(
            reg.persisted
                .get(&("plugin:alpha".into(), "shared-id".into()))
                .unwrap()
                .saved,
            serde_json::json!({"owner": "alpha"})
        );
    }

    #[test]
    fn undefine_returns_close_invoke_for_live_blocks() {
        let now = Instant::now();
        let mut reg = BlockRegistry::default();
        reg.define_type(
            1,
            "plugin:demo".into(),
            BlockTypeDef {
                id: "board".into(),
                title: "Board".into(),
                ..Default::default()
            },
            true,
            now,
        )
        .unwrap();
        reg.open_block(
            1,
            BlockOpenParams {
                kind: "board".into(),
                id: Some("blk-u".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        let (_, closed) = reg
            .undefine_type(1, "plugin:demo".into(), "board", now)
            .unwrap()
            .unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].owner_client_id, 1);
        assert_eq!(closed[0].invoke.id, "blk-u");
        assert_eq!(closed[0].invoke.kind, "board");
    }

    #[test]
    fn symlink_blocks_file_symlink_dir_and_fifo_are_rejected() {
        let tmp = fresh_tmp("safety");
        let real = tmp.join("real.json");
        std::fs::write(
            &real,
            r#"{"blocks":[{"id":"b-1","plugin":"plugin:x","kind":"k","title":"T"}]}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&real, tmp.join(BLOCKS_FILE)).unwrap();
        assert!(BlockRegistry::load_from_dir(&tmp).persisted.is_empty());

        // Symlinked state_dir rejected for both load and write even when the target contains a
        // valid regular blocks.json.
        let real_dir = fresh_tmp("real-dir");
        write_blocks_file(
            &real_dir,
            br#"{"blocks":[{"id":"b-1","plugin":"plugin:x","kind":"k","title":"T"}]}"#,
        )
        .unwrap();
        assert_eq!(BlockRegistry::load_from_dir(&real_dir).persisted.len(), 1);
        let link_dir = fresh_tmp("link-parent").join("linked");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        assert!(BlockRegistry::load_from_dir(&link_dir).persisted.is_empty());
        assert!(write_blocks_file(&link_dir, b"{}").is_err());

        // FIFO blocks.json rejected without blocking.
        let fifo_dir = fresh_tmp("fifo");
        let fifo_path = fifo_dir.join(BLOCKS_FILE);
        let c_fifo = cstr_from_os(fifo_path.as_os_str()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(BlockRegistry::load_from_dir(&fifo_dir).persisted.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&real_dir);
        let _ = std::fs::remove_dir_all(link_dir.parent().unwrap());
        let _ = std::fs::remove_dir_all(&fifo_dir);
    }

    #[test]
    fn load_from_dir_validates_title_icon_and_args_size() {
        let tmp = fresh_tmp("validate");
        let oversized_args = "x".repeat(BLOCK_MAX_ARGS_BYTES + 64);
        let raw = serde_json::json!({
            "blocks": [
                {"id": "bad-title", "plugin": "plugin:x", "kind": "k", "title": "hi\nbye"},
                {"id": "bad-icon", "plugin": "plugin:x", "kind": "k", "title": "ok", "icon": "bad icon!"},
                {"id": "bad-args", "plugin": "plugin:x", "kind": "k", "title": "ok", "args": {"s": oversized_args}},
                {"id": "good", "plugin": "plugin:x", "kind": "k", "title": "Good", "icon": "chart.bar"}
            ]
        });
        write_blocks_file(&tmp, serde_json::to_vec(&raw).unwrap().as_slice()).unwrap();
        let reg = BlockRegistry::load_from_dir(&tmp);
        assert_eq!(reg.persisted.len(), 1);
        assert!(
            reg.persisted
                .contains_key(&("plugin:x".into(), "good".into()))
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn block_mutations_are_rate_limited() {
        let now = Instant::now();
        let mut reg = BlockRegistry::default();
        for i in 0..WIDGET_RATE_BURST {
            reg.define_type(
                42,
                "plugin:noisy".into(),
                BlockTypeDef {
                    id: format!("k-{}", i % 2),
                    title: "T".into(),
                    ..Default::default()
                },
                true,
                now,
            )
            .expect("full burst should succeed before rate limiting kicks in");
        }
        assert!(
            reg.define_type(
                42,
                "plugin:noisy".into(),
                BlockTypeDef {
                    id: "k-0".into(),
                    title: "T".into(),
                    ..Default::default()
                },
                true,
                now,
            )
            .is_err(),
            "expected per-client block mutation rate limit after burst"
        );
    }

    #[test]
    fn dispatch_event_and_key_are_rate_limited() {
        let now = Instant::now();
        let mut reg = BlockRegistry::default();
        reg.define_type(
            1,
            "plugin:demo".into(),
            BlockTypeDef {
                id: "board".into(),
                title: "Board".into(),
                ..Default::default()
            },
            true,
            now,
        )
        .unwrap();
        reg.open_block(
            1,
            BlockOpenParams {
                kind: "board".into(),
                id: Some("b-rl".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();

        for i in 0..WIDGET_RATE_BURST {
            if i % 2 == 0 {
                reg.dispatch_event(
                    77,
                    BlockEventParams {
                        id: "b-rl".into(),
                        kind: BlockEventKind::Button,
                        control_id: Some("ok".into()),
                        ..Default::default()
                    },
                    "Thurm.app".into(),
                    now,
                )
                .expect("event burst within limit");
            } else {
                reg.dispatch_key(
                    77,
                    BlockKeyParams {
                        id: "b-rl".into(),
                        key: "j".into(),
                        modifiers: vec![],
                    },
                    "Thurm.app".into(),
                    now,
                )
                .expect("key burst within limit");
            }
        }
        assert!(
            reg.dispatch_event(
                77,
                BlockEventParams {
                    id: "b-rl".into(),
                    kind: BlockEventKind::Button,
                    control_id: Some("ok".into()),
                    ..Default::default()
                },
                "Thurm.app".into(),
                now,
            )
            .is_err()
        );
        assert!(
            reg.dispatch_key(
                77,
                BlockKeyParams {
                    id: "b-rl".into(),
                    key: "j".into(),
                    modifiers: vec![],
                },
                "Thurm.app".into(),
                now,
            )
            .is_err()
        );
    }

    #[test]
    fn close_rewrites_snapshot_when_live_unsaved_block_was_written_to_disk() {
        let tmp = fresh_tmp("on-disk");
        let now = Instant::now();
        let mut reg = BlockRegistry::default();
        reg.define_type(
            1,
            "plugin:demo".into(),
            BlockTypeDef {
                id: "board".into(),
                title: "Board".into(),
                ..Default::default()
            },
            true,
            now,
        )
        .unwrap();
        // Open unsaved block b-unsaved and saved block b-saved.
        reg.open_block(
            1,
            BlockOpenParams {
                kind: "board".into(),
                id: Some("b-unsaved".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        reg.open_block(
            1,
            BlockOpenParams {
                kind: "board".into(),
                id: Some("b-saved".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        reg.save_state(
            1,
            BlockStateSaveParams {
                id: "b-saved".into(),
                state: serde_json::json!({"ok": true}),
            },
            now,
        )
        .unwrap();
        let (bytes, keys) = reg.snapshot_persisted().unwrap();
        write_blocks_file(&tmp, &bytes).unwrap();
        reg.mark_persisted_on_disk(keys);
        assert!(
            reg.on_disk
                .contains(&("plugin:demo".into(), "b-unsaved".into()))
        );

        // Closing b-unsaved must request a rewrite even though it was never in `persisted`.
        let (closed, persist_needed) = reg
            .close_block(1, Some("plugin:demo"), "b-unsaved", false, now)
            .unwrap();
        assert!(closed.is_some());
        assert!(persist_needed);

        // Simulate failed disk write (do NOT call mark_persisted_on_disk): a retry close still
        // requests a rewrite because `on_disk` was not cleared.
        let (closed_again, persist_retry) = reg
            .close_block(1, Some("plugin:demo"), "b-unsaved", false, now)
            .unwrap();
        assert!(closed_again.is_none());
        assert!(persist_retry);

        let (bytes2, keys2) = reg.snapshot_persisted().unwrap();
        write_blocks_file(&tmp, &bytes2).unwrap();
        reg.mark_persisted_on_disk(keys2);
        let reloaded = BlockRegistry::load_from_dir(&tmp);
        assert!(
            !reloaded
                .persisted
                .contains_key(&("plugin:demo".into(), "b-unsaved".into()))
        );
        assert!(
            reloaded
                .persisted
                .contains_key(&("plugin:demo".into(), "b-saved".into()))
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn save_state_rejects_new_entry_at_persisted_capacity() {
        let now = Instant::now();
        let mut reg = BlockRegistry::default();
        // Fill persisted to BLOCK_MAX_OPEN_TOTAL with pre-existing entries.
        for i in 0..BLOCK_MAX_OPEN_TOTAL {
            let key = ("plugin:old".to_owned(), format!("old-{i}"));
            reg.persisted.insert(
                key,
                PersistedBlock {
                    id: format!("old-{i}"),
                    plugin: "plugin:old".into(),
                    kind: "k".into(),
                    title: "Old".into(),
                    icon: None,
                    pane: None,
                    args: Value::Null,
                    saved: serde_json::json!({"i": i}),
                },
            );
        }
        reg.define_type(
            2,
            "plugin:new".into(),
            BlockTypeDef {
                id: "k".into(),
                title: "New".into(),
                ..Default::default()
            },
            true,
            now,
        )
        .unwrap();
        reg.open_block(
            2,
            BlockOpenParams {
                kind: "k".into(),
                id: Some("overflow".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        let err = reg
            .save_state(
                2,
                BlockStateSaveParams {
                    id: "overflow".into(),
                    state: serde_json::json!({"must": "fail"}),
                },
                now,
            )
            .unwrap_err();
        assert!(err.contains("limit"), "unexpected error: {err}");
        assert!(
            !reg.persisted
                .contains_key(&("plugin:new".into(), "overflow".into()))
        );
    }

    #[test]
    fn snapshot_at_full_capacity_with_max_size_entries_reloads_all() {
        let tmp = fresh_tmp("max-size");
        let mut reg = BlockRegistry::default();
        let big_args = serde_json::json!({ "a": "x".repeat(BLOCK_MAX_ARGS_BYTES - 16) });
        let big_saved = serde_json::json!({ "s": "y".repeat(BLOCK_MAX_SAVED_STATE_BYTES - 16) });
        assert!(!json_exceeds_bytes(&big_args, BLOCK_MAX_ARGS_BYTES));
        assert!(!json_exceeds_bytes(&big_saved, BLOCK_MAX_SAVED_STATE_BYTES));
        for i in 0..BLOCK_MAX_OPEN_TOTAL {
            let id = format!("b-{i}");
            let plugin = format!("plugin:p{}", i % 2);
            reg.persisted.insert(
                (plugin.clone(), id.clone()),
                PersistedBlock {
                    id,
                    plugin,
                    kind: "k".into(),
                    title: "Max".into(),
                    icon: Some("chart.bar".into()),
                    pane: Some(i as PaneId),
                    args: big_args.clone(),
                    saved: big_saved.clone(),
                },
            );
        }
        let bytes = reg.encode_persisted().unwrap();
        assert!((bytes.len() as u64) <= MAX_BLOCKS_FILE_BYTES);
        write_blocks_file(&tmp, &bytes).unwrap();
        let reloaded = BlockRegistry::load_from_dir(&tmp);
        assert_eq!(reloaded.persisted.len(), BLOCK_MAX_OPEN_TOTAL);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ephemeral_blocks_never_persist_or_restore_and_emit_close_on_disconnect() {
        let now = Instant::now();
        let mut reg = BlockRegistry::default();
        // Seed a persisted entry for the same plugin/kind/id.
        reg.persisted.insert(
            ("script#1".into(), "shared".into()),
            PersistedBlock {
                id: "shared".into(),
                plugin: "script#1".into(),
                kind: "k".into(),
                title: "Stale".into(),
                icon: None,
                pane: None,
                args: Value::Null,
                saved: serde_json::json!({"stale": true}),
            },
        );
        let (_, restored) = reg
            .define_type(
                1,
                "script#1".into(),
                BlockTypeDef {
                    id: "k".into(),
                    title: "Script".into(),
                    ..Default::default()
                },
                false,
                now,
            )
            .unwrap();
        assert!(restored.is_empty());

        let opened = reg
            .open_block(
                1,
                BlockOpenParams {
                    kind: "k".into(),
                    id: Some("eph-1".into()),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
        assert!(opened.init.saved.is_null());

        let persist_needed = reg
            .save_state(
                1,
                BlockStateSaveParams {
                    id: "eph-1".into(),
                    state: serde_json::json!({"temp": 1}),
                },
                now,
            )
            .unwrap();
        assert!(!persist_needed);
        assert!(
            !reg.persisted
                .contains_key(&("script#1".into(), "eph-1".into()))
        );
        let (_, keys) = reg.snapshot_persisted().unwrap();
        assert!(!keys.contains(&("script#1".into(), "eph-1".into())));

        let gone = reg.client_gone(1);
        assert!(!gone.persist_needed);
        assert_eq!(gone.closed.len(), 1);
        assert_eq!(gone.closed[0].id, "eph-1");
    }

    #[test]
    fn closing_unsaved_block_during_in_flight_snapshot_requests_rewrite() {
        let tmp = fresh_tmp("inflight-snapshot");
        let now = Instant::now();
        let mut reg = BlockRegistry::default();
        reg.define_type(
            1,
            "plugin:demo".into(),
            BlockTypeDef {
                id: "note".into(),
                title: "Note".into(),
                ..Default::default()
            },
            true,
            now,
        )
        .unwrap();
        reg.open_block(
            1,
            BlockOpenParams {
                kind: "note".into(),
                id: Some("n-1".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        reg.save_state(
            1,
            BlockStateSaveParams {
                id: "n-1".into(),
                state: serde_json::json!({"v": 1}),
            },
            now,
        )
        .unwrap();

        // Capture snapshot (publishes pending_on_disk) without yet finishing disk write.
        let (bytes, keys) = reg.snapshot_persisted_for_write().unwrap();
        assert!(keys.contains(&("plugin:demo".into(), "n-1".into())));

        // Close before finish_persisted_write: must still request rewrite!
        let (closed, persist_needed) = reg
            .close_block(1, Some("plugin:demo"), "n-1", false, now)
            .unwrap();
        assert!(closed.is_some());
        assert!(persist_needed);

        // Simulate post-rename sync failure: captured snapshot is live on disk.
        reg.finish_persisted_write(keys, WriteFinish::Synced);
        assert!(reg.on_disk.contains(&("plugin:demo".into(), "n-1".into())));

        // Write the first snapshot, then rewrite after close, and verify n-1 is absent on reload.
        write_blocks_file(&tmp, &bytes).unwrap();
        let (rewrite_bytes, rewrite_keys) = reg.snapshot_persisted_for_write().unwrap();
        write_blocks_file(&tmp, &rewrite_bytes).unwrap();
        reg.finish_persisted_write(rewrite_keys, WriteFinish::Synced);
        let reloaded = BlockRegistry::load_from_dir(&tmp);
        assert!(!reloaded.persisted.contains_key(&("plugin:demo".into(), "n-1".into())));
    }

    #[test]
    fn interaction_budget_does_not_block_close_and_disconnected_stays_distinct() {
        let now = Instant::now();
        let mut reg = BlockRegistry::default();
        reg.define_type(
            1,
            "plugin:demo".into(),
            BlockTypeDef {
                id: "pad".into(),
                title: "Pad".into(),
                ..Default::default()
            },
            true,
            now,
        )
        .unwrap();
        reg.open_block(
            1,
            BlockOpenParams {
                kind: "pad".into(),
                id: Some("p-1".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        // Exhaust UI client 2's interaction budget.
        let mut saw_limit = false;
        for _ in 0..50 {
            if reg
                .dispatch_key(
                    2,
                    BlockKeyParams {
                        id: "p-1".into(),
                        key: "a".into(),
                        modifiers: Vec::new(),
                    },
                    "app".into(),
                    now,
                )
                .is_err()
            {
                saw_limit = true;
                break;
            }
        }
        assert!(saw_limit);
        // Same UI client can still close the block immediately.
        let (closed, _) = reg.close_block(2, None, "p-1", false, now).unwrap();
        assert!(closed.is_some());

        // Re-open, save, disconnect owner -> returned in `disconnected`, not `closed`.
        reg.open_block(
            1,
            BlockOpenParams {
                kind: "pad".into(),
                id: Some("p-2".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        reg.save_state(
            1,
            BlockStateSaveParams {
                id: "p-2".into(),
                state: serde_json::json!({"ok": true}),
            },
            now,
        )
        .unwrap();
        let gone = reg.client_gone(1);
        assert!(gone.closed.is_empty());
        assert_eq!(gone.disconnected.len(), 1);
        assert_eq!(gone.disconnected[0].id, "p-2");
    }

    #[test]
    fn defer_input_queues_bounds_and_drains_on_ready_and_tracks_empty_render() {
        let now = Instant::now();
        let mut reg = BlockRegistry::default();
        reg.define_type(
            1,
            "plugin:demo".into(),
            BlockTypeDef {
                id: "slow".into(),
                title: "Slow".into(),
                defer_input: true,
                ..Default::default()
            },
            false,
            now,
        )
        .unwrap();
        let opened = reg
            .open_block(
                1,
                BlockOpenParams {
                    kind: "slow".into(),
                    id: Some("s-1".into()),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
        assert!(opened.info.initializing);
        assert!(!opened.info.has_rendered);

        // Queue up to capacity using advancing timestamps so rate limiter allows all 65.
        let mut t = now;
        for i in 0..BLOCK_MAX_PENDING_INPUTS {
            t += std::time::Duration::from_millis(120);
            let out = reg
                .dispatch_key(
                    2,
                    BlockKeyParams {
                        id: "s-1".into(),
                        key: format!("k{i}"),
                        modifiers: Vec::new(),
                    },
                    "app".into(),
                    t,
                )
                .unwrap();
            assert!(matches!(out, DispatchOutcome::Queued));
        }
        t += std::time::Duration::from_millis(120);
        let overflow = reg.dispatch_key(
            2,
            BlockKeyParams {
                id: "s-1".into(),
                key: "overflow".into(),
                modifiers: Vec::new(),
            },
            "app".into(),
            t,
        );
        assert!(overflow.is_err());

        // Empty render sets has_rendered = true.
        let rendered = reg
            .render_block(
                1,
                BlockRenderParams {
                    id: "s-1".into(),
                    nodes: Vec::new(),
                    dock: Vec::new(),
                    ..Default::default()
                },
                t,
            )
            .unwrap();
        assert!(rendered.has_rendered);

        // Marking ready clears initializing and drains queued inputs in FIFO order.
        let (ready_info, owner, drained) = reg.mark_ready(1, "s-1", None).unwrap();
        assert!(!ready_info.initializing);
        assert_eq!(owner, 1);
        assert_eq!(drained.len(), BLOCK_MAX_PENDING_INPUTS);
        assert!(matches!(&drained[0], PendingBlockDispatch::Key(k) if k.key == "k0"));
        assert!(matches!(
            &drained[BLOCK_MAX_PENDING_INPUTS - 1],
            PendingBlockDispatch::Key(k) if k.key == format!("k{}", BLOCK_MAX_PENDING_INPUTS - 1)
        ));
    }

    #[test]
    fn dir_sync_debt_forces_retry_on_subsequent_absent_close() {
        let mut reg = BlockRegistry::default();
        let now = Instant::now();
        reg.define_type(
            1,
            "plugin:demo".into(),
            BlockTypeDef {
                id: "notes".into(),
                title: "Notes".into(),
                icon: None,
                description: None,
                defer_input: false,
            },
            true,
            now,
        )
        .unwrap();
        reg.open_block(
            1,
            BlockOpenParams {
                kind: "notes".into(),
                id: Some("n-1".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        reg.save_state(
            1,
            BlockStateSaveParams {
                id: "n-1".into(),
                state: serde_json::json!({"ok": true}),
            },
            now,
        )
        .unwrap();
        let (_, keys) = reg.snapshot_persisted_for_write().unwrap();
        reg.finish_persisted_write(keys, WriteFinish::Synced);
        assert!(!reg.dir_sync_dirty());

        // First close removes the block and needs persistence.
        let (closed, persist_needed) = reg
            .close_block(1, Some("plugin:demo"), "n-1", false, now)
            .unwrap();
        assert!(closed.is_some());
        assert!(persist_needed);

        // Simulate post-rename dir fsync failure: renamed snapshot no longer contains n-1,
        // but dir_sync_dirty must stay true so retrying close asks to sync again.
        let (_, empty_keys) = reg.snapshot_persisted_for_write().unwrap();
        assert!(empty_keys.is_empty());
        reg.finish_persisted_write(empty_keys.clone(), WriteFinish::RenamedNeedsSync);
        assert!(reg.dir_sync_dirty());

        let (closed_retry, persist_retry) =
            reg.close_block(1, Some("plugin:demo"), "n-1", false, now).unwrap();
        assert!(closed_retry.is_none());
        assert!(persist_retry);

        // Successful sync clears the debt.
        reg.finish_persisted_write(empty_keys, WriteFinish::Synced);
        assert!(!reg.dir_sync_dirty());
        let (_, persist_clean) = reg
            .close_block(1, Some("plugin:demo"), "n-1", false, now)
            .unwrap();
        assert!(!persist_clean);
    }

    #[test]
    fn live_only_close_retries_failed_persist_and_dir_sync_while_preserving_saved_only() {
        let tmp = std::env::temp_dir().join(format!(
            "thurm-blocks-live-only-retry-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let mut reg = BlockRegistry::default();
        let now = Instant::now();
        reg.define_type(
            1,
            "plugin:demo".into(),
            BlockTypeDef {
                id: "note".into(),
                title: "Note".into(),
                ..Default::default()
            },
            true,
            now,
        )
        .unwrap();
        reg.open_block(
            2,
            BlockOpenParams {
                kind: "note".into(),
                id: Some("r-1".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        reg.save_state(
            1,
            BlockStateSaveParams {
                id: "r-1".into(),
                state: serde_json::json!({"body": "hello"}),
            },
            now,
        )
        .unwrap();
        let (bytes, keys) = reg.snapshot_persisted_for_write().unwrap();
        write_blocks_file(&tmp, &bytes).unwrap();
        reg.finish_persisted_write(keys, WriteFinish::Synced);

        // 1. Live-only close removes live + persisted entry; simulate pre-rename write failure.
        let (closed, persist_needed) = reg.close_block(50, None, "r-1", true, now).unwrap();
        assert!(closed.is_some());
        assert!(persist_needed);
        let (_, empty_keys) = reg.snapshot_persisted_for_write().unwrap();
        assert!(empty_keys.is_empty());
        reg.finish_persisted_write(empty_keys, WriteFinish::FailedBeforeRename);
        assert!(reg.id_on_or_pending_disk("r-1"));

        // Retrying live-only close must retry persistence because r-1 is no longer retained
        // in memory but remains on disk.
        let (retry_closed, retry_persist) = reg.close_block(50, None, "r-1", true, now).unwrap();
        assert!(retry_closed.is_none());
        assert!(retry_persist);

        // 2. Simulate post-rename dir fsync failure; live-only retry must still ask to sync.
        let (empty_bytes, empty_keys) = reg.snapshot_persisted_for_write().unwrap();
        write_blocks_file(&tmp, &empty_bytes).unwrap();
        reg.finish_persisted_write(empty_keys.clone(), WriteFinish::RenamedNeedsSync);
        assert!(reg.dir_sync_dirty());

        let (dir_closed, dir_persist) = reg.close_block(50, None, "r-1", true, now).unwrap();
        assert!(dir_closed.is_none());
        assert!(dir_persist);

        reg.finish_persisted_write(empty_keys, WriteFinish::Synced);
        assert!(!reg.dir_sync_dirty());
        let (clean_closed, clean_persist) = reg.close_block(50, None, "r-1", true, now).unwrap();
        assert!(clean_closed.is_none());
        assert!(!clean_persist);

        // 3. Saved-only block for an offline plugin must be preserved by live-only close.
        reg.open_block(
            2,
            BlockOpenParams {
                kind: "note".into(),
                id: Some("r-saved".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        reg.save_state(
            1,
            BlockStateSaveParams {
                id: "r-saved".into(),
                state: serde_json::json!({"keep": true}),
            },
            now,
        )
        .unwrap();
        let (saved_bytes, saved_keys) = reg.snapshot_persisted_for_write().unwrap();
        write_blocks_file(&tmp, &saved_bytes).unwrap();
        reg.finish_persisted_write(saved_keys, WriteFinish::Synced);
        let _ = reg.client_gone(1);

        let (saved_closed, saved_persist) =
            reg.close_block(50, None, "r-saved", true, now).unwrap();
        assert!(saved_closed.is_none());
        assert!(!saved_persist);

        let (_, restored) = reg
            .define_type(
                10,
                "plugin:demo".into(),
                BlockTypeDef {
                    id: "note".into(),
                    title: "Note".into(),
                    ..Default::default()
                },
                true,
                now,
            )
            .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].info.id, "r-saved");
        assert_eq!(restored[0].init.saved, serde_json::json!({"keep": true}));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn live_only_close_retry_checks_per_plugin_key_not_id_alone() {
        let mut reg = BlockRegistry::default();
        let now = Instant::now();
        let alpha_key = ("plugin:alpha".to_owned(), "blk-1".to_owned());
        let beta_key = ("plugin:beta".to_owned(), "blk-1".to_owned());

        // Seed plugin:beta's retained saved-only snapshot under "blk-1".
        reg.persisted.insert(
            beta_key.clone(),
            PersistedBlock {
                id: "blk-1".into(),
                plugin: "plugin:beta".into(),
                kind: "note".into(),
                title: "Beta Note".into(),
                icon: None,
                pane: None,
                args: Value::Null,
                saved: serde_json::json!({"owner": "beta"}),
            },
        );
        // Simulate plugin:alpha's ("plugin:alpha", "blk-1") having been removed from memory on a
        // live-only close whose pre-rename write failed, leaving both keys in `on_disk`.
        reg.on_disk.insert(beta_key.clone());
        reg.on_disk.insert(alpha_key.clone());

        let (closed, persist_needed) = reg.close_block(50, None, "blk-1", true, now).unwrap();
        assert!(closed.is_none());
        assert!(
            persist_needed,
            "stale (plugin:alpha, blk-1) on disk must trigger retry even when (plugin:beta, blk-1) is retained"
        );
        assert!(reg.persisted.contains_key(&beta_key));

        // Rewrite drops alpha while preserving beta; retry becomes clean after sync.
        let (_bytes, keys) = reg.snapshot_persisted_for_write().unwrap();
        assert_eq!(keys, [beta_key.clone()].into_iter().collect());
        reg.finish_persisted_write(keys, WriteFinish::Synced);

        let (closed_after, persist_after) =
            reg.close_block(50, None, "blk-1", true, now).unwrap();
        assert!(closed_after.is_none());
        assert!(!persist_after);
        assert!(reg.persisted.contains_key(&beta_key));

        // Same per-key check must apply to `pending_on_disk`.
        reg.pending_on_disk = Some([alpha_key, beta_key.clone()].into_iter().collect());
        let (closed_pending, persist_pending) =
            reg.close_block(50, None, "blk-1", true, now).unwrap();
        assert!(closed_pending.is_none());
        assert!(persist_pending);
        assert!(reg.persisted.contains_key(&beta_key));
    }

    #[test]
    fn failed_init_transitions_to_terminal_state_and_allows_retry_with_saved_state() {
        let mut reg = BlockRegistry::default();
        let now = Instant::now();
        reg.define_type(
            1,
            "plugin:demo".into(),
            BlockTypeDef {
                id: "flaky".into(),
                title: "Flaky".into(),
                icon: None,
                description: None,
                defer_input: true,
            },
            true,
            now,
        )
        .unwrap();
        reg.open_block(
            1,
            BlockOpenParams {
                kind: "flaky".into(),
                id: Some("f-1".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        reg.save_state(
            1,
            BlockStateSaveParams {
                id: "f-1".into(),
                state: serde_json::json!({"draft": "keep-me"}),
            },
            now,
        )
        .unwrap();

        let queued = reg
            .dispatch_key(
                2,
                BlockKeyParams {
                    id: "f-1".into(),
                    key: "a".into(),
                    modifiers: Vec::new(),
                },
                "app".into(),
                now,
            )
            .unwrap();
        assert!(matches!(queued, DispatchOutcome::Queued));

        // Non-owner cannot mark init failed.
        assert!(
            reg.mark_init_failed(2, "f-1", None, Some("spoof".into()))
                .is_err()
        );

        // Owner marks init failed: clears queue, rejects input, preserves saved state.
        let failed = reg
            .mark_init_failed(1, "f-1", None, Some("boom".into()))
            .unwrap();
        assert!(failed.init_failed);
        assert!(!failed.initializing);
        assert_eq!(failed.init_error.as_deref(), Some("boom"));
        assert!(reg.mark_ready(1, "f-1", None).is_err());
        assert!(
            reg.dispatch_key(
                2,
                BlockKeyParams {
                    id: "f-1".into(),
                    key: "b".into(),
                    modifiers: Vec::new(),
                },
                "app".into(),
                now + std::time::Duration::from_millis(120),
            )
            .is_err()
        );

        // Retrying open_block re-runs init with preserved saved state.
        let retried = reg
            .open_block(
                1,
                BlockOpenParams {
                    kind: "flaky".into(),
                    id: Some("f-1".into()),
                    ..Default::default()
                },
                now + std::time::Duration::from_millis(240),
            )
            .unwrap();
        assert!(retried.newly_opened);
        assert!(retried.info.initializing);
        assert!(!retried.info.init_failed);
        assert_eq!(retried.init.saved, serde_json::json!({"draft": "keep-me"}));
    }

    #[test]
    fn stale_generation_init_failed_and_in_flight_queue_bound() {
        let mut reg = BlockRegistry::default();
        let now = Instant::now();
        reg.define_type(
            1,
            "plugin:demo".into(),
            BlockTypeDef {
                id: "bounded".into(),
                title: "Bounded".into(),
                defer_input: true,
                ..Default::default()
            },
            false,
            now,
        )
        .unwrap();

        let first = reg
            .open_block(
                1,
                BlockOpenParams {
                    kind: "bounded".into(),
                    id: Some("b-1".into()),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
        let gen1 = first.init.generation;
        reg.close_block(1, Some("plugin:demo"), "b-1", false, now)
            .unwrap();

        let second = reg
            .open_block(
                1,
                BlockOpenParams {
                    kind: "bounded".into(),
                    id: Some("b-1".into()),
                    ..Default::default()
                },
                now + std::time::Duration::from_millis(100),
            )
            .unwrap();
        let gen2 = second.init.generation;
        assert_ne!(gen1, gen2);

        // Stale generation from first opening cannot poison or mark ready the replacement.
        assert!(
            reg.mark_init_failed(1, "b-1", Some(gen1), Some("old boom".into()))
                .is_err()
        );
        assert!(reg.mark_ready(1, "b-1", Some(gen1)).is_err());

        // Replacement marks ready and accepts up to BLOCK_MAX_IN_FLIGHT_INPUTS, then rejects.
        reg.mark_ready(1, "b-1", Some(gen2)).unwrap();
        for i in 0..BLOCK_MAX_IN_FLIGHT_INPUTS {
            let t = now + std::time::Duration::from_secs(2) + std::time::Duration::from_millis(i as u64 * 120);
            let out = reg
                .dispatch_key(
                    2,
                    BlockKeyParams {
                        id: "b-1".into(),
                        key: format!("k{i}"),
                        modifiers: Vec::new(),
                    },
                    "app".into(),
                    t,
                )
                .unwrap();
            assert!(matches!(out, DispatchOutcome::SendNow(_)));
        }
        let full_t = now + std::time::Duration::from_secs(30);
        let err = reg
            .dispatch_key(
                2,
                BlockKeyParams {
                    id: "b-1".into(),
                    key: "overflow".into(),
                    modifiers: Vec::new(),
                },
                "app".into(),
                full_t,
            )
            .err()
            .expect("full in-flight queue must reject before acknowledging");
        assert!(err.contains("busy"), "unexpected error: {err}");

        // Repeating mark_ready for the current generation must preserve outstanding input credits.
        reg.mark_ready(1, "b-1", Some(gen2)).unwrap();
        let err = reg
            .dispatch_key(
                2,
                BlockKeyParams {
                    id: "b-1".into(),
                    key: "after-repeat-ready".into(),
                    modifiers: Vec::new(),
                },
                "app".into(),
                full_t + std::time::Duration::from_millis(120),
            )
            .err()
            .expect("repeat mark_ready must not reset in-flight input count");
        assert!(err.contains("busy"), "unexpected error: {err}");

        // Stale generation ack is rejected and does not free capacity.
        assert!(reg.ack_inputs(1, "b-1", Some(gen1), 1).is_err());
        assert!(
            reg.dispatch_key(
                2,
                BlockKeyParams {
                    id: "b-1".into(),
                    key: "still-full".into(),
                    modifiers: Vec::new(),
                },
                "app".into(),
                full_t + std::time::Duration::from_millis(240),
            )
            .is_err()
        );

        // Current generation ack frees one slot.
        reg.ack_inputs(1, "b-1", Some(gen2), 1).unwrap();
        assert!(matches!(
            reg.dispatch_key(
                2,
                BlockKeyParams {
                    id: "b-1".into(),
                    key: "fits".into(),
                    modifiers: Vec::new(),
                },
                "app".into(),
                full_t + std::time::Duration::from_millis(360),
            )
            .unwrap(),
            DispatchOutcome::SendNow(_)
        ));
    }
}
