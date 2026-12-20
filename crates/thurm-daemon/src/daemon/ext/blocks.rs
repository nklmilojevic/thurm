//! Full-pane Lua plugin blocks registry with bounded capacity, atomic state persistence,
//! and reload/restart restoration.
//!
//! Locking discipline:
//! - Never perform disk I/O while holding `Ext::blocks`.
//! - Never acquire `Daemon::clients` or `Daemon::panes` while holding `Ext::blocks`.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thurm_proto::PaneId;
use thurm_proto::ext::{
    BLOCK_MAX_OPEN_PER_PLUGIN, BLOCK_MAX_OPEN_TOTAL, BLOCK_MAX_SAVED_STATE_BYTES,
    BLOCK_MAX_TYPES_PER_PLUGIN, BlockClosedNotice, BlockEventParams, BlockInfo, BlockInvokeClose,
    BlockInvokeEvent, BlockInvokeInit, BlockInvokeKey, BlockKeyParams, BlockOpenParams,
    BlockRenderParams, BlockStateSaveParams, BlockTypeDef, BlockTypeInfo, BlockTypesChangedNotice,
    validate_block_event_params, validate_block_key_params, validate_block_open_params,
    validate_block_render_params, validate_block_state_save_params, validate_block_type_def,
    validate_widget_id,
};

const BLOCKS_FILE: &str = "blocks.json";
const MAX_BLOCKS_FILE_BYTES: u64 = 16 * 1024 * 1024;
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

struct BlockTypeRecord {
    owner_client_id: u64,
    info: BlockTypeInfo,
}

struct BlockRecord {
    owner_client_id: u64,
    info: BlockInfo,
    args: Value,
    saved: Value,
}

pub(super) struct OpenedBlock {
    pub(super) info: BlockInfo,
    pub(super) owner_client_id: u64,
    pub(super) init: BlockInvokeInit,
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
    pub(super) persist_snapshot: Option<Vec<u8>>,
}

#[derive(Default)]
pub(super) struct BlockRegistry {
    types: HashMap<(u64, String), BlockTypeRecord>,
    blocks: BTreeMap<String, BlockRecord>,
    persisted: BTreeMap<String, PersistedBlock>,
    seq: u64,
}

impl BlockRegistry {
    pub(super) fn load_from_dir(state_dir: &Path) -> Self {
        let path = state_dir.join(BLOCKS_FILE);
        let mut reg = Self::default();
        if let Some(raw) = read_regular_nofollow(&path, MAX_BLOCKS_FILE_BYTES) {
            match serde_json::from_slice::<PersistedBlocksFile>(&raw) {
                Ok(file) => {
                    for entry in file.blocks {
                        if reg.persisted.len() >= BLOCK_MAX_OPEN_TOTAL {
                            break;
                        }
                        if validate_widget_id(&entry.id).is_err()
                            || validate_widget_id(&entry.kind).is_err()
                            || entry.plugin.is_empty()
                        {
                            continue;
                        }
                        if super::widgets::json_exceeds_bytes(
                            &entry.saved,
                            BLOCK_MAX_SAVED_STATE_BYTES,
                        ) {
                            continue;
                        }
                        reg.persisted.insert(entry.id.clone(), entry);
                    }
                }
                Err(e) => {
                    log::warn!("ignoring unreadable {}: {e}", path.display());
                }
            }
        }
        reg
    }

    fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.seq
    }

    fn encode_persisted(&self) -> Result<Vec<u8>, String> {
        let mut entries: Vec<PersistedBlock> = self.persisted.values().cloned().collect();
        for rec in self.blocks.values() {
            if entries.len() >= BLOCK_MAX_OPEN_TOTAL
                && !self.persisted.contains_key(&rec.info.id)
            {
                break;
            }
            if let Some(existing) = entries.iter_mut().find(|e| e.id == rec.info.id) {
                existing.title = rec.info.title.clone();
                existing.icon = rec.info.icon.clone();
                existing.pane = rec.info.pane;
                existing.args = rec.args.clone();
                existing.saved = rec.saved.clone();
            } else {
                entries.push(PersistedBlock {
                    id: rec.info.id.clone(),
                    plugin: rec.info.plugin.clone(),
                    kind: rec.info.kind.clone(),
                    title: rec.info.title.clone(),
                    icon: rec.info.icon.clone(),
                    pane: rec.info.pane,
                    args: rec.args.clone(),
                    saved: rec.saved.clone(),
                });
            }
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        entries.truncate(BLOCK_MAX_OPEN_TOTAL);
        serde_json::to_vec(&PersistedBlocksFile { blocks: entries }).map_err(|e| e.to_string())
    }

    pub(super) fn define_type(
        &mut self,
        client_id: u64,
        plugin: String,
        def: BlockTypeDef,
    ) -> Result<(BlockTypesChangedNotice, Vec<OpenedBlock>), String> {
        validate_block_type_def(&def)?;
        let key = (client_id, def.id.clone());
        if !self.types.contains_key(&key) {
            let count = self.types.keys().filter(|(cid, _)| *cid == client_id).count();
            if count >= BLOCK_MAX_TYPES_PER_PLUGIN {
                return Err(format!(
                    "plugin block type limit exceeded (max {BLOCK_MAX_TYPES_PER_PLUGIN})"
                ));
            }
        }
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
                info,
            },
        );
        let seq = self.next_seq();
        let notice = BlockTypesChangedNotice {
            seq,
            plugin: Some(plugin.clone()),
        };

        // Restore any persisted blocks matching (plugin, kind) that are not already live.
        let to_restore: Vec<PersistedBlock> = self
            .persisted
            .values()
            .filter(|p| p.plugin == plugin && p.kind == def.id && !self.blocks.contains_key(&p.id))
            .cloned()
            .collect();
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
            let binfo = BlockInfo {
                id: p.id.clone(),
                plugin: p.plugin.clone(),
                kind: p.kind.clone(),
                title: p.title.clone(),
                icon: p.icon.clone(),
                pane: p.pane,
                nodes: Vec::new(),
                dock: Vec::new(),
                updated_seq: seq,
            };
            let init = BlockInvokeInit {
                id: p.id.clone(),
                plugin: p.plugin.clone(),
                kind: p.kind.clone(),
                pane: p.pane,
                args: p.args.clone(),
                saved: p.saved.clone(),
            };
            self.blocks.insert(
                p.id.clone(),
                BlockRecord {
                    owner_client_id: client_id,
                    info: binfo.clone(),
                    args: p.args,
                    saved: p.saved,
                },
            );
            restored.push(OpenedBlock {
                info: binfo,
                owner_client_id: client_id,
                init,
            });
        }

        Ok((notice, restored))
    }

    pub(super) fn undefine_type(
        &mut self,
        client_id: u64,
        plugin: String,
        id: &str,
    ) -> Result<Option<(BlockTypesChangedNotice, Vec<BlockClosedNotice>)>, String> {
        validate_widget_id(id)?;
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
                closed.push(BlockClosedNotice {
                    id: rec.info.id,
                    plugin: rec.info.plugin,
                    kind: rec.info.kind,
                    seq,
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
        params: BlockOpenParams,
    ) -> Result<OpenedBlock, String> {
        validate_block_open_params(&params)?;
        let type_rec = self
            .types
            .values()
            .find(|r| {
                r.info.id == params.kind
                    && match params.plugin.as_deref() {
                        Some(p) => r.info.plugin == p,
                        None => true,
                    }
            })
            .ok_or_else(|| format!("unknown block type {:?}", params.kind))?;
        let owner_client_id = type_rec.owner_client_id;
        let plugin = type_rec.info.plugin.clone();
        let default_title = type_rec.info.title.clone();
        let default_icon = type_rec.info.icon.clone();

        let id = match params.id {
            Some(explicit) => explicit,
            None => loop {
                let candidate = format!("blk-{}", NEXT_BLOCK_ID.fetch_add(1, Ordering::Relaxed));
                if !self.blocks.contains_key(&candidate) && !self.persisted.contains_key(&candidate)
                {
                    break candidate;
                }
            },
        };

        if let Some(existing) = self.blocks.get(&id) {
            if existing.info.plugin != plugin || existing.info.kind != params.kind {
                return Err(format!("block id {id:?} is already in use"));
            }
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
                },
            });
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

        let saved = self
            .persisted
            .get(&id)
            .filter(|p| p.plugin == plugin && p.kind == params.kind)
            .map(|p| p.saved.clone())
            .unwrap_or(Value::Null);
        let args = params.args.unwrap_or(Value::Null);
        let title = params.title.unwrap_or(default_title);
        let seq = self.next_seq();
        let info = BlockInfo {
            id: id.clone(),
            plugin: plugin.clone(),
            kind: params.kind.clone(),
            title,
            icon: default_icon,
            pane: params.pane,
            nodes: Vec::new(),
            dock: Vec::new(),
            updated_seq: seq,
        };
        let init = BlockInvokeInit {
            id: id.clone(),
            plugin,
            kind: params.kind,
            pane: params.pane,
            args: args.clone(),
            saved: saved.clone(),
        };
        self.blocks.insert(
            id,
            BlockRecord {
                owner_client_id,
                info: info.clone(),
                args,
                saved,
            },
        );
        Ok(OpenedBlock {
            info,
            owner_client_id,
            init,
        })
    }

    pub(super) fn close_block(
        &mut self,
        id: &str,
    ) -> Result<(Option<ClosedBlock>, Option<Vec<u8>>), String> {
        validate_widget_id(id)?;
        let had_persisted = self.persisted.remove(id).is_some();
        let Some(rec) = self.blocks.remove(id) else {
            let persist = had_persisted.then(|| self.encode_persisted()).transpose()?;
            return Ok((None, persist));
        };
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
        let persist = had_persisted.then(|| self.encode_persisted()).transpose()?;
        Ok((Some(closed), persist))
    }

    pub(super) fn render_block(
        &mut self,
        client_id: u64,
        params: BlockRenderParams,
    ) -> Result<BlockInfo, String> {
        validate_block_render_params(&params)?;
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
        rec.info.updated_seq = seq;
        Ok(rec.info.clone())
    }

    pub(super) fn save_state(
        &mut self,
        client_id: u64,
        params: BlockStateSaveParams,
    ) -> Result<Vec<u8>, String> {
        validate_block_state_save_params(&params)?;
        {
            let rec = self
                .blocks
                .get_mut(&params.id)
                .ok_or_else(|| format!("unknown block {:?}", params.id))?;
            if rec.owner_client_id != client_id {
                return Err("only the owning plugin may save state for this block".into());
            }
            rec.saved = params.state.clone();
            self.persisted.insert(
                rec.info.id.clone(),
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
        self.encode_persisted()
    }

    pub(super) fn dispatch_event(
        &self,
        params: BlockEventParams,
        source: String,
    ) -> Result<DispatchedBlockEvent, String> {
        validate_block_event_params(&params)?;
        let rec = self
            .blocks
            .get(&params.id)
            .ok_or_else(|| format!("unknown block {:?}", params.id))?;
        Ok(DispatchedBlockEvent {
            owner_client_id: rec.owner_client_id,
            invoke: BlockInvokeEvent {
                id: rec.info.id.clone(),
                kind: rec.info.kind.clone(),
                event: params,
                source,
            },
        })
    }

    pub(super) fn dispatch_key(
        &self,
        params: BlockKeyParams,
        source: String,
    ) -> Result<DispatchedBlockKey, String> {
        validate_block_key_params(&params)?;
        let rec = self
            .blocks
            .get(&params.id)
            .ok_or_else(|| format!("unknown block {:?}", params.id))?;
        Ok(DispatchedBlockKey {
            owner_client_id: rec.owner_client_id,
            invoke: BlockInvokeKey {
                id: rec.info.id.clone(),
                kind: rec.info.kind.clone(),
                key: params.key,
                modifiers: params.modifiers,
                source,
            },
        })
    }

    pub(super) fn client_gone(&mut self, client_id: u64) -> ClientGoneBlocks {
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
        let mut persisted_dirty = false;
        for bid in to_remove {
            if let Some(rec) = self.blocks.remove(&bid) {
                if !rec.saved.is_null() || self.persisted.contains_key(&bid) {
                    self.persisted.insert(
                        rec.info.id.clone(),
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
                    persisted_dirty = true;
                }
                closed.push(BlockClosedNotice {
                    id: rec.info.id,
                    plugin: rec.info.plugin,
                    kind: rec.info.kind,
                    seq: self.next_seq(),
                });
            }
        }
        let persist_snapshot = persisted_dirty
            .then(|| self.encode_persisted().ok())
            .flatten();

        ClientGoneBlocks {
            types_changed,
            closed,
            persist_snapshot,
        }
    }
}

fn read_regular_nofollow(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut buf = Vec::new();
    Read::by_ref(&mut file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if (buf.len() as u64) > max_bytes {
        return None;
    }
    Some(buf)
}

/// Atomically writes `bytes` to `<state_dir>/blocks.json` using exclusive `0o600` temp file,
/// `O_NOFOLLOW`, `fsync`, and `rename`.
pub(super) fn write_blocks_file(state_dir: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(state_dir)?;
    let target = state_dir.join(BLOCKS_FILE);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{BLOCKS_FILE}.tmp.{}.{}.{}", std::process::id(), ts, seq);
    let tmp_path = state_dir.join(&tmp_name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp_path)?;
    let write_res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp_path, &target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    sync_dir_best_effort(state_dir);
    Ok(())
}

fn sync_dir_best_effort(dir: &Path) {
    if let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) {
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW) };
        if fd >= 0 {
            let _ = unsafe { libc::fsync(fd) };
            let _ = unsafe { libc::close(fd) };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use thurm_proto::ext::{BadgeTone, BlockEventKind, WidgetNode};

    use super::*;

    #[test]
    fn block_lifecycle_save_reload_restore_and_close() {
        let tmp = std::env::temp_dir().join(format!(
            "thurm-blocks-test-{}-{}",
            std::process::id(),
            NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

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
                },
            )
            .unwrap();
        assert_eq!(tc.plugin.as_deref(), Some("plugin:demo"));
        assert!(restored.is_empty());

        let opened = reg
            .open_block(BlockOpenParams {
                kind: "board".into(),
                id: Some("b-1".into()),
                args: Some(serde_json::json!({"project": "thurm"})),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(opened.info.id, "b-1");
        assert_eq!(opened.owner_client_id, 10);

        // Wrong owner cannot render or save state.
        assert!(
            reg.render_block(
                99,
                BlockRenderParams {
                    id: "b-1".into(),
                    nodes: vec![],
                    ..Default::default()
                },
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
            )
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
            )
            .unwrap();
        assert_eq!(rendered.title, "Board: Thurm");
        assert_eq!(rendered.nodes.len(), 1);

        let ev = reg
            .dispatch_event(
                BlockEventParams {
                    id: "b-1".into(),
                    kind: BlockEventKind::Tab,
                    control_id: Some("t".into()),
                    tab_id: Some("list".into()),
                    ..Default::default()
                },
                "Thurm.app".into(),
            )
            .unwrap();
        assert_eq!(ev.owner_client_id, 10);
        assert_eq!(ev.invoke.event.tab_id.as_deref(), Some("list"));

        let key = reg
            .dispatch_key(
                BlockKeyParams {
                    id: "b-1".into(),
                    key: "Enter".into(),
                    modifiers: vec!["cmd".into()],
                },
                "Thurm.app".into(),
            )
            .unwrap();
        assert_eq!(key.owner_client_id, 10);

        let bytes = reg
            .save_state(
                10,
                BlockStateSaveParams {
                    id: "b-1".into(),
                    state: serde_json::json!({"active_tab": "list"}),
                },
            )
            .unwrap();
        write_blocks_file(&tmp, &bytes).unwrap();
        let mode = std::fs::metadata(tmp.join(BLOCKS_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        // Plugin unloads -> live types & blocks cleaned up, persisted snapshot retained.
        let gone = reg.client_gone(10);
        assert!(gone.types_changed.is_some());
        assert_eq!(gone.closed.len(), 1);
        assert!(reg.list_types().is_empty());
        assert!(reg.list_blocks().is_empty());

        // Simulate daemon restart: reload from disk, plugin re-defines type -> block restored.
        let mut reloaded = BlockRegistry::load_from_dir(&tmp);
        assert!(reloaded.list_blocks().is_empty());
        let (_, restored) = reloaded
            .define_type(
                20,
                "plugin:demo".into(),
                BlockTypeDef {
                    id: "board".into(),
                    title: "Board".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].info.id, "b-1");
        assert_eq!(restored[0].init.saved, serde_json::json!({"active_tab": "list"}));
        assert_eq!(restored[0].init.args, serde_json::json!({"project": "thurm"}));
        assert_eq!(restored[0].owner_client_id, 20);

        // Explicit close removes both live and persisted entry.
        let (closed, persist) = reloaded.close_block("b-1").unwrap();
        assert!(closed.is_some());
        let bytes = persist.unwrap();
        write_blocks_file(&tmp, &bytes).unwrap();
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
            )
            .unwrap();
        assert!(restored2.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn symlink_blocks_file_is_ignored() {
        let tmp = std::env::temp_dir().join(format!(
            "thurm-blocks-symlink-{}-{}",
            std::process::id(),
            NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let real = tmp.join("real.json");
        std::fs::write(
            &real,
            r#"{"blocks":[{"id":"b-1","plugin":"plugin:x","kind":"k","title":"T"}]}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&real, tmp.join(BLOCKS_FILE)).unwrap();

        let reg = BlockRegistry::load_from_dir(&tmp);
        assert!(reg.persisted.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
