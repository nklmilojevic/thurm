//! Incremental structured transcript reader for coding agents (`CAP_AGENT_STREAM`).
//!
//! Tails the on-disk JSONL transcript of a running agent (Claude Code, Codex, Pi, Antigravity,
//! OpenCode) and normalizes entries into provider-agnostic [`AgentItem`] records for mobile / UI
//! views. Only instantiated while at least one client subscribes to or pages a pane's agent
//! stream.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use serde_json::Value;
use sha2::{Digest, Sha256};
use thurm_proto::{
    AGENT_MEDIA_ALLOWED_MIMES, AGENT_MEDIA_CACHE_MAX_BYTES, AGENT_MEDIA_CHUNK_MAX,
    AGENT_MEDIA_MAX_BYTES, AgentItem, AgentItemKind, AgentItemV2, AgentMediaChunk, AgentMediaRef,
    AgentStreamDelta, AgentStreamSnapshot, AgentStreamV2Delta, AgentStreamV2Snapshot, PaneId,
};

/// Default number of items returned by `SubscribeAgent` / `AgentStreamPage`.
pub const DEFAULT_LIMIT: u32 = 80;
/// Hard ceiling on items per request.
pub const MAX_LIMIT: u32 = 200;
/// Maximum normalized items kept in memory per watched pane. Older items remain
/// accessible on demand via byte-offset checkpoints in [`AgentStream::page`].
const MAX_STORED_ITEMS: usize = 2000;
/// Interval (in emitted items) between byte-offset checkpoints for on-demand history paging.
const CHECKPOINT_STRIDE: u64 = 500;
/// Maximum retained byte-offset checkpoints per stream (thinned by powers of two beyond this).
const MAX_CHECKPOINTS: usize = 128;
/// Cap on remembered tool-call names so checkpoint snapshots stay small.
const MAX_TOOL_NAMES: usize = 256;
/// Maximum bytes read for a single JSONL line (accommodates base64 up to `AGENT_MEDIA_MAX_BYTES`).
const MAX_LINE_BYTES: usize = 36 * 1024 * 1024;
/// Maximum `InlineOrigin` / `PathMediaEntry` index entries retained per pane.
const MAX_MEDIA_INDEX_ENTRIES: usize = 4_096;
/// Maximum inline media payload size re-inserted into the memory cache after evicted re-hydration.
const MAX_REHYDRATE_CACHE_BYTES: usize = 8 * 1024 * 1024;
/// Per-field payload caps to keep mobile / Tailscale frames snappy.
const MAX_TEXT_BYTES: usize = 32 * 1024;
const MAX_THINKING_BYTES: usize = 8 * 1024;
const MAX_DETAIL_BYTES: usize = 16 * 1024;
const MAX_RESULT_BYTES: usize = 4 * 1024;
const MAX_SUMMARY_CHARS: usize = 140;

/// Describes the transcript file currently associated with a pane's agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptSource {
    pub agent_kind: String,
    pub session_id: Option<String>,
    pub path: PathBuf,
}

/// Resolve the on-disk JSONL conversation transcript path for a hooked agent.
pub fn resolve_transcript_path(
    kind: &str,
    hook_path: Option<&str>,
    session_id: Option<&str>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(p) = hook_path.map(str::trim).filter(|s| !s.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.extension().and_then(|e| e.to_str()) != Some("pbtxt") {
            return Some(pb);
        }
    }
    match kind {
        "agy" => agy_transcript_path(hook_path, session_id, home),
        "codex" => codex_transcript_path(session_id, home),
        "opencode" => opencode_transcript_path(session_id, home),
        _ => None,
    }
}

fn opencode_transcript_path(session_id: Option<&str>, home: Option<&Path>) -> Option<PathBuf> {
    opencode_transcript_path_with(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        session_id,
        home,
    )
}

fn opencode_transcript_path_with(
    xdg_state: Option<&std::ffi::OsStr>,
    session_id: Option<&str>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let id = safe_session_id(session_id)?;
    let base = xdg_state
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".local/state")))?;
    Some(base.join("thurm/opencode").join(format!("{id}.jsonl")))
}

fn agy_transcript_path(
    hook_path: Option<&str>,
    session_id: Option<&str>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let id = safe_session_id(session_id)?;
    let app_dir = thurm_config::hooks::agy_app_dir_with_home(hook_path, home)?;
    Some(
        app_dir
            .join("brain")
            .join(id)
            .join(".system_generated/logs/transcript.jsonl"),
    )
}

/// Locate a Codex session rollout file under `$CODEX_HOME/sessions` or `~/.codex/sessions`.
/// Walks newest date directories first, bounded so a large session archive never stalls.
fn codex_transcript_path(session_id: Option<&str>, home: Option<&Path>) -> Option<PathBuf> {
    let id = safe_session_id(session_id)?;
    let base = codex_sessions_dir(home)?;
    if !base.is_dir() {
        return None;
    }
    find_codex_rollout(&base, id, 512)
}

/// Return the Codex sessions directory to watch for rollout creation when a Codex session ID is
/// known but its rollout file does not exist on disk yet.
pub fn codex_discovery_watch_dir(session_id: Option<&str>, home: Option<&Path>) -> Option<PathBuf> {
    let _ = safe_session_id(session_id)?;
    codex_sessions_dir(home)
}

fn codex_sessions_dir(home: Option<&Path>) -> Option<PathBuf> {
    let base = std::env::var_os("CODEX_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".codex")))?
        .join("sessions");
    Some(base)
}

fn find_codex_rollout(dir: &Path, session_id: &str, budget: usize) -> Option<PathBuf> {
    let mut visited = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        visited += 1;
        if visited > budget {
            return None;
        }
        let Ok(rd) = std::fs::read_dir(&cur) else {
            continue;
        };
        let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
        // Sort ascending by filename: push subdirectories in ascending order onto the LIFO stack
        // so `stack.pop()` visits newest year/month/day directories first, then inspect regular
        // `.jsonl` files in descending filename order so newest rollouts are checked first.
        entries.sort_by_key(|e| e.file_name());
        let mut files = Vec::new();
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
        for path in files.into_iter().rev() {
            visited += 1;
            if visited > budget {
                return None;
            }
            if path.is_file()
                && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(session_id))
            {
                return Some(path);
            }
        }
    }
    None
}

use thurm_config::hooks::safe_agy_session_id as safe_session_id;

#[derive(Clone, Debug)]
struct ToolInfo {
    name: String,
    codex_exec: CodexExecution,
}

#[derive(Clone, Debug)]
enum CodexExecution {
    Wrapper(ExecProgress),
    Wait(Option<ExecCell>),
    Other,
    CheckHeader,
    Exit(i64),
}

// The default namespace reserves exec_command from 0.150.0-alpha.1 through
// the latest checked registry, 0.181.0-alpha.33. Unknown builds stay ambiguous.
fn codex_reserves_exec(version: &str) -> bool {
    let number = |s: &str| {
        if s.starts_with('+') || (s.len() > 1 && s.starts_with('0')) {
            return None;
        }
        s.parse::<u32>().ok()
    };
    let Some((minor, patch)) = version.strip_prefix("0.").and_then(|v| v.split_once('.')) else {
        return false;
    };
    match (number(minor), patch.strip_prefix("0-alpha.")) {
        (Some(150..=180), None) => number(patch).is_some(),
        (Some(150..=180), Some(alpha)) => {
            alpha.split('.').all(|n| number(n).is_some_and(|v| v > 0))
        }
        (Some(181), Some(alpha)) => matches!(number(alpha), Some(1..=33)),
        _ => false,
    }
}

/// Keep only possible collisions, never the client's entire tool schema.
#[derive(Clone, Copy, Debug, Default)]
struct CodexCommandOverrides {
    exec: bool,
    wait: bool,
    exec_command: bool,
    write_stdin: bool,
    reserves_exec: bool,
    paginated: bool,
}

impl CodexCommandOverrides {
    fn from_session(meta: &Value) -> Self {
        let mut overrides = Self {
            reserves_exec: meta
                .get("cli_version")
                .and_then(Value::as_str)
                .is_some_and(codex_reserves_exec),
            paginated: meta.get("history_mode").and_then(Value::as_str) == Some("paginated"),
            ..Self::default()
        };
        overrides.observe_catalog(meta.get("dynamic_tools"));
        overrides
    }

    // Codex appends before flushing and publishing. Even a later turn can
    // use the old router, so only durable call evidence resolves a collision.
    fn observe_catalog(&mut self, catalog: Option<&Value>) {
        let Some(tools) = catalog.and_then(Value::as_array) else {
            return;
        };
        for tool in tools {
            if tool.get("type").and_then(Value::as_str) == Some("namespace") {
                if matches!(
                    tool.get("name").and_then(Value::as_str),
                    Some("" | "functions")
                ) && let Some(members) = tool.get("tools").and_then(Value::as_array)
                {
                    for member in members {
                        self.register(member);
                    }
                }
            } else if codex_default_namespace(tool) {
                // Includes older flat definitions with an optional namespace field.
                self.register(tool);
            }
        }
    }

    fn register(&mut self, tool: &Value) {
        match tool.get("name").and_then(Value::as_str) {
            Some("exec") => self.exec = true,
            Some("wait") => self.wait = true,
            Some("exec_command") => self.exec_command = true,
            Some("write_stdin") => self.write_stdin = true,
            _ => {}
        }
    }

    fn is_builtin(self, name: &str) -> bool {
        match name {
            "exec_command" => self.reserves_exec || !self.exec_command,
            // Paginated dynamic replies have their own completion. A real poll's
            // CommandExecution belongs to the launch and cannot identify the poll.
            "write_stdin" => self.paginated || !self.write_stdin,
            _ => false,
        }
    }
}

fn codex_default_namespace(tool: &Value) -> bool {
    tool.get("namespace")
        .is_none_or(|ns| ns.is_null() || matches!(ns.as_str(), Some("" | "functions")))
}

/// Snapshot of parser state immediately before a JSONL line so [`AgentStream::page`] can
/// seek near `before_seq` when scrolling past the in-memory tail window.
#[derive(Clone, Debug)]
struct StreamCheckpoint {
    seq_before: u64,
    offset: u64,
    tool_names: HashMap<String, ToolInfo>,
    tool_names_order: VecDeque<String>,
    agy_pending_calls: VecDeque<(String, String)>,
    codex_overrides: CodexCommandOverrides,
    codex_saw_response_assistant: bool,
}

#[derive(Clone, Debug)]
struct StoredAgentItem {
    item: AgentItemV2,
    v1_text: Option<String>,
}

impl StoredAgentItem {
    fn into_v1(self) -> AgentItem {
        let mut item = self.item;
        if let Some(v1_text) = self.v1_text
            && let AgentItemKind::User { ref mut text } = item.kind
        {
            *text = v1_text;
        }
        item.into_v1()
    }
}

#[derive(Clone, Debug)]
struct InlineMediaBlob {
    mime: String,
    data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) struct InlineOrigin {
    transcript_path_index: usize,
    pub(crate) line_offset: u64,
    pub(crate) mime: String,
    #[allow(dead_code)]
    pub(crate) byte_len: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct InlineOriginLookup {
    pub(crate) transcript_path: PathBuf,
    pub(crate) line_offset: u64,
    #[allow(dead_code)]
    pub(crate) mime: String,
}

#[derive(Clone, Debug)]
pub(crate) struct PathMediaEntry {
    pub(crate) resolved_path: PathBuf,
    pub(crate) cwd: Option<String>,
    #[allow(dead_code)]
    pub(crate) mime: Option<String>,
}

#[derive(Debug)]
struct RecencyEntry<V> {
    value: V,
    seq: u64,
}

/// Amortized O(1) recency-ordered map using sequence-stamped tombstones so hot touches and
/// updates avoid O(N) `VecDeque::iter().position()` + `remove(pos)` scans.
#[derive(Debug)]
struct RecencyMap<V> {
    entries: HashMap<String, RecencyEntry<V>>,
    order: VecDeque<(String, u64)>,
    next_seq: u64,
}

impl<V> RecencyMap<V> {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            next_seq: 0,
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.next_seq = 0;
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn contains_key(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }

    fn get(&self, id: &str) -> Option<&V> {
        self.entries.get(id).map(|e| &e.value)
    }

    fn compact_if_needed(&mut self) {
        let limit = self.entries.len().saturating_mul(2).max(64);
        if self.order.len() > limit {
            self.order.retain(|(k, seq)| {
                self.entries.get(k).is_some_and(|e| e.seq == *seq)
            });
        }
    }

    fn touch(&mut self, id: &str) {
        let Some(entry) = self.entries.get_mut(id) else {
            return;
        };
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        entry.seq = seq;
        self.order.push_back((id.to_owned(), seq));
        self.compact_if_needed();
    }

    fn insert(&mut self, id: &str, value: V) {
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        self.entries
            .insert(id.to_owned(), RecencyEntry { value, seq });
        self.order.push_back((id.to_owned(), seq));
        self.compact_if_needed();
    }

    fn pop_oldest(&mut self) -> Option<(String, V)> {
        while let Some((oldest, seq)) = self.order.pop_front() {
            if self.entries.get(&oldest).is_some_and(|e| e.seq == seq) {
                let removed = self.entries.remove(&oldest)?;
                return Some((oldest, removed.value));
            }
        }
        None
    }

    fn into_ordered(mut self) -> impl Iterator<Item = (String, V)> {
        std::iter::from_fn(move || self.pop_oldest())
    }
}

/// Bounded per-pane ephemeral media cache & lookup registry for [`thurm_proto::Request::ReadAgentMedia`].
#[derive(Debug)]
pub(crate) struct AgentMediaStore {
    retain_inline_bytes: bool,
    inline_blobs: RecencyMap<InlineMediaBlob>,
    inline_bytes: usize,
    inline_origins: RecencyMap<InlineOrigin>,
    transcript_paths: Vec<PathBuf>,
    path_entries: RecencyMap<PathMediaEntry>,
}

impl Default for AgentMediaStore {
    fn default() -> Self {
        Self::new(true)
    }
}

impl AgentMediaStore {
    fn new(retain_inline_bytes: bool) -> Self {
        Self {
            retain_inline_bytes,
            inline_blobs: RecencyMap::new(),
            inline_bytes: 0,
            inline_origins: RecencyMap::new(),
            transcript_paths: Vec::new(),
            path_entries: RecencyMap::new(),
        }
    }

    fn clear(&mut self) {
        self.inline_blobs.clear();
        self.inline_bytes = 0;
        self.inline_origins.clear();
        self.transcript_paths.clear();
        self.path_entries.clear();
    }

    fn intern_transcript_path(&mut self, path: &Path) -> usize {
        if let Some(idx) = self.transcript_paths.iter().position(|p| p == path) {
            return idx;
        }
        let idx = self.transcript_paths.len();
        self.transcript_paths.push(path.to_path_buf());
        idx
    }

    fn touch_inline_lru(&mut self, id: &str) {
        self.inline_blobs.touch(id);
    }

    fn insert_inline_bytes(&mut self, id: &str, mime: &str, data: Vec<u8>, max_entry_bytes: usize) {
        if data.len() > max_entry_bytes || data.len() > AGENT_MEDIA_CACHE_MAX_BYTES {
            return;
        }
        if self.inline_blobs.contains_key(id) {
            self.touch_inline_lru(id);
            return;
        }
        while self.inline_bytes.saturating_add(data.len()) > AGENT_MEDIA_CACHE_MAX_BYTES {
            let Some((_, removed)) = self.inline_blobs.pop_oldest() else {
                break;
            };
            self.inline_bytes = self.inline_bytes.saturating_sub(removed.data.len());
        }
        if self.inline_bytes.saturating_add(data.len()) <= AGENT_MEDIA_CACHE_MAX_BYTES {
            self.inline_bytes += data.len();
            self.inline_blobs.insert(
                id,
                InlineMediaBlob {
                    mime: mime.to_owned(),
                    data,
                },
            );
        }
    }

    fn record_inline_origin(&mut self, id: &str, path: &Path, line_offset: u64, mime: &str, byte_len: u32) {
        let idx = self.intern_transcript_path(path);
        if !self.inline_origins.contains_key(id) {
            while self.inline_origins.len() >= MAX_MEDIA_INDEX_ENTRIES {
                if self.inline_origins.pop_oldest().is_none() {
                    break;
                }
            }
        }
        self.inline_origins.insert(
            id,
            InlineOrigin {
                transcript_path_index: idx,
                line_offset,
                mime: mime.to_owned(),
                byte_len,
            },
        );
    }

    fn record_inline(
        &mut self,
        id: &str,
        mime: &str,
        data: Vec<u8>,
        origin: Option<(&Path, u64)>,
    ) {
        let byte_len = u32::try_from(data.len()).unwrap_or(u32::MAX);
        if let Some((path, line_offset)) = origin {
            self.record_inline_origin(id, path, line_offset, mime, byte_len);
        }
        if self.retain_inline_bytes {
            self.insert_inline_bytes(id, mime, data, AGENT_MEDIA_MAX_BYTES);
        }
    }

    pub(crate) fn rehydrate_insert(&mut self, id: &str, mime: &str, data: Vec<u8>) {
        if self.retain_inline_bytes {
            self.insert_inline_bytes(id, mime, data, MAX_REHYDRATE_CACHE_BYTES);
        }
    }

    fn register_path(&mut self, id: &str, entry: PathMediaEntry) {
        if !self.path_entries.contains_key(id) {
            while self.path_entries.len() >= MAX_MEDIA_INDEX_ENTRIES {
                if self.path_entries.pop_oldest().is_none() {
                    break;
                }
            }
        }
        self.path_entries.insert(id, entry);
    }

    fn merge_from(&mut self, other: AgentMediaStore) {
        for (id, entry) in other.path_entries.into_ordered() {
            self.register_path(&id, entry);
        }
        let other_paths = other.transcript_paths;
        for (id, origin) in other.inline_origins.into_ordered() {
            if let Some(path) = other_paths.get(origin.transcript_path_index) {
                self.record_inline_origin(
                    &id,
                    path,
                    origin.line_offset,
                    &origin.mime,
                    origin.byte_len,
                );
            }
        }
    }

    pub(crate) fn read_inline_chunk(
        &mut self,
        id: &str,
        offset: u64,
        max_bytes: usize,
    ) -> Option<Result<AgentMediaChunk, String>> {
        if offset.checked_add(max_bytes as u64).is_none() {
            return Some(Err("media read range overflow".into()));
        }
        let entry = self.inline_blobs.get(id)?;
        let chunk = match slice_media_bytes(&entry.mime, &entry.data, offset, max_bytes) {
            Ok(c) => c,
            Err(e) => return Some(Err(e)),
        };
        self.touch_inline_lru(id);
        Some(Ok(chunk))
    }

    pub(crate) fn lookup_inline_origin(&self, id: &str) -> Option<InlineOriginLookup> {
        let origin = self.inline_origins.get(id)?;
        let transcript_path = self
            .transcript_paths
            .get(origin.transcript_path_index)?
            .clone();
        Some(InlineOriginLookup {
            transcript_path,
            line_offset: origin.line_offset,
            mime: origin.mime.clone(),
        })
    }

    pub(crate) fn lookup_path(&self, id: &str) -> Option<&PathMediaEntry> {
        self.path_entries.get(id)
    }
}

pub(crate) fn slice_media_bytes(
    mime: &str,
    data: &[u8],
    offset: u64,
    max_bytes: usize,
) -> Result<AgentMediaChunk, String> {
    if max_bytes == 0 || max_bytes > AGENT_MEDIA_CHUNK_MAX as usize {
        return Err("invalid chunk max_bytes".into());
    }
    if offset.checked_add(max_bytes as u64).is_none() {
        return Err("media read range overflow".into());
    }
    let total = data.len() as u64;
    if offset > total {
        return Err("media offset out of range".into());
    }
    let start = offset as usize;
    let end = start.saturating_add(max_bytes).min(data.len());
    Ok(AgentMediaChunk {
        mime: mime.to_owned(),
        data: data[start..end].to_vec(),
        total_bytes: total,
        eof: (end as u64) >= total,
    })
}

/// Live incremental transcript parser for a single pane.
///
/// Sequence numbers (`AgentItem.seq` / `AgentItemV2.seq`) are 1-based and strictly deterministic
/// for a given transcript file: `cwd` only affects display formatting of tool summaries, never
/// which items are emitted or in what order.
#[derive(Debug)]
pub struct AgentStream {
    source: Option<TranscriptSource>,
    offset: u64,
    file_id: Option<(u64, u64)>,
    items: VecDeque<StoredAgentItem>,
    next_seq: u64,
    max_stored_items: usize,
    max_line_bytes: usize,
    checkpoint_stride: u64,
    effective_checkpoint_stride: u64,
    max_checkpoints: usize,
    checkpoints: Vec<StreamCheckpoint>,
    /// Pair results with their display name and Codex execution semantics by call ID.
    tool_names: HashMap<String, ToolInfo>,
    tool_names_order: VecDeque<String>,
    /// FIFO queue of Antigravity `(call_id, name)` entries awaiting their matching `GENERIC` result.
    agy_pending_calls: VecDeque<(String, String)>,
    codex_overrides: CodexCommandOverrides,
    /// Tracks whether Codex `response_item` already emitted assistant text in this session,
    /// avoiding duplicate emissions from `event_msg.agent_message`.
    codex_saw_response_assistant: bool,
    /// True when the stream is driven directly by a live ACP session rather than tailing a JSONL file.
    acp_mode: bool,
    pub(crate) media_store: AgentMediaStore,
}

impl Default for AgentStream {
    fn default() -> Self {
        Self {
            source: None,
            offset: 0,
            file_id: None,
            items: VecDeque::new(),
            next_seq: 0,
            max_stored_items: MAX_STORED_ITEMS,
            max_line_bytes: MAX_LINE_BYTES,
            checkpoint_stride: CHECKPOINT_STRIDE,
            effective_checkpoint_stride: CHECKPOINT_STRIDE,
            max_checkpoints: MAX_CHECKPOINTS,
            checkpoints: Vec::new(),
            tool_names: HashMap::new(),
            tool_names_order: VecDeque::new(),
            agy_pending_calls: VecDeque::new(),
            codex_saw_response_assistant: false,
            codex_overrides: CodexCommandOverrides::default(),
            acp_mode: false,
            media_store: AgentMediaStore::default(),
        }
    }
}

impl AgentStream {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn with_limits(max_stored_items: usize, checkpoint_stride: u64) -> Self {
        let stride = checkpoint_stride.max(1);
        Self {
            max_stored_items: max_stored_items.max(1),
            checkpoint_stride: stride,
            effective_checkpoint_stride: stride,
            ..Self::default()
        }
    }

    #[cfg(test)]
    fn with_checkpoint_limit(mut self, max_checkpoints: usize) -> Self {
        self.max_checkpoints = max_checkpoints.max(1);
        self
    }

    #[cfg(test)]
    fn with_max_line_bytes(mut self, max_line_bytes: usize) -> Self {
        self.max_line_bytes = max_line_bytes.max(1);
        self
    }

    fn record_tool(&mut self, call_id: &str, name: &str, codex_exec: bool) {
        if call_id.is_empty() {
            return;
        }
        if !self.tool_names.contains_key(call_id) {
            self.tool_names_order.push_back(call_id.to_owned());
        }
        self.tool_names.insert(
            call_id.to_owned(),
            ToolInfo {
                name: name.to_owned(),
                codex_exec: if codex_exec {
                    CodexExecution::CheckHeader
                } else {
                    CodexExecution::Other
                },
            },
        );
        while self.tool_names.len() > MAX_TOOL_NAMES {
            if let Some(old) = self.tool_names_order.pop_front() {
                self.tool_names.remove(&old);
            } else {
                break;
            }
        }
    }

    /// Synchronize with the pane's current transcript source, returning a v1 delta when the
    /// session switched/reset or new items were appended.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn sync(
        &mut self,
        pane: PaneId,
        source: Option<TranscriptSource>,
        cwd: Option<&str>,
    ) -> Option<AgentStreamDelta> {
        self.sync_v1_v2(pane, source, cwd).map(|(v1, _)| v1)
    }

    /// Synchronize with the pane's current transcript source, returning a v2 delta (carrying
    /// [`AgentMediaRef`] attachments) when the session switched/reset or new items were appended.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn sync_v2(
        &mut self,
        pane: PaneId,
        source: Option<TranscriptSource>,
        cwd: Option<&str>,
    ) -> Option<AgentStreamV2Delta> {
        self.sync_v1_v2(pane, source, cwd).map(|(_, v2)| v2)
    }

    /// Synchronize with the pane's current transcript source and project both v1 and v2 deltas
    /// (preserving `v1_text` on v1 while stripping standalone upload tokens on v2).
    pub fn sync_v1_v2(
        &mut self,
        pane: PaneId,
        source: Option<TranscriptSource>,
        cwd: Option<&str>,
    ) -> Option<(AgentStreamDelta, AgentStreamV2Delta)> {
        if self.acp_mode {
            return None;
        }
        let changed = match (&self.source, &source) {
            (Some(a), Some(b)) => a.path != b.path || a.agent_kind != b.agent_kind,
            (None, None) => false,
            _ => true,
        };

        if changed {
            self.reset(source);
            self.poll(cwd);
            let (stored, has_more) = self.slice_stored(None, Some(DEFAULT_LIMIT));
            let agent_kind = self.source.as_ref().map(|s| s.agent_kind.clone());
            let session_id = self.source.as_ref().and_then(|s| s.session_id.clone());
            let supported = self.source.is_some();
            let v1 = AgentStreamDelta {
                pane,
                supported,
                agent_kind: agent_kind.clone(),
                session_id: session_id.clone(),
                reset: true,
                items: stored.iter().cloned().map(StoredAgentItem::into_v1).collect(),
                has_more,
                total_items: self.next_seq,
            };
            let v2 = AgentStreamV2Delta {
                pane,
                supported,
                agent_kind,
                session_id,
                reset: true,
                items: stored.into_iter().map(|s| s.item).collect(),
                has_more,
                total_items: self.next_seq,
            };
            return Some((v1, v2));
        }

        if let (Some(cur), Some(next)) = (&mut self.source, &source)
            && cur.session_id != next.session_id
            && next.session_id.is_some()
        {
            cur.session_id = next.session_id.clone();
        }

        let (reset, added) = self.poll(cwd);
        let agent_kind = self.source.as_ref().map(|s| s.agent_kind.clone());
        let session_id = self.source.as_ref().and_then(|s| s.session_id.clone());
        let supported = self.source.is_some();
        if reset {
            let (stored, has_more) = self.slice_stored(None, Some(DEFAULT_LIMIT));
            let v1 = AgentStreamDelta {
                pane,
                supported,
                agent_kind: agent_kind.clone(),
                session_id: session_id.clone(),
                reset: true,
                items: stored.iter().cloned().map(StoredAgentItem::into_v1).collect(),
                has_more,
                total_items: self.next_seq,
            };
            let v2 = AgentStreamV2Delta {
                pane,
                supported,
                agent_kind,
                session_id,
                reset: true,
                items: stored.into_iter().map(|s| s.item).collect(),
                has_more,
                total_items: self.next_seq,
            };
            return Some((v1, v2));
        }
        if added.is_empty() {
            return None;
        }
        let v1 = AgentStreamDelta {
            pane,
            supported,
            agent_kind: agent_kind.clone(),
            session_id: session_id.clone(),
            reset: false,
            items: added.iter().cloned().map(StoredAgentItem::into_v1).collect(),
            has_more: false,
            total_items: self.next_seq,
        };
        let v2 = AgentStreamV2Delta {
            pane,
            supported,
            agent_kind,
            session_id,
            reset: false,
            items: added.into_iter().map(|s| s.item).collect(),
            has_more: false,
            total_items: self.next_seq,
        };
        Some((v1, v2))
    }

    /// Build a v1 snapshot slice from the in-memory tail window.
    pub fn snapshot(
        &self,
        pane: PaneId,
        before_seq: Option<u64>,
        limit: Option<u32>,
    ) -> AgentStreamSnapshot {
        let (stored, has_more) = self.slice_stored(before_seq, limit);
        AgentStreamSnapshot {
            pane,
            supported: self.source.is_some(),
            agent_kind: self.source.as_ref().map(|s| s.agent_kind.clone()),
            session_id: self.source.as_ref().and_then(|s| s.session_id.clone()),
            items: stored.into_iter().map(StoredAgentItem::into_v1).collect(),
            has_more,
            total_items: self.next_seq,
        }
    }

    /// Build a v2 snapshot slice from the in-memory tail window.
    pub fn snapshot_v2(
        &self,
        pane: PaneId,
        before_seq: Option<u64>,
        limit: Option<u32>,
    ) -> AgentStreamV2Snapshot {
        let (stored, has_more) = self.slice_stored(before_seq, limit);
        AgentStreamV2Snapshot {
            pane,
            supported: self.source.is_some(),
            agent_kind: self.source.as_ref().map(|s| s.agent_kind.clone()),
            session_id: self.source.as_ref().and_then(|s| s.session_id.clone()),
            items: stored.into_iter().map(|s| s.item).collect(),
            has_more,
            total_items: self.next_seq,
        }
    }

    /// Build a v1 page snapshot for `Request::AgentStreamPage`.
    pub fn page(
        &mut self,
        pane: PaneId,
        before_seq: Option<u64>,
        limit: Option<u32>,
        cwd: Option<&str>,
    ) -> AgentStreamSnapshot {
        let (stored, has_more) = self.page_stored(before_seq, limit, cwd);
        AgentStreamSnapshot {
            pane,
            supported: self.source.is_some(),
            agent_kind: self.source.as_ref().map(|s| s.agent_kind.clone()),
            session_id: self.source.as_ref().and_then(|s| s.session_id.clone()),
            items: stored.into_iter().map(StoredAgentItem::into_v1).collect(),
            has_more,
            total_items: self.next_seq,
        }
    }

    /// Build a v2 page snapshot for `Request::AgentStreamPageV2`, falling back to an on-demand
    /// checkpointed file scan when `before_seq` reaches older than the in-memory window and
    /// merging discovered `Path` / `InlineOrigin` registrations back into `self.media_store`.
    pub fn page_v2(
        &mut self,
        pane: PaneId,
        before_seq: Option<u64>,
        limit: Option<u32>,
        cwd: Option<&str>,
    ) -> AgentStreamV2Snapshot {
        let (stored, has_more) = self.page_stored(before_seq, limit, cwd);
        AgentStreamV2Snapshot {
            pane,
            supported: self.source.is_some(),
            agent_kind: self.source.as_ref().map(|s| s.agent_kind.clone()),
            session_id: self.source.as_ref().and_then(|s| s.session_id.clone()),
            items: stored.into_iter().map(|s| s.item).collect(),
            has_more,
            total_items: self.next_seq,
        }
    }

    /// Reset this stream into live ACP mode and emit reset deltas for v1/v2 subscribers.
    pub fn reset_acp(
        &mut self,
        pane: PaneId,
        agent_kind: String,
        session_id: Option<String>,
    ) -> (AgentStreamDelta, AgentStreamV2Delta) {
        self.reset(Some(TranscriptSource {
            agent_kind: agent_kind.clone(),
            session_id: session_id.clone(),
            path: PathBuf::new(),
        }));
        self.acp_mode = true;
        let v1 = AgentStreamDelta {
            pane,
            supported: true,
            agent_kind: Some(agent_kind.clone()),
            session_id: session_id.clone(),
            reset: true,
            items: Vec::new(),
            has_more: false,
            total_items: 0,
        };
        let v2 = AgentStreamV2Delta {
            pane,
            supported: true,
            agent_kind: Some(agent_kind),
            session_id,
            reset: true,
            items: Vec::new(),
            has_more: false,
            total_items: 0,
        };
        (v1, v2)
    }

    /// Whether this stream is currently driven by a live ACP session rather than a JSONL file.
    pub fn is_acp_mode(&self) -> bool {
        self.acp_mode
    }

    /// Leave live ACP mode so subsequent [`Self::sync_v1_v2`] calls resume transcript detection.
    ///
    /// Keeps the in-memory ACP items visible until the next sync switches to a real transcript
    /// (or `None`). Returns `true` if the stream had been in ACP mode.
    pub fn exit_acp_mode(&mut self) -> bool {
        let was_acp = self.acp_mode;
        self.acp_mode = false;
        was_acp
    }

    fn is_in_memory_only(&self) -> bool {
        self.acp_mode
            || self
                .source
                .as_ref()
                .is_some_and(|s| s.path.as_os_str().is_empty())
    }

    /// Append a normalized item from a live ACP session and return incremental v1/v2 deltas.
    pub fn push_acp_item(
        &mut self,
        pane: PaneId,
        kind: AgentItemKind,
        timestamp_ms: Option<u64>,
    ) -> (AgentStreamDelta, AgentStreamV2Delta) {
        self.acp_mode = true;
        self.next_seq = self.next_seq.saturating_add(1);
        let item = AgentItemV2 {
            seq: self.next_seq,
            timestamp_ms,
            kind,
            attachments: Vec::new(),
        };
        let stored = StoredAgentItem {
            item: item.clone(),
            v1_text: None,
        };
        if self.items.len() >= self.max_stored_items {
            self.items.pop_front();
        }
        self.items.push_back(stored.clone());
        let agent_kind = self.source.as_ref().map(|s| s.agent_kind.clone());
        let session_id = self.source.as_ref().and_then(|s| s.session_id.clone());
        let v1 = AgentStreamDelta {
            pane,
            supported: true,
            agent_kind: agent_kind.clone(),
            session_id: session_id.clone(),
            reset: false,
            items: vec![stored.into_v1()],
            has_more: false,
            total_items: self.next_seq,
        };
        let v2 = AgentStreamV2Delta {
            pane,
            supported: true,
            agent_kind,
            session_id,
            reset: false,
            items: vec![item],
            has_more: false,
            total_items: self.next_seq,
        };
        (v1, v2)
    }

    fn page_stored(
        &mut self,
        before_seq: Option<u64>,
        limit: Option<u32>,
        cwd: Option<&str>,
    ) -> (Vec<StoredAgentItem>, bool) {
        if self.is_in_memory_only() {
            return self.slice_stored(before_seq, limit);
        }
        let Some(bs) = before_seq else {
            return self.slice_stored(None, limit);
        };
        let first_in_mem = self.items.front().map_or(1, |i| i.item.seq);
        if first_in_mem <= 1 {
            return self.slice_stored(Some(bs), limit);
        }
        let cap = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize;
        let target_end = bs.min(self.next_seq.saturating_add(1));
        if target_end <= 1 {
            return (Vec::new(), false);
        }
        let target_start = target_end.saturating_sub(cap as u64).max(1);
        if target_start >= first_in_mem {
            return self.slice_stored(Some(bs), limit);
        }

        let Some(source) = self.source.clone() else {
            return self.slice_stored(Some(bs), limit);
        };
        let items = match self.read_range_from_disk(&source, target_start, target_end, cap, cwd) {
            Some((items, replay_store)) => {
                self.media_store.merge_from(replay_store);
                items
            }
            None => self.slice_stored(Some(bs), limit).0,
        };
        let has_more = items.first().is_some_and(|i| i.item.seq > 1);
        (items, has_more)
    }

    fn read_range_from_disk(
        &self,
        source: &TranscriptSource,
        target_start: u64,
        target_end: u64,
        cap: usize,
        cwd: Option<&str>,
    ) -> Option<(Vec<StoredAgentItem>, AgentMediaStore)> {
        let (mut f, meta) = crate::transcript::open_regular_file(&source.path)?;
        if self.file_id.is_none() || self.file_id != file_identity(&meta) || meta.len() < self.offset
        {
            return None;
        }
        let cp = self
            .checkpoints
            .iter()
            .rfind(|c| c.seq_before < target_start);
        let mut replay = AgentStream::new();
        replay.max_stored_items = cap.max(1);
        replay.max_line_bytes = self.max_line_bytes;
        replay.media_store = AgentMediaStore::new(false);
        let mut cur_offset = 0u64;
        if let Some(cp) = cp {
            f.seek(SeekFrom::Start(cp.offset)).ok()?;
            cur_offset = cp.offset;
            replay.next_seq = cp.seq_before;
            replay.tool_names = cp.tool_names.clone();
            replay.tool_names_order = cp.tool_names_order.clone();
            replay.agy_pending_calls = cp.agy_pending_calls.clone();
            replay.codex_saw_response_assistant = cp.codex_saw_response_assistant;
            replay.codex_overrides = cp.codex_overrides;
        }
        let mut reader = BufReader::new(f);
        let mut line = Vec::new();
        let mut window: VecDeque<StoredAgentItem> = VecDeque::with_capacity(cap.min(256));
        let mut added = Vec::new();
        while replay.next_seq < target_end.saturating_sub(1) {
            let line_offset = cur_offset;
            match read_bounded_line(&mut reader, &mut line, replay.max_line_bytes) {
                Ok(BoundedLine::Complete(n)) => {
                    cur_offset += n as u64;
                    added.clear();
                    replay.consume_line(
                        &source.agent_kind,
                        &source.path,
                        line_offset,
                        &line,
                        cwd,
                        &mut added,
                    );
                    if line.capacity() > 1024 * 1024 {
                        line = Vec::new();
                    }
                    for stored in added.drain(..) {
                        if stored.item.seq >= target_end {
                            break;
                        }
                        if stored.item.seq >= target_start {
                            if window.len() >= cap {
                                window.pop_front();
                            }
                            window.push_back(stored);
                        }
                    }
                }
                Ok(BoundedLine::Oversized(skipped)) => {
                    cur_offset += skipped;
                    continue;
                }
                Ok(BoundedLine::Eof | BoundedLine::Incomplete) | Err(_) => break,
            }
        }
        Some((window.into_iter().collect(), replay.media_store))
    }

    fn reset(&mut self, source: Option<TranscriptSource>) {
        self.source = source;
        self.offset = 0;
        self.file_id = None;
        self.items.clear();
        self.next_seq = 0;
        self.effective_checkpoint_stride = self.checkpoint_stride;
        self.checkpoints.clear();
        self.tool_names.clear();
        self.tool_names_order.clear();
        self.agy_pending_calls.clear();
        self.codex_saw_response_assistant = false;
        self.codex_overrides = CodexCommandOverrides::default();
        self.acp_mode = false;
        self.media_store.clear();
    }

    fn slice_stored(&self, before_seq: Option<u64>, limit: Option<u32>) -> (Vec<StoredAgentItem>, bool) {
        let cap = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize;
        let end = match before_seq {
            Some(seq) => self.items.partition_point(|s| s.item.seq < seq),
            None => self.items.len(),
        };
        let start = end.saturating_sub(cap);
        let items: Vec<StoredAgentItem> = self.items.range(start..end).cloned().collect();
        let has_more = if self.is_in_memory_only() {
            start > 0
        } else {
            match items.first() {
                Some(first) => first.item.seq > 1,
                None => before_seq.is_some_and(|bs| bs > 1) && self.next_seq > 0,
            }
        };
        (items, has_more)
    }

    /// Incrementally read newly appended complete JSONL lines.
    /// Returns `(truncated_or_replaced_and_reset, newly_parsed_items)`.
    fn poll(&mut self, cwd: Option<&str>) -> (bool, Vec<StoredAgentItem>) {
        let Some(source) = self.source.clone() else {
            return (false, Vec::new());
        };
        let Ok(meta) = std::fs::metadata(&source.path) else {
            return (false, Vec::new());
        };
        if !meta.file_type().is_file() {
            return (false, Vec::new());
        }
        let meta_file_id = file_identity(&meta);
        if meta.len() == self.offset && meta_file_id.is_some() && meta_file_id == self.file_id {
            return (false, Vec::new());
        }
        let Some((mut f, fmeta)) = crate::transcript::open_regular_file(&source.path) else {
            return (false, Vec::new());
        };
        let len = fmeta.len();
        let cur_file_id = file_identity(&fmeta);
        let inode_changed = matches!(
            (self.file_id, cur_file_id),
            (Some(prev), Some(cur)) if prev != cur
        );
        let mut did_reset = false;
        if inode_changed || len < self.offset {
            self.reset(Some(source.clone()));
            did_reset = true;
        }
        self.file_id = cur_file_id;
        if len == self.offset || f.seek(SeekFrom::Start(self.offset)).is_err() {
            return (did_reset, Vec::new());
        }
        let mut reader = BufReader::new(f);
        let mut line = Vec::new();
        let mut added = Vec::new();
        loop {
            let line_start = self.offset;
            match read_bounded_line(&mut reader, &mut line, self.max_line_bytes) {
                Ok(BoundedLine::Complete(n)) => {
                    if self.next_seq > 0
                        && self.checkpoints.last().is_none_or(|cp| {
                            self.next_seq.saturating_sub(cp.seq_before)
                                >= self.effective_checkpoint_stride
                        })
                    {
                        self.checkpoints.push(StreamCheckpoint {
                            seq_before: self.next_seq,
                            offset: line_start,
                            tool_names: self.tool_names.clone(),
                            tool_names_order: self.tool_names_order.clone(),
                            agy_pending_calls: self.agy_pending_calls.clone(),
                            codex_saw_response_assistant: self.codex_saw_response_assistant,
                            codex_overrides: self.codex_overrides,
                        });
                        if self.checkpoints.len() > self.max_checkpoints {
                            let last = self.checkpoints.len() - 1;
                            if self.max_checkpoints <= 1 {
                                self.checkpoints.drain(..last);
                            } else {
                                let mut idx = 0usize;
                                self.checkpoints.retain(|_| {
                                    let keep = idx.is_multiple_of(2) || idx == last;
                                    idx += 1;
                                    keep
                                });
                            }
                            self.effective_checkpoint_stride =
                                self.effective_checkpoint_stride.saturating_mul(2);
                        }
                    }
                    self.offset += n as u64;
                    self.consume_line(
                        &source.agent_kind,
                        &source.path,
                        line_start,
                        &line,
                        cwd,
                        &mut added,
                    );
                    if line.capacity() > 1024 * 1024 {
                        line = Vec::new();
                    }
                }
                Ok(BoundedLine::Oversized(skipped)) => {
                    self.offset += skipped;
                }
                Ok(BoundedLine::Eof | BoundedLine::Incomplete) | Err(_) => break,
            }
        }
        (did_reset, added)
    }

    fn push_item(
        &mut self,
        timestamp_ms: Option<u64>,
        kind: AgentItemKind,
        attachments: Vec<AgentMediaRef>,
        v1_text: Option<String>,
        added: &mut Vec<StoredAgentItem>,
    ) {
        self.next_seq += 1;
        let stored = StoredAgentItem {
            item: AgentItemV2 {
                seq: self.next_seq,
                timestamp_ms,
                kind,
                attachments,
            },
            v1_text,
        };
        if self.items.len() >= self.max_stored_items {
            self.items.pop_front();
        }
        self.items.push_back(stored.clone());
        added.push(stored);
    }

    fn push_kind(
        &mut self,
        timestamp_ms: Option<u64>,
        kind: AgentItemKind,
        added: &mut Vec<StoredAgentItem>,
    ) {
        self.push_item(timestamp_ms, kind, Vec::new(), None, added);
    }

    fn consume_line(
        &mut self,
        kind: &str,
        transcript_path: &Path,
        line_offset: u64,
        line: &[u8],
        cwd: Option<&str>,
        added: &mut Vec<StoredAgentItem>,
    ) {
        let Ok(val) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let origin = (transcript_path, line_offset);
        match kind {
            "claude" => self.parse_claude(&val, cwd, origin, added),
            "pi" => self.parse_pi(&val, cwd, origin, added),
            "codex" => self.parse_codex(&val, cwd, origin, added),
            "agy" => self.parse_agy(&val, cwd, origin, added),
            "opencode" => self.parse_opencode(&val, cwd, origin, added),
            _ => self.parse_claude(&val, cwd, origin, added),
        }
    }

    fn parse_claude(
        &mut self,
        val: &Value,
        cwd: Option<&str>,
        origin: (&Path, u64),
        added: &mut Vec<StoredAgentItem>,
    ) {
        let Some(rec_type) = val.get("type").and_then(Value::as_str) else {
            return;
        };
        if val
            .get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return;
        }
        let ts = parse_timestamp_ms(val.get("timestamp"));
        let effective_cwd = val.get("cwd").and_then(Value::as_str).or(cwd);

        match rec_type {
            "user" => {
                if val.get("interruptedMessageId").is_some() {
                    self.push_kind(
                        ts,
                        AgentItemKind::Notice {
                            text: "Interrupted by user".into(),
                            is_error: false,
                        },
                        added,
                    );
                    return;
                }
                let Some(content) = val.get("message").and_then(|m| m.get("content")) else {
                    return;
                };
                match content {
                    Value::String(text) => {
                        if let Some(clean) = clean_user_prompt(text) {
                            let (v1_full, _) = truncate_str(&clean, MAX_TEXT_BYTES);
                            let mut attachments = Vec::new();
                            let v2_clean = extract_user_prompt_images(
                                &clean,
                                cwd,
                                &mut self.media_store,
                                &mut attachments,
                            );
                            let (v2_text, _) = truncate_str(&v2_clean, MAX_TEXT_BYTES);
                            let v1_text = (v2_text != v1_full).then_some(v1_full);
                            self.push_item(
                                ts,
                                AgentItemKind::User { text: v2_text },
                                attachments,
                                v1_text,
                                added,
                            );
                        }
                    }
                    Value::Array(blocks) => {
                        let mut pending_user_images = Vec::new();
                        let mut first_user_idx_in_added: Option<usize> = None;
                        for block in blocks {
                            let Some(btype) = block.get("type").and_then(Value::as_str) else {
                                continue;
                            };
                            match btype {
                                "text" => {
                                    if let Some(t) = block.get("text").and_then(Value::as_str)
                                        && let Some(clean) = clean_user_prompt(t)
                                    {
                                        let (v1_full, _) = truncate_str(&clean, MAX_TEXT_BYTES);
                                        let mut attachments = Vec::new();
                                        for m in pending_user_images.drain(..) {
                                            push_unique_media_ref(&mut attachments, m);
                                        }
                                        let v2_clean = extract_user_prompt_images(
                                            &clean,
                                            cwd,
                                            &mut self.media_store,
                                            &mut attachments,
                                        );
                                        let (v2_text, _) = truncate_str(&v2_clean, MAX_TEXT_BYTES);
                                        let v1_text = (v2_text != v1_full).then_some(v1_full);
                                        if first_user_idx_in_added.is_none() {
                                            first_user_idx_in_added = Some(added.len());
                                        }
                                        self.push_item(
                                            ts,
                                            AgentItemKind::User { text: v2_text },
                                            attachments,
                                            v1_text,
                                            added,
                                        );
                                    }
                                }
                                "image" => {
                                    if let Some(media) = extract_media_from_block(
                                        block,
                                        cwd,
                                        Some(origin),
                                        &mut self.media_store,
                                    ) {
                                        push_unique_media_ref(&mut pending_user_images, media);
                                    }
                                }
                                "tool_result" => {
                                    let call_id = block
                                        .get("tool_use_id")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_owned();
                                    let is_error = block
                                        .get("is_error")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    let mut result_images = Vec::new();
                                    if let Some(Value::Array(res_blocks)) = block.get("content") {
                                        for rb in res_blocks {
                                            if matches!(
                                                rb.get("type").and_then(Value::as_str),
                                                Some("image" | "file")
                                            ) && let Some(media) = extract_media_from_block(
                                                rb,
                                                cwd,
                                                Some(origin),
                                                &mut self.media_store,
                                            ) {
                                                push_unique_media_ref(&mut result_images, media);
                                            }
                                        }
                                    }
                                    let raw = extract_tool_result_text(block.get("content"));
                                    let (output, truncated) =
                                        truncate_str(raw.trim(), MAX_RESULT_BYTES);
                                    let name =
                                        self.tool_names.get(&call_id).map(|t| t.name.clone());
                                    self.push_item(
                                        ts,
                                        AgentItemKind::ToolResult {
                                            call_id,
                                            name,
                                            output,
                                            is_error,
                                            truncated,
                                        },
                                        result_images,
                                        None,
                                        added,
                                    );
                                }
                                _ => {}
                            }
                        }
                        if !pending_user_images.is_empty() {
                            if let Some(idx) = first_user_idx_in_added
                                && let Some(stored) = added.get_mut(idx)
                            {
                                for m in pending_user_images {
                                    push_unique_media_ref(&mut stored.item.attachments, m);
                                }
                                if let Some(mem) =
                                    self.items.iter_mut().find(|i| i.item.seq == stored.item.seq)
                                {
                                    mem.item.attachments = stored.item.attachments.clone();
                                }
                            } else {
                                self.push_item(
                                    ts,
                                    AgentItemKind::User {
                                        text: String::new(),
                                    },
                                    pending_user_images,
                                    None,
                                    added,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            "assistant" => {
                let Some(blocks) = val
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                else {
                    return;
                };
                let mut pending_assistant_images = Vec::new();
                let mut first_assistant_idx_in_added: Option<usize> = None;
                for block in blocks {
                    let Some(btype) = block.get("type").and_then(Value::as_str) else {
                        continue;
                    };
                    match btype {
                        "thinking" => {
                            if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                                let trimmed = t.trim();
                                if !trimmed.is_empty() {
                                    let (text, _) = truncate_str(trimmed, MAX_THINKING_BYTES);
                                    self.push_kind(ts, AgentItemKind::Thinking { text }, added);
                                }
                            }
                        }
                        "text" => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                let trimmed = t.trim();
                                if !trimmed.is_empty() {
                                    let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                                    let mut attachments = Vec::new();
                                    for m in pending_assistant_images.drain(..) {
                                        push_unique_media_ref(&mut attachments, m);
                                    }
                                    extract_markdown_images(
                                        &text,
                                        cwd,
                                        &mut self.media_store,
                                        &mut attachments,
                                    );
                                    if first_assistant_idx_in_added.is_none() {
                                        first_assistant_idx_in_added = Some(added.len());
                                    }
                                    self.push_item(
                                        ts,
                                        AgentItemKind::Assistant { text },
                                        attachments,
                                        None,
                                        added,
                                    );
                                }
                            }
                        }
                        "image" => {
                            if let Some(media) = extract_media_from_block(
                                block,
                                cwd,
                                Some(origin),
                                &mut self.media_store,
                            ) {
                                push_unique_media_ref(&mut pending_assistant_images, media);
                            }
                        }
                        "tool_use" => {
                            let call_id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("Tool")
                                .to_owned();
                            let input = block.get("input").unwrap_or(&Value::Null);
                            self.record_tool(&call_id, &name, false);
                            let (summary, detail, is_diff) =
                                format_tool_call(&name, input, effective_cwd);
                            self.push_kind(
                                ts,
                                AgentItemKind::ToolCall {
                                    call_id,
                                    name,
                                    summary,
                                    detail,
                                    is_diff,
                                },
                                added,
                            );
                        }
                        _ => {}
                    }
                }
                if !pending_assistant_images.is_empty() {
                    if let Some(idx) = first_assistant_idx_in_added
                        && let Some(stored) = added.get_mut(idx)
                    {
                        for m in pending_assistant_images {
                            push_unique_media_ref(&mut stored.item.attachments, m);
                        }
                        if let Some(mem) =
                            self.items.iter_mut().find(|i| i.item.seq == stored.item.seq)
                        {
                            mem.item.attachments = stored.item.attachments.clone();
                        }
                    } else {
                        self.push_item(
                            ts,
                            AgentItemKind::Assistant {
                                text: String::new(),
                            },
                            pending_assistant_images,
                            None,
                            added,
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn parse_pi(
        &mut self,
        val: &Value,
        cwd: Option<&str>,
        origin: (&Path, u64),
        added: &mut Vec<StoredAgentItem>,
    ) {
        if val.get("type").and_then(Value::as_str) != Some("message") {
            return;
        }
        let Some(msg) = val.get("message") else {
            return;
        };
        let Some(role) = msg.get("role").and_then(Value::as_str) else {
            return;
        };
        let ts = parse_timestamp_ms(msg.get("timestamp").or_else(|| val.get("timestamp")));

        match role {
            "user" => {
                let mut attachments = Vec::new();
                if let Some(Value::Array(blocks)) = msg.get("content") {
                    for block in blocks {
                        if matches!(
                            block.get("type").and_then(Value::as_str),
                            Some("image" | "file")
                        ) && let Some(media) = extract_media_from_block(
                            block,
                            cwd,
                            Some(origin),
                            &mut self.media_store,
                        ) {
                            push_unique_media_ref(&mut attachments, media);
                        }
                    }
                }
                let text = extract_content_text(msg.get("content"));
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let (v1_full, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                    let v2_clean = extract_user_prompt_images(
                        trimmed,
                        cwd,
                        &mut self.media_store,
                        &mut attachments,
                    );
                    let (v2_text, _) = truncate_str(&v2_clean, MAX_TEXT_BYTES);
                    let v1_text = (v2_text != v1_full).then_some(v1_full);
                    self.push_item(
                        ts,
                        AgentItemKind::User { text: v2_text },
                        attachments,
                        v1_text,
                        added,
                    );
                } else if !attachments.is_empty() {
                    self.push_item(
                        ts,
                        AgentItemKind::User {
                            text: String::new(),
                        },
                        attachments,
                        None,
                        added,
                    );
                }
            }
            "assistant" => {
                let mut pending_assistant_images = Vec::new();
                let mut first_assistant_idx_in_added: Option<usize> = None;
                if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                    for block in blocks {
                        let Some(btype) = block.get("type").and_then(Value::as_str) else {
                            continue;
                        };
                        match btype {
                            "thinking" => {
                                if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                                    let trimmed = t.trim();
                                    if !trimmed.is_empty() {
                                        let (text, _) = truncate_str(trimmed, MAX_THINKING_BYTES);
                                        self.push_kind(ts, AgentItemKind::Thinking { text }, added);
                                    }
                                }
                            }
                            "text" => {
                                if let Some(t) = block.get("text").and_then(Value::as_str) {
                                    let trimmed = t.trim();
                                    if !trimmed.is_empty() {
                                        let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                                        let mut attachments = Vec::new();
                                        extract_markdown_images(
                                            &text,
                                            cwd,
                                            &mut self.media_store,
                                            &mut attachments,
                                        );
                                        if first_assistant_idx_in_added.is_none() {
                                            first_assistant_idx_in_added = Some(added.len());
                                        }
                                        self.push_item(
                                            ts,
                                            AgentItemKind::Assistant { text },
                                            attachments,
                                            None,
                                            added,
                                        );
                                    }
                                }
                            }
                            "image" => {
                                if let Some(media) = extract_media_from_block(
                                    block,
                                    cwd,
                                    Some(origin),
                                    &mut self.media_store,
                                ) {
                                    push_unique_media_ref(&mut pending_assistant_images, media);
                                }
                            }
                            "toolCall" => {
                                let call_id = block
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                let name = block
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Tool")
                                    .to_owned();
                                let args = block.get("arguments").unwrap_or(&Value::Null);
                                self.record_tool(&call_id, &name, false);
                                let (summary, detail, is_diff) = format_tool_call(&name, args, cwd);
                                self.push_kind(
                                    ts,
                                    AgentItemKind::ToolCall {
                                        call_id,
                                        name,
                                        summary,
                                        detail,
                                        is_diff,
                                    },
                                    added,
                                );
                            }
                            _ => {}
                        }
                    }
                }
                if !pending_assistant_images.is_empty() {
                    if let Some(idx) = first_assistant_idx_in_added
                        && let Some(stored) = added.get_mut(idx)
                    {
                        for m in pending_assistant_images {
                            push_unique_media_ref(&mut stored.item.attachments, m);
                        }
                        if let Some(mem) =
                            self.items.iter_mut().find(|i| i.item.seq == stored.item.seq)
                        {
                            mem.item.attachments = stored.item.attachments.clone();
                        }
                    } else {
                        self.push_item(
                            ts,
                            AgentItemKind::Assistant {
                                text: String::new(),
                            },
                            pending_assistant_images,
                            None,
                            added,
                        );
                    }
                }
                if let Some(err) = msg.get("errorMessage").and_then(Value::as_str) {
                    let trimmed = err.trim();
                    if !trimmed.is_empty() {
                        let (text, _) = truncate_str(trimmed, MAX_RESULT_BYTES);
                        self.push_kind(
                            ts,
                            AgentItemKind::Notice {
                                text,
                                is_error: true,
                            },
                            added,
                        );
                    }
                }
            }
            "toolResult" => {
                let call_id = msg
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let name = msg
                    .get("toolName")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| self.tool_names.get(&call_id).map(|t| t.name.clone()));
                let is_error = msg
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut result_images = Vec::new();
                if let Some(Value::Array(blocks)) = msg.get("content") {
                    for block in blocks {
                        if matches!(
                            block.get("type").and_then(Value::as_str),
                            Some("image" | "file")
                        ) && let Some(media) = extract_media_from_block(
                            block,
                            cwd,
                            Some(origin),
                            &mut self.media_store,
                        ) {
                            push_unique_media_ref(&mut result_images, media);
                        }
                    }
                }
                let raw = extract_content_text(msg.get("content"));
                let (output, truncated) = truncate_str(raw.trim(), MAX_RESULT_BYTES);
                self.push_item(
                    ts,
                    AgentItemKind::ToolResult {
                        call_id,
                        name,
                        output,
                        is_error,
                        truncated,
                    },
                    result_images,
                    None,
                    added,
                );
            }
            _ => {}
        }
    }

    // Consume each wait ID once. The original wrapper owns the cursor even
    // across several waits, so only one bounded copy of the script is retained.
    fn resume_exec(&mut self, id: &str, kind: &str) -> Option<(String, ExecProgress)> {
        let tool = self.tool_names.get_mut(id)?;
        let cell = match (kind, &tool.codex_exec) {
            ("custom_tool_call_output", CodexExecution::Wrapper(state)) if state.cell.is_none() => {
                return Some((id.to_owned(), state.clone()));
            }
            ("function_call_output", CodexExecution::Wait(Some(cell))) => *cell,
            _ => return None,
        };
        tool.codex_exec = CodexExecution::Other;
        let mut matches = self
            .tool_names
            .iter()
            .filter_map(|(id, tool)| match &tool.codex_exec {
                CodexExecution::Wrapper(state) if state.cell == Some(cell) => Some((id, state)),
                _ => None,
            });
        let (origin, state) = matches.next()?;
        matches
            .next()
            .is_none()
            .then(|| (origin.clone(), state.clone()))
    }

    fn finish_exec(
        &mut self,
        ts: Option<u64>,
        id: &str,
        mut state: ExecProgress,
        output: ExecOutput,
        mut media: Vec<AgentMediaRef>,
        added: &mut Vec<StoredAgentItem>,
    ) {
        let ExecOutput {
            raw,
            failed,
            chunks,
            envelope,
            complete,
            diagnostic,
            ..
        } = output;
        let Some(tool) = self.tool_names.get_mut(id) else {
            return;
        };
        tool.codex_exec = CodexExecution::Other;
        let mut index = state.row;
        let calls = &state.calls[state.next..];
        for (i, call) in calls.iter().enumerate() {
            let chunk = chunks.get(i);
            if chunk.is_none() {
                if let ExecEnvelope::Running(cell) = envelope
                    && complete
                    && !failed
                {
                    state.next += i;
                    state.row = index;
                    state.cell = Some(cell);
                    if let Some(tool) = self.tool_names.get_mut(id) {
                        tool.codex_exec = CodexExecution::Wrapper(state);
                    }
                    return;
                }
                // The first command or poll is already visible. Close it with the
                // raw preview, but never start a deferred patch or later operation.
                if (index > 0 || matches!(call, ExecCall::Patch(_))) && diagnostic.is_none()
                    || i > chunks.len()
                {
                    break;
                }
            }
            let (name, summary, detail) = call.display();
            let confirmed = matches!(call, ExecCall::Patch(_))
                && (!failed || diagnostic.is_some())
                && chunk.is_some_and(|v| v.as_object().is_some_and(|o| o.is_empty()));
            let files = match call {
                ExecCall::Patch(patch) if confirmed => exec_patch_files(patch),
                _ => None,
            };
            let command = chunk.filter(|v| {
                !matches!(call, ExecCall::Patch(_))
                    && (v.get("exit_code").is_some_and(Value::is_i64)
                        || v.get("session_id").is_some_and(Value::is_u64))
            });
            let error = command
                .and_then(|v| v.get("exit_code"))
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
                || (failed && i == chunks.len().min(calls.len() - 1));
            let preview = command
                .and_then(|v| v.get("output"))
                .and_then(Value::as_str)
                .unwrap_or(if confirmed {
                    ""
                } else if chunk.is_none() {
                    diagnostic.unwrap_or(raw)
                } else {
                    raw
                });
            let (output, clipped) = truncate_str(preview.trim(), MAX_RESULT_BYTES);
            let truncated = clipped
                || (chunk.is_none() && !complete && envelope != ExecEnvelope::Bare && !failed);
            let is_diff = files.is_some();
            let name = if is_diff { "apply_patch" } else { name };
            let rows = files
                .map(|files| {
                    files
                        .into_iter()
                        .map(|(path, diff)| (path.to_owned(), Some(diff)))
                        .collect()
                })
                .unwrap_or_else(|| vec![(summary, detail)]);
            for (summary, detail) in rows {
                let call_id = if index == 0 {
                    id.to_owned()
                } else {
                    format!("{id}:exec:{index}")
                };
                if index > 0 || matches!(call, ExecCall::Patch(_)) {
                    self.push_kind(
                        ts,
                        AgentItemKind::ToolCall {
                            call_id: call_id.clone(),
                            name: name.into(),
                            summary,
                            detail,
                            is_diff,
                        },
                        added,
                    );
                }
                self.push_item(
                    ts,
                    AgentItemKind::ToolResult {
                        call_id,
                        name: Some(name.into()),
                        output: output.clone(),
                        is_error: error,
                        truncated,
                    },
                    std::mem::take(&mut media),
                    None,
                    added,
                );
                index += 1;
            }
            // Once a slot is ambiguous the remaining correspondence is unknown.
            if !confirmed && command.is_none() {
                break;
            }
        }
    }

    fn parse_codex(
        &mut self,
        val: &Value,
        cwd: Option<&str>,
        origin: (&Path, u64),
        added: &mut Vec<StoredAgentItem>,
    ) {
        let Some(rec_type) = val.get("type").and_then(Value::as_str) else {
            return;
        };
        let Some(payload) = val.get("payload") else {
            return;
        };
        let ts = parse_timestamp_ms(val.get("timestamp"));

        match rec_type {
            "session_meta" => {
                self.codex_overrides = CodexCommandOverrides::from_session(payload);
            }
            "dynamic_tools_updated" => {
                self.codex_overrides.observe_catalog(payload.get("tools"));
            }
            "response_item" => {
                let Some(ptype) = payload.get("type").and_then(Value::as_str) else {
                    return;
                };
                match ptype {
                    "message" => {
                        let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
                        let mut block_images = Vec::new();
                        if let Some(Value::Array(blocks)) = payload.get("content") {
                            for block in blocks {
                                if matches!(
                                    block.get("type").and_then(Value::as_str),
                                    Some("input_image" | "output_image" | "image" | "file")
                                ) && let Some(media) = extract_media_from_block(
                                    block,
                                    cwd,
                                    Some(origin),
                                    &mut self.media_store,
                                ) {
                                    push_unique_media_ref(&mut block_images, media);
                                }
                            }
                        }
                        let text = extract_content_text(payload.get("content"));
                        match role {
                            "user" => {
                                if let Some(clean) = clean_codex_user_text(&text) {
                                    let (v1_full, _) = truncate_str(&clean, MAX_TEXT_BYTES);
                                    let v2_clean = extract_user_prompt_images(
                                        &clean,
                                        cwd,
                                        &mut self.media_store,
                                        &mut block_images,
                                    );
                                    let (v2_text, _) = truncate_str(&v2_clean, MAX_TEXT_BYTES);
                                    let v1_text = (v2_text != v1_full).then_some(v1_full);
                                    self.push_item(
                                        ts,
                                        AgentItemKind::User { text: v2_text },
                                        block_images,
                                        v1_text,
                                        added,
                                    );
                                } else if !block_images.is_empty() {
                                    self.push_item(
                                        ts,
                                        AgentItemKind::User {
                                            text: String::new(),
                                        },
                                        block_images,
                                        None,
                                        added,
                                    );
                                }
                            }
                            "assistant" => {
                                let trimmed = text.trim();
                                if !trimmed.is_empty() {
                                    self.codex_saw_response_assistant = true;
                                    let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                                    extract_markdown_images(
                                        &text,
                                        cwd,
                                        &mut self.media_store,
                                        &mut block_images,
                                    );
                                    self.push_item(
                                        ts,
                                        AgentItemKind::Assistant { text },
                                        block_images,
                                        None,
                                        added,
                                    );
                                } else if !block_images.is_empty() {
                                    self.codex_saw_response_assistant = true;
                                    self.push_item(
                                        ts,
                                        AgentItemKind::Assistant {
                                            text: String::new(),
                                        },
                                        block_images,
                                        None,
                                        added,
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                    "reasoning" => {
                        let mut parts = Vec::new();
                        if let Some(arr) = payload.get("summary").and_then(Value::as_array) {
                            for s in arr {
                                if let Some(t) = s.get("text").and_then(Value::as_str) {
                                    let t = t.trim();
                                    if !t.is_empty() {
                                        parts.push(t);
                                    }
                                }
                            }
                        }
                        if !parts.is_empty() {
                            let (text, _) = truncate_str(&parts.join("\n"), MAX_THINKING_BYTES);
                            self.push_kind(ts, AgentItemKind::Thinking { text }, added);
                        }
                    }
                    "function_call" | "custom_tool_call" => {
                        let call_id = payload
                            .get("call_id")
                            .or_else(|| payload.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let name = payload
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_owned();
                        let codex_exec = ptype == "function_call"
                            && codex_default_namespace(payload)
                            && self.codex_overrides.is_builtin(&name);
                        self.record_tool(&call_id, &name, codex_exec);
                        let raw_args = payload.get("arguments").or_else(|| payload.get("input"));
                        if ptype == "custom_tool_call"
                            && name == "exec"
                            && codex_default_namespace(payload)
                            && !self.codex_overrides.exec
                        {
                            // Pending literals are shared by checkpoints. Bound both
                            // their count and the size of each parsed script.
                            let mut display = ("exec", "Run script".to_owned(), None);
                            if !call_id.is_empty()
                                && call_id.len() <= 256
                                && let Some(calls) = raw_args
                                    .and_then(Value::as_str)
                                    .and_then(|s| ExecInput(s).calls())
                                && self
                                    .tool_names
                                    .values()
                                    .filter(|t| matches!(t.codex_exec, CodexExecution::Wrapper(_)))
                                    .count()
                                    < 8
                                && let Some(tool) = self.tool_names.get_mut(&call_id)
                            {
                                display = calls[0].display();
                                tool.name = display.0.into();
                                let patch = matches!(calls[0], ExecCall::Patch(_));
                                tool.codex_exec = CodexExecution::Wrapper(ExecProgress {
                                    calls: calls.into(),
                                    next: 0,
                                    row: 0,
                                    cell: None,
                                });
                                // Both clients treat a diff call as an edit immediately.
                                // Wait for the matching success before publishing a path.
                                if patch {
                                    return;
                                }
                            }
                            let (name, summary, detail) = display;
                            self.push_kind(
                                ts,
                                AgentItemKind::ToolCall {
                                    call_id,
                                    name: name.into(),
                                    summary,
                                    detail,
                                    is_diff: false,
                                },
                                added,
                            );
                            return;
                        }
                        let parsed_args = match raw_args {
                            Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                                .unwrap_or_else(|_| Value::String(s.clone())),
                            Some(other) => other.clone(),
                            None => Value::Null,
                        };
                        if ptype == "function_call"
                            && name == "wait"
                            && codex_default_namespace(payload)
                            && !self.codex_overrides.wait
                            && let Some(tool) = self.tool_names.get_mut(&call_id)
                        {
                            tool.codex_exec = CodexExecution::Wait(
                                parsed_args
                                    .get("cell_id")
                                    .and_then(Value::as_str)
                                    .and_then(ExecCell::parse),
                            );
                        }
                        let (summary, detail, is_diff) =
                            format_tool_call(&name, &parsed_args, cwd);
                        self.push_kind(
                            ts,
                            AgentItemKind::ToolCall {
                                call_id,
                                name,
                                summary,
                                detail,
                                is_diff,
                            },
                            added,
                        );
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        let call_id = payload
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let tool = self.tool_names.get(&call_id);
                        let name = tool.map(|t| t.name.clone());
                        let mut result_images = Vec::new();
                        let parsed_output_array = payload
                            .get("output")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| s.starts_with('['))
                            .and_then(|s| serde_json::from_str::<Value>(s).ok());
                        let output_array = payload
                            .get("output")
                            .and_then(Value::as_array)
                            .or_else(|| parsed_output_array.as_ref().and_then(Value::as_array));
                        if let Some(blocks) = output_array {
                            for block in blocks {
                                if matches!(
                                    block.get("type").and_then(Value::as_str),
                                    Some("input_image" | "output_image" | "image" | "file")
                                ) && let Some(media) = extract_media_from_block(
                                    block,
                                    cwd,
                                    Some(origin),
                                    &mut self.media_store,
                                ) {
                                    push_unique_media_ref(&mut result_images, media);
                                }
                            }
                        }
                        let raw = match parsed_output_array.as_ref() {
                            Some(val @ Value::Array(_)) => {
                                let extracted = extract_tool_result_text(Some(val));
                                if extracted.is_empty() {
                                    extract_tool_result_text(payload.get("output"))
                                } else {
                                    extracted
                                }
                            }
                            _ => extract_tool_result_text(payload.get("output")),
                        };
                        let is_error = ptype == "function_call_output"
                            && tool.is_some_and(|t| match t.codex_exec {
                                CodexExecution::Other | CodexExecution::Wrapper(_) => false,
                                CodexExecution::Wait(_) => {
                                    payload.get("success").and_then(Value::as_bool) == Some(false)
                                        || raw.starts_with("failed to parse function arguments:")
                                }
                                CodexExecution::Exit(code) => code != 0,
                                CodexExecution::CheckHeader => payload
                                    .get("output")
                                    .and_then(Value::as_str)
                                    .is_some_and(codex_exec_failed),
                            });
                        if let Some((origin, state)) = self.resume_exec(&call_id, ptype) {
                            let parsed = ExecOutput::new(
                                payload,
                                output_array.map(Vec::as_slice),
                                &raw,
                                state.calls.len() - state.next,
                            );
                            // A wait owns its preview unless a nested result actually
                            // carries it. Retiring the cursor is independent of display.
                            let waiting = state.cell.is_some();
                            let observed = match (state.cell, parsed.envelope) {
                                (Some(_), ExecEnvelope::Bare) => false,
                                (Some(cell), ExecEnvelope::Running(actual)) => actual == cell,
                                _ => true,
                            };
                            let pending = matches!(parsed.envelope, ExecEnvelope::Running(_))
                                && parsed.complete
                                && !parsed.failed;
                            let unpaired = parsed.chunks.is_empty()
                                && parsed.diagnostic.is_none()
                                && (state.row > 0 || matches!(state.calls[0], ExecCall::Patch(_)));
                            let preview =
                                if !observed || unpaired || (pending && parsed.chunks.is_empty()) {
                                    Some(raw.trim())
                                } else {
                                    parsed.tail
                                };
                            if waiting || (unpaired && !pending) {
                                let (output, clipped) =
                                    truncate_str(preview.unwrap_or_default(), MAX_RESULT_BYTES);
                                self.push_item(
                                    ts,
                                    AgentItemKind::ToolResult {
                                        call_id,
                                        name,
                                        output,
                                        is_error: if observed {
                                            unpaired && parsed.failed
                                        } else {
                                            is_error
                                        },
                                        truncated: clipped
                                            || (observed
                                                && preview.is_some()
                                                && !parsed.complete
                                                && parsed.envelope != ExecEnvelope::Bare),
                                    },
                                    std::mem::take(&mut result_images),
                                    None,
                                    added,
                                );
                                if !observed {
                                    return;
                                }
                            }
                            let tail = parsed.tail;
                            self.finish_exec(ts, &origin, state, parsed, result_images, added);
                            if !waiting && let Some(tail) = tail {
                                self.push_kind(
                                    ts,
                                    AgentItemKind::ToolResult {
                                        call_id: format!("{origin}:exec:preview"),
                                        name: Some("exec".into()),
                                        output: truncate_str(tail, MAX_RESULT_BYTES).0,
                                        is_error: false,
                                        truncated: true,
                                    },
                                    added,
                                );
                            }
                            return;
                        }
                        let (output, truncated) = truncate_str(raw.trim(), MAX_RESULT_BYTES);
                        self.push_item(
                            ts,
                            AgentItemKind::ToolResult {
                                call_id,
                                name,
                                output,
                                is_error,
                                truncated,
                            },
                            result_images,
                            None,
                            added,
                        );
                    }
                    _ => {}
                }
            }
            "event_msg" => {
                let Some(ptype) = payload.get("type").and_then(Value::as_str) else {
                    return;
                };
                match ptype {
                    "item_completed" => {
                        // Paginated rollouts identify the handler that won a name collision.
                        let Some(item) = payload.get("item") else {
                            return;
                        };
                        if let Some(id) = item.get("id").and_then(Value::as_str)
                            && let Some(tool) = self.tool_names.get_mut(id)
                        {
                            match item.get("type").and_then(Value::as_str) {
                                Some("CommandExecution") => {
                                    tool.codex_exec = item
                                        .get("exit_code")
                                        .and_then(Value::as_i64)
                                        .map_or(CodexExecution::CheckHeader, CodexExecution::Exit);
                                }
                                Some("DynamicToolCall") => tool.codex_exec = CodexExecution::Other,
                                _ => {}
                            }
                        }
                    }
                    "agent_message" if !self.codex_saw_response_assistant => {
                        if let Some(msg) = payload.get("message").and_then(Value::as_str) {
                            let trimmed = msg.trim();
                            if !trimmed.is_empty() {
                                let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                                let mut attachments = Vec::new();
                                extract_markdown_images(
                                    &text,
                                    cwd,
                                    &mut self.media_store,
                                    &mut attachments,
                                );
                                self.push_item(
                                    ts,
                                    AgentItemKind::Assistant { text },
                                    attachments,
                                    None,
                                    added,
                                );
                            }
                        }
                    }
                    "task_complete" => {
                        if let Some(err) = payload
                            .get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str)
                        {
                            let trimmed = err.trim();
                            if !trimmed.is_empty() {
                                let (text, _) = truncate_str(trimmed, MAX_RESULT_BYTES);
                                self.push_kind(
                                    ts,
                                    AgentItemKind::Notice {
                                        text,
                                        is_error: true,
                                    },
                                    added,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn parse_agy(
        &mut self,
        val: &Value,
        cwd: Option<&str>,
        origin: (&Path, u64),
        added: &mut Vec<StoredAgentItem>,
    ) {
        let Some(rec_type) = val.get("type").and_then(Value::as_str) else {
            return;
        };
        let ts = parse_timestamp_ms(val.get("created_at"));
        match rec_type {
            "USER_INPUT" => {
                self.agy_pending_calls.clear();
                let mut attachments = Vec::new();
                for key in ["images", "media", "attachments"] {
                    if let Some(Value::Array(items)) = val.get(key) {
                        for item in items {
                            if let Some(media) = extract_media_from_block(
                                item,
                                cwd,
                                Some(origin),
                                &mut self.media_store,
                            ) {
                                push_unique_media_ref(&mut attachments, media);
                            }
                        }
                    }
                }
                if let Some(content) = val.get("content").and_then(Value::as_str) {
                    extract_agy_uploaded_media_paths(
                        content,
                        cwd,
                        &mut self.media_store,
                        &mut attachments,
                    );
                    if let Some(clean) = clean_agy_user_input(content) {
                        let (v1_full, _) = truncate_str(&clean, MAX_TEXT_BYTES);
                        let is_uploaded_placeholder = clean == "[Uploaded media]";
                        let v2_clean = if is_uploaded_placeholder && !attachments.is_empty() {
                            String::new()
                        } else {
                            extract_user_prompt_images(
                                &clean,
                                cwd,
                                &mut self.media_store,
                                &mut attachments,
                            )
                        };
                        let (v2_text, _) = truncate_str(&v2_clean, MAX_TEXT_BYTES);
                        let v1_text = (v2_text != v1_full).then_some(v1_full);
                        self.push_item(
                            ts,
                            AgentItemKind::User { text: v2_text },
                            attachments,
                            v1_text,
                            added,
                        );
                    } else if !attachments.is_empty() {
                        self.push_item(
                            ts,
                            AgentItemKind::User {
                                text: String::new(),
                            },
                            attachments,
                            None,
                            added,
                        );
                    }
                } else if !attachments.is_empty() {
                    self.push_item(
                        ts,
                        AgentItemKind::User {
                            text: String::new(),
                        },
                        attachments,
                        None,
                        added,
                    );
                }
            }
            "PLANNER_RESPONSE" => {
                self.agy_pending_calls.clear();
                if let Some(thinking) = val.get("thinking").and_then(Value::as_str) {
                    let trimmed = thinking.trim();
                    if !trimmed.is_empty() {
                        let (text, _) = truncate_str(trimmed, MAX_THINKING_BYTES);
                        self.push_kind(ts, AgentItemKind::Thinking { text }, added);
                    }
                }
                let mut attachments = Vec::new();
                for key in ["images", "media", "attachments"] {
                    if let Some(Value::Array(items)) = val.get(key) {
                        for item in items {
                            if let Some(media) = extract_media_from_block(
                                item,
                                cwd,
                                Some(origin),
                                &mut self.media_store,
                            ) {
                                push_unique_media_ref(&mut attachments, media);
                            }
                        }
                    }
                }
                if let Some(content) = val.get("content").and_then(Value::as_str) {
                    let trimmed = content.trim();
                    if !trimmed.is_empty() {
                        let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                        extract_markdown_images(&text, cwd, &mut self.media_store, &mut attachments);
                        self.push_item(
                            ts,
                            AgentItemKind::Assistant { text },
                            attachments,
                            None,
                            added,
                        );
                    } else if !attachments.is_empty() {
                        self.push_item(
                            ts,
                            AgentItemKind::Assistant {
                                text: String::new(),
                            },
                            attachments,
                            None,
                            added,
                        );
                    }
                } else if !attachments.is_empty() {
                    self.push_item(
                        ts,
                        AgentItemKind::Assistant {
                            text: String::new(),
                        },
                        attachments,
                        None,
                        added,
                    );
                }
                if let Some(calls) = val.get("tool_calls").and_then(Value::as_array) {
                    let step = val.get("step_index").and_then(Value::as_u64).unwrap_or(0);
                    for (idx, call) in calls.iter().enumerate() {
                        let name = call
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_owned();
                        let args = call.get("args").unwrap_or(&Value::Null);
                        let call_id = format!("agy-{step}-{idx}");
                        self.agy_pending_calls
                            .push_back((call_id.clone(), name.clone()));
                        let (summary, detail, is_diff) = format_tool_call(&name, args, cwd);
                        self.push_kind(
                            ts,
                            AgentItemKind::ToolCall {
                                call_id,
                                name,
                                summary,
                                detail,
                                is_diff,
                            },
                            added,
                        );
                    }
                }
            }
            "GENERIC" => {
                let err = val
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some((call_id, name)) = self.agy_pending_calls.pop_front() {
                    let raw_content = val.get("content").and_then(Value::as_str).unwrap_or("");
                    let cleaned = clean_agy_tool_output(raw_content);
                    let output_src = if !cleaned.is_empty() {
                        cleaned
                    } else {
                        err.unwrap_or("")
                    };
                    let status = val.get("status").and_then(Value::as_str).unwrap_or("");
                    let is_error = err.is_some()
                        || status.eq_ignore_ascii_case("ERROR")
                        || agy_output_has_nonzero_exit(cleaned);
                    let (output, truncated) = truncate_str(output_src, MAX_RESULT_BYTES);
                    self.push_kind(
                        ts,
                        AgentItemKind::ToolResult {
                            call_id,
                            name: Some(name),
                            output,
                            is_error,
                            truncated,
                        },
                        added,
                    );
                } else if let Some(err) = err {
                    let (text, _) = truncate_str(err, MAX_RESULT_BYTES);
                    self.push_kind(
                        ts,
                        AgentItemKind::Notice {
                            text,
                            is_error: true,
                        },
                        added,
                    );
                }
            }
            _ => {}
        }
    }

    fn parse_opencode(
        &mut self,
        val: &Value,
        cwd: Option<&str>,
        origin: (&Path, u64),
        added: &mut Vec<StoredAgentItem>,
    ) {
        if let Some(rec_type) = val.get("type").and_then(Value::as_str) {
            let ts = parse_timestamp_ms(val.get("timestamp"));
            match rec_type {
                "opencode.part" => {
                    let role = val.get("role").and_then(Value::as_str).unwrap_or("assistant");
                    let part_type = val
                        .get("partType")
                        .and_then(Value::as_str)
                        .unwrap_or("text");
                    if matches!(part_type, "file" | "image") {
                        if let Some(media) = extract_media_from_block(
                            val,
                            cwd,
                            Some(origin),
                            &mut self.media_store,
                        ) {
                            let kind = if role == "user" {
                                AgentItemKind::User {
                                    text: String::new(),
                                }
                            } else {
                                AgentItemKind::Assistant {
                                    text: String::new(),
                                }
                            };
                            self.push_item(ts, kind, vec![media], None, added);
                        }
                        return;
                    }
                    let trimmed = val.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    if trimmed.is_empty() {
                        return;
                    }
                    match (role, part_type) {
                        ("user", "text") => {
                            let (v1_full, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                            let mut attachments = Vec::new();
                            let v2_clean = extract_user_prompt_images(
                                trimmed,
                                cwd,
                                &mut self.media_store,
                                &mut attachments,
                            );
                            let (v2_text, _) = truncate_str(&v2_clean, MAX_TEXT_BYTES);
                            let v1_text = (v2_text != v1_full).then_some(v1_full);
                            self.push_item(
                                ts,
                                AgentItemKind::User { text: v2_text },
                                attachments,
                                v1_text,
                                added,
                            );
                        }
                        (_, "reasoning" | "thinking") => {
                            let (text, _) = truncate_str(trimmed, MAX_THINKING_BYTES);
                            self.push_kind(ts, AgentItemKind::Thinking { text }, added);
                        }
                        (_, "text") => {
                            let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                            let mut attachments = Vec::new();
                            extract_markdown_images(
                                &text,
                                cwd,
                                &mut self.media_store,
                                &mut attachments,
                            );
                            self.push_item(
                                ts,
                                AgentItemKind::Assistant { text },
                                attachments,
                                None,
                                added,
                            );
                        }
                        _ => {}
                    }
                    return;
                }
                "opencode.tool_call" => {
                    let call_id = val
                        .get("callID")
                        .or_else(|| val.get("partID"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let name = val
                        .get("tool")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_owned();
                    let input = val.get("input").unwrap_or(&Value::Null);
                    self.record_tool(&call_id, &name, false);
                    let (summary, detail, is_diff) = format_tool_call(&name, input, cwd);
                    self.push_kind(
                        ts,
                        AgentItemKind::ToolCall {
                            call_id,
                            name,
                            summary,
                            detail,
                            is_diff,
                        },
                        added,
                    );
                    return;
                }
                "opencode.tool_result" => {
                    let call_id = val
                        .get("callID")
                        .or_else(|| val.get("partID"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let name = val
                        .get("tool")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| self.tool_names.get(&call_id).map(|t| t.name.clone()));
                    let is_error = val
                        .get("isError")
                        .and_then(Value::as_bool)
                        .unwrap_or_else(|| {
                            val.get("status")
                                .and_then(Value::as_str)
                                .is_some_and(|s| s.eq_ignore_ascii_case("error"))
                        });
                    let raw = if is_error {
                        extract_opencode_result(val.get("error"))
                            .or_else(|| extract_opencode_result(val.get("output")))
                    } else {
                        extract_opencode_result(val.get("output"))
                            .or_else(|| extract_opencode_result(val.get("error")))
                    }
                    .unwrap_or_default();
                    let (output, truncated) = truncate_str(raw.trim(), MAX_RESULT_BYTES);
                    self.push_kind(
                        ts,
                        AgentItemKind::ToolResult {
                            call_id,
                            name,
                            output,
                            is_error,
                            truncated,
                        },
                        added,
                    );
                    return;
                }
                "opencode.notice" => {
                    let trimmed = val.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    if !trimmed.is_empty() {
                        let is_error = val
                            .get("isError")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let (text, _) = truncate_str(trimmed, MAX_RESULT_BYTES);
                        self.push_kind(ts, AgentItemKind::Notice { text, is_error }, added);
                    }
                    return;
                }
                "ai-title" | "custom-title" => return,
                "text" | "reasoning" | "tool" | "file" | "image" => {
                    let role = val.get("role").and_then(Value::as_str).unwrap_or("assistant");
                    let mut pending = Vec::new();
                    let added_start = added.len();
                    self.parse_opencode_raw_part(val, role, ts, cwd, origin, &mut pending, added);
                    if !pending.is_empty() {
                        self.attach_or_emit_role_images(
                            role,
                            ts,
                            added_start,
                            pending,
                            added,
                        );
                    }
                    return;
                }
                _ => {}
            }
        }

        // Raw OpenCode message+parts payload (`{ info?, role?, parts: [...] }`).
        if let Some(parts) = val.get("parts").and_then(Value::as_array) {
            let info = val.get("info").unwrap_or(val);
            let role = info
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("assistant");
            let msg_ts = parse_timestamp_ms(
                info.get("time")
                    .and_then(|t| t.get("created"))
                    .or_else(|| val.get("timestamp")),
            );
            let mut pending = Vec::new();
            let added_start = added.len();
            for part in parts {
                self.parse_opencode_raw_part(part, role, msg_ts, cwd, origin, &mut pending, added);
            }
            if !pending.is_empty() {
                self.attach_or_emit_role_images(role, msg_ts, added_start, pending, added);
            }
            if let Some(err_text) = info.get("error").and_then(extract_opencode_error) {
                let (text, _) = truncate_str(&err_text, MAX_RESULT_BYTES);
                self.push_kind(
                    msg_ts,
                    AgentItemKind::Notice {
                        text,
                        is_error: true,
                    },
                    added,
                );
            }
        }
    }

    fn attach_or_emit_role_images(
        &mut self,
        role: &str,
        ts: Option<u64>,
        added_start: usize,
        pending: Vec<AgentMediaRef>,
        added: &mut Vec<StoredAgentItem>,
    ) {
        let target = added[added_start..].iter_mut().find(|item| {
            if role == "user" {
                matches!(item.item.kind, AgentItemKind::User { .. })
            } else {
                matches!(item.item.kind, AgentItemKind::Assistant { .. })
            }
        });
        if let Some(stored) = target {
            for m in pending {
                push_unique_media_ref(&mut stored.item.attachments, m);
            }
            if let Some(mem) = self.items.iter_mut().find(|i| i.item.seq == stored.item.seq) {
                mem.item.attachments = stored.item.attachments.clone();
            }
        } else {
            let kind = if role == "user" {
                AgentItemKind::User {
                    text: String::new(),
                }
            } else {
                AgentItemKind::Assistant {
                    text: String::new(),
                }
            };
            self.push_item(ts, kind, pending, None, added);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_opencode_raw_part(
        &mut self,
        part: &Value,
        role: &str,
        fallback_ts: Option<u64>,
        cwd: Option<&str>,
        origin: (&Path, u64),
        pending_images: &mut Vec<AgentMediaRef>,
        added: &mut Vec<StoredAgentItem>,
    ) {
        let Some(ptype) = part.get("type").and_then(Value::as_str) else {
            return;
        };
        let ts = parse_timestamp_ms(
            part.get("time")
                .and_then(|t| t.get("end").or_else(|| t.get("start"))),
        )
        .or(fallback_ts);
        match ptype {
            "text" => {
                let trimmed = part.get("text").and_then(Value::as_str).unwrap_or("").trim();
                if trimmed.is_empty() {
                    return;
                }
                if role == "user" {
                    let (v1_full, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                    let mut attachments = Vec::new();
                    let v2_clean = extract_user_prompt_images(
                        trimmed,
                        cwd,
                        &mut self.media_store,
                        &mut attachments,
                    );
                    let (v2_text, _) = truncate_str(&v2_clean, MAX_TEXT_BYTES);
                    let v1_text = (v2_text != v1_full).then_some(v1_full);
                    self.push_item(
                        ts,
                        AgentItemKind::User { text: v2_text },
                        attachments,
                        v1_text,
                        added,
                    );
                } else {
                    let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                    let mut attachments = Vec::new();
                    extract_markdown_images(&text, cwd, &mut self.media_store, &mut attachments);
                    self.push_item(
                        ts,
                        AgentItemKind::Assistant { text },
                        attachments,
                        None,
                        added,
                    );
                }
            }
            "file" | "image" => {
                if let Some(media) =
                    extract_media_from_block(part, cwd, Some(origin), &mut self.media_store)
                {
                    push_unique_media_ref(pending_images, media);
                }
            }
            "reasoning" => {
                let trimmed = part.get("text").and_then(Value::as_str).unwrap_or("").trim();
                if !trimmed.is_empty() {
                    let (text, _) = truncate_str(trimmed, MAX_THINKING_BYTES);
                    self.push_kind(ts, AgentItemKind::Thinking { text }, added);
                }
            }
            "tool" => {
                let call_id = part
                    .get("callID")
                    .or_else(|| part.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let name = part
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let state = part.get("state").unwrap_or(&Value::Null);
                let status = state.get("status").and_then(Value::as_str).unwrap_or("");
                if status == "pending" {
                    return;
                }
                let emit_call = status == "running"
                    || (matches!(status, "completed" | "error")
                        && (call_id.is_empty() || !self.tool_names.contains_key(&call_id)));
                if emit_call {
                    let input = state.get("input").unwrap_or(&Value::Null);
                    self.record_tool(&call_id, &name, false);
                    let (summary, detail, is_diff) = format_tool_call(&name, input, cwd);
                    let call_ts =
                        parse_timestamp_ms(state.get("time").and_then(|t| t.get("start"))).or(ts);
                    self.push_kind(
                        call_ts,
                        AgentItemKind::ToolCall {
                            call_id: call_id.clone(),
                            name: name.clone(),
                            summary,
                            detail,
                            is_diff,
                        },
                        added,
                    );
                }
                if matches!(status, "completed" | "error") {
                    let is_error = status == "error";
                    let raw = if is_error {
                        extract_opencode_result(state.get("error"))
                            .or_else(|| extract_opencode_result(state.get("output")))
                    } else {
                        extract_opencode_result(state.get("output"))
                            .or_else(|| extract_opencode_result(state.get("error")))
                    }
                    .unwrap_or_default();
                    let (output, truncated) = truncate_str(raw.trim(), MAX_RESULT_BYTES);
                    let res_ts =
                        parse_timestamp_ms(state.get("time").and_then(|t| t.get("end"))).or(ts);
                    self.push_kind(
                        res_ts,
                        AgentItemKind::ToolResult {
                            call_id,
                            name: Some(name),
                            output,
                            is_error,
                            truncated,
                        },
                        added,
                    );
                }
            }
            _ => {}
        }
    }
}

fn extract_opencode_result(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if v.is_null() {
        return None;
    }
    let text = extract_tool_result_text(Some(v));
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn extract_opencode_error(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        }
        Value::Object(map) => map
            .get("data")
            .and_then(|d| d.get("message"))
            .and_then(Value::as_str)
            .or_else(|| map.get("message").and_then(Value::as_str))
            .or_else(|| map.get("name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        _ => None,
    }
}

fn clean_agy_tool_output(raw: &str) -> &str {
    let mut rest = raw;
    loop {
        let trimmed = rest.trim_start_matches(['\r', '\n']);
        if let Some(after) = trimmed
            .strip_prefix("Created At:")
            .or_else(|| trimmed.strip_prefix("Completed At:"))
        {
            match after.find('\n') {
                Some(nl) => rest = &after[nl + 1..],
                None => return "",
            }
        } else {
            return trimmed.trim();
        }
    }
}

fn agy_output_has_nonzero_exit(output: &str) -> bool {
    output
        .lines()
        .next()
        .and_then(|line| line.trim().strip_prefix("Command exited with code "))
        .and_then(|rest| rest.trim_end_matches('.').parse::<i32>().ok())
        .is_some_and(|code| code != 0)
}

fn strip_xml_blocks(input: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(&open) {
        let after_open = &rest[start + open.len()..];
        if let Some(end) = after_open.find(&close) {
            out.push_str(&rest[..start]);
            rest = &after_open[end + close.len()..];
        } else {
            // No matching closing tag; leave literal prose mentions intact.
            break;
        }
    }
    out.push_str(rest);
    out
}

fn clean_agy_user_input(raw: &str) -> Option<String> {
    if let Some(start) = raw.find("<USER_REQUEST>") {
        let after = &raw[start + "<USER_REQUEST>".len()..];
        let body = match after.rfind("</USER_REQUEST>") {
            Some(end) => &after[..end],
            None => after,
        };
        let trimmed = body.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
        if raw.contains("The user has uploaded ") {
            return Some("[Uploaded media]".into());
        }
        return None;
    }
    let filtered = raw
        .lines()
        .filter(|line| !line.trim_start().starts_with("The following is a <SYSTEM_MESSAGE>"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut cleaned = strip_xml_blocks(&filtered, "ADDITIONAL_METADATA");
    cleaned = strip_xml_blocks(&cleaned, "USER_SETTINGS_CHANGE");
    cleaned = strip_xml_blocks(&cleaned, "SYSTEM_MESSAGE");
    cleaned = strip_xml_blocks(&cleaned, "CONTEXT_SUMMARY");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

fn clean_user_prompt(raw: &str) -> Option<String> {
    let mut cleaned = strip_xml_blocks(raw, "system-reminder");
    cleaned = strip_xml_blocks(&cleaned, "task-notification");
    cleaned = strip_xml_blocks(&cleaned, "tools-used-before-summary");
    cleaned = strip_xml_blocks(&cleaned, "local-command-caveat");
    cleaned = strip_xml_blocks(&cleaned, "local-command-stdout");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "[Request interrupted by user]"
        || trimmed == "[Request interrupted by user for tool use]"
    {
        return None;
    }
    Some(trimmed.to_owned())
}

// Codex exposes the first host's counter directly and later generations
// as g<generation>:<counter>. Do not alias noncanonical spellings or hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExecCell(u64, u64);

impl ExecCell {
    fn parse(id: &str) -> Option<Self> {
        fn counter(s: &str) -> Option<u64> {
            if s.len() > 20 || s.starts_with(['0', '+']) {
                return None;
            }
            s.parse().ok()
        }
        if id.len() > 42 {
            return None;
        }
        if let Some(rest) = id.strip_prefix('g') {
            let (generation, cell) = rest.split_once(':')?;
            let generation = counter(generation)?;
            if generation == 1 {
                return None;
            }
            Some(Self(generation, counter(cell)?))
        } else {
            Some(Self(1, counter(id)?))
        }
    }
}

// Lives on the original tool entry, so the same bounded state is available
// during live parsing and checkpoint replay. One patch can emit many rows.
#[derive(Clone, Debug)]
struct ExecProgress {
    calls: Arc<[ExecCall]>,
    next: usize,
    row: usize,
    cell: Option<ExecCell>,
}

// Code-mode exec is a program, not a shell command. Recognize only a complete
// sequence of printed, awaited literal calls. Never search arbitrary source for
// tool names (they also occur in comments, example strings and dead branches).
#[derive(Debug)]
enum ExecCall {
    Command(String),
    Poll(u64),
    Patch(String),
}

struct ExecInput<'a>(&'a str);

impl ExecInput<'_> {
    fn take(&mut self, token: &str) -> bool {
        self.0 = self.0.trim_start();
        if let Some(rest) = self.0.strip_prefix(token) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, token: &str) -> Option<()> {
        self.take(token).then_some(())
    }

    fn string(&mut self) -> Option<String> {
        self.0 = self.0.trim_start();
        let mut chars = self.0.chars();
        let quote = chars.next()?;
        if !matches!(quote, '"' | '\'' | '`') {
            return None;
        }
        // JSON-compatible strings include UTF-16 surrogate pairs. Fall
        // back to the small JS subset below for other quoting and escapes.
        if quote == '"' {
            let mut strings = serde_json::Deserializer::from_str(self.0).into_iter::<String>();
            if let Some(Ok(value)) = strings.next() {
                self.0 = &self.0[strings.byte_offset()..];
                return Some(value);
            }
        }
        let mut result = String::new();
        while let Some(c) = chars.next() {
            match c {
                c if c == quote => {
                    self.0 = chars.as_str();
                    return Some(result);
                }
                '$' if quote == '`' && chars.as_str().starts_with('{') => return None,
                '\n' | '\r' if quote != '`' => return None,
                '\\' => result.push(match chars.next()? {
                    c @ ('"' | '\'' | '`' | '\\' | '/' | '$') => c,
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'b' => '\x08',
                    'f' => '\x0c',
                    escape @ ('x' | 'u') => {
                        let mut code = 0;
                        for _ in 0..if escape == 'x' { 2 } else { 4 } {
                            code = code * 16 + chars.next()?.to_digit(16)?;
                        }
                        char::from_u32(code)?
                    }
                    _ => return None,
                }),
                _ => result.push(c),
            }
        }
        None
    }

    fn key(&mut self) -> Option<String> {
        let key = self.string().or_else(|| {
            let n = self
                .0
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            let (key, rest) = self.0.split_at(n);
            self.0 = rest;
            Some(key.to_owned())
        })?;
        self.expect(":")?;
        (!key.is_empty()).then_some(key)
    }

    // Ignore optional data without accepting expressions or scanning past
    // nested separators. Source bytes are already capped by calls().
    fn literal(&mut self, depth: u8) -> Option<()> {
        if depth == 0 {
            return None;
        }
        if self.string().is_some() {
            return Some(());
        }
        let end = if self.take("[") {
            "]"
        } else if self.take("{") {
            "}"
        } else {
            let n = self.0.find([',', '}', ']'])?;
            let (value, rest) = self.0.split_at(n);
            self.0 = rest;
            return matches!(
                serde_json::from_str::<Value>(value).ok()?,
                Value::Number(_) | Value::Null | Value::Bool(_)
            )
            .then_some(());
        };
        while !self.take(end) {
            if end == "}" {
                self.key()?;
            }
            self.literal(depth - 1)?;
            if !self.take(",") {
                return self.expect(end);
            }
        }
        Some(())
    }

    fn object(&mut self, poll: bool) -> Option<ExecCall> {
        self.expect("{")?;
        let mut call = None;
        while !self.take("}") {
            let key = self.key()?;
            let target = if poll { "session_id" } else { "cmd" };
            if key == target {
                if call.is_some() {
                    return None;
                }
                call = Some(if poll {
                    let n = self.0.trim_start();
                    let end = n.bytes().take_while(u8::is_ascii_digit).count();
                    self.0 = &n[end..];
                    ExecCall::Poll(n[..end].parse().ok()?)
                } else {
                    ExecCall::Command(self.string()?)
                });
            } else {
                self.literal(8)?;
            }
            if !self.take(",") {
                self.expect("}")?;
                break;
            }
        }
        call
    }

    fn calls(mut self) -> Option<Vec<ExecCall>> {
        if self.0.len() > MAX_DETAIL_BYTES {
            return None;
        }
        let mut calls = Vec::new();
        while !self.0.trim_start().is_empty() {
            if self.take("//") {
                self.0 = self.0.split_once('\n').map_or("", |(_, rest)| rest);
                continue;
            }
            if calls.len() >= 16 {
                return None;
            }
            // Also accept a result bound once and printed immediately.
            let binding = if self.take("const") {
                if !self.0.starts_with(char::is_whitespace) {
                    return None;
                }
                let ident = self.0.trim_start();
                let n = ident
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count();
                if n == 0 || ident.as_bytes()[0].is_ascii_digit() {
                    return None;
                }
                self.0 = &ident[n..];
                self.expect("=")?;
                Some(&ident[..n])
            } else {
                self.expect("text")?;
                self.expect("(")?;
                None
            };
            let stringify = binding.is_none() && self.take("JSON.stringify");
            if stringify {
                self.expect("(")?;
            }
            self.expect("await")?;
            if !self.0.starts_with(char::is_whitespace) {
                return None;
            }
            self.expect("tools.")?;
            let call = if self.take("apply_patch") {
                self.expect("(")?;
                ExecCall::Patch(self.string()?)
            } else {
                let poll = self.take("write_stdin");
                if !poll {
                    self.expect("exec_command")?;
                }
                self.expect("(")?;
                self.object(poll)?
            };
            self.expect(")")?;
            if let Some(binding) = binding {
                self.take(";");
                self.expect("text")?;
                self.expect("(")?;
                self.expect(binding)?;
            }
            if stringify {
                self.expect(")")?;
            }
            self.expect(")")?;
            self.take(";");
            calls.push(call);
        }
        (!calls.is_empty()).then_some(calls)
    }
}

impl ExecCall {
    fn display(&self) -> (&'static str, String, Option<String>) {
        match self {
            Self::Command(cmd) => (
                "exec_command",
                shorten_one_line(cmd.trim().lines().next().unwrap_or_default()),
                Some(cmd.clone()),
            ),
            Self::Poll(id) => ("write_stdin", format!("Session {id}"), None),
            Self::Patch(_) => ("exec", "Apply patch".into(), None),
        }
    }
}

fn exec_patch_files(patch: &str) -> Option<Vec<(&str, String)>> {
    let mut lines = patch.trim().lines();
    if lines.next()?.trim() != "*** Begin Patch" || lines.next_back()?.trim() != "*** End Patch" {
        return None;
    }
    let mut files: Vec<(&str, String)> = Vec::new();
    for line in lines {
        if let Some(path) = ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
            .iter()
            .find_map(|p| line.strip_prefix(p))
        {
            if files.len() >= 32 {
                return None;
            }
            files.push((path, String::from("*** Begin Patch\n")));
        } else if let Some(path) = line.strip_prefix("*** Move to: ") {
            files.last_mut()?.0 = path;
        } else if line.starts_with("*** ") && line != "*** End of File" {
            return None;
        }
        let (_, detail) = files.last_mut()?;
        detail.push_str(line);
        detail.push('\n');
    }
    for (path, detail) in &mut files {
        if path.is_empty() || path.trim() != *path || path.chars().any(char::is_control) {
            return None;
        }
        detail.push_str("*** End Patch");
    }
    (!files.is_empty()).then_some(files)
}

fn exec_timing(time: &str) -> bool {
    let duration = |s: &str| s.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0);
    if let Some(wall) = time.strip_suffix(" seconds") {
        return duration(wall);
    }
    let Some((wall, detail)) = time.split_once(" seconds (code-mode ") else {
        return false;
    };
    let Some((code, overhead)) = detail.split_once(" seconds; overhead ") else {
        return false;
    };
    duration(wall)
        && duration(code)
        && overhead
            .strip_suffix(" seconds)")
            .is_some_and(|s| s.parse::<f64>().is_ok_and(f64::is_finite))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecEnvelope {
    Bare,
    Running(ExecCell),
    Completed,
    Failed,
    Terminated,
}

// Parse complete JSON values only, never stdout, embedded prose or an
// incomplete tail. Each printed call consumes exactly one value in order.
struct ExecOutput<'a> {
    raw: &'a str,
    failed: bool,
    chunks: Cow<'a, [Value]>,
    envelope: ExecEnvelope,
    complete: bool,
    diagnostic: Option<&'a str>,
    tail: Option<&'a str>,
}

impl<'a> ExecOutput<'a> {
    fn new(payload: &'a Value, blocks: Option<&'a [Value]>, raw: &'a str, count: usize) -> Self {
        let mut result = Self {
            raw,
            failed: payload.get("success").and_then(Value::as_bool) == Some(false),
            chunks: Cow::Borrowed(&[]),
            envelope: ExecEnvelope::Bare,
            complete: false,
            diagnostic: None,
            tail: None,
        };
        // Keep structured results separate from their stdout. Dropping an
        // unrecognized block could shift a later success onto the wrong patch.
        let objects = blocks.or_else(|| {
            payload
                .get("output")
                .filter(|v| v.is_object())
                .map(std::slice::from_ref)
        });
        if let Some(objects) = objects {
            // A split truncation notice can exceed one text block per call.
            // Validate only a bounded prefix and never decode excess blocks.
            let objects = &objects[..objects.len().min(count + 1)];
            if objects
                .iter()
                .all(|v| v.is_object() && v.get("type").is_none() && v.get("text").is_none())
            {
                if objects.len() <= count {
                    result.chunks = Cow::Borrowed(objects);
                }
                return result;
            }
            if objects.iter().any(|v| {
                let text = v.as_str().or_else(|| v.get("text")?.as_str());
                text.is_none_or(|s| s.trim().is_empty())
                    || v.get("type").is_some_and(|t| {
                        !matches!(t.as_str(), Some("input_text" | "output_text" | "text"))
                    })
            }) {
                return result;
            }
        }
        // Recognize the host status even if the body exceeds the decode
        // budget. A terminal wait must retire its cursor in that case too.
        let limit = raw.floor_char_boundary(512 * 1024);
        let mut body = raw[..limit].trim();
        if body.starts_with("Script ") {
            let Some((status, rest)) = body.split_once("\nWall time ") else {
                return result;
            };
            let Some((time, output)) = rest.split_once("\nOutput:") else {
                return result;
            };
            if !exec_timing(time) || (!output.is_empty() && !output.starts_with('\n')) {
                return result;
            }
            body = output.trim_start();
            match status {
                "Script completed" => result.envelope = ExecEnvelope::Completed,
                "Script terminated" => result.envelope = ExecEnvelope::Terminated,
                "Script failed" => {
                    result.envelope = ExecEnvelope::Failed;
                    result.failed = true;
                    // Only a terminal diagnostic in a failed envelope separates
                    // earlier confirmed results from the operation that threw.
                    let at = if body.starts_with("Script error:") {
                        0
                    } else if let Some(i) = body.find("\nScript error:") {
                        i + 1
                    } else {
                        return result;
                    };
                    let (prefix, diagnostic) = body.split_at(at);
                    result.diagnostic = Some(diagnostic);
                    body = prefix;
                }
                _ => {
                    let Some(cell) = status
                        .strip_prefix("Script running with cell ID ")
                        .and_then(ExecCell::parse)
                    else {
                        return result;
                    };
                    result.envelope = ExecEnvelope::Running(cell);
                }
            }
        }
        if limit < raw.len() || blocks.is_some_and(|b| b.len() > count + 1) {
            return result;
        }
        let mut chunks = Vec::new();
        let mut complete = true;
        let mut values = serde_json::Deserializer::from_str(body).into_iter::<Value>();
        while let Some(value) = values.next() {
            if chunks.len() == count {
                return result;
            }
            match value {
                Ok(v @ Value::Object(_)) => chunks.push(v),
                Err(e) if result.diagnostic.is_none() => {
                    let tail = body[values.byte_offset()..].trim();
                    // A separate Codex warning block can follow complete JSON
                    // results. Never search its contents for more operations.
                    let warning = tail.starts_with("Warning: truncated output")
                        && result.envelope != ExecEnvelope::Bare
                        && blocks
                            .and_then(|b| b.get(chunks.len() + 1))
                            .and_then(|v| v.get("text")?.as_str())
                            .map(str::trim)
                            == Some(tail);
                    if !e.is_eof() && !warning {
                        return result;
                    }
                    if !chunks.is_empty() {
                        result.tail = Some(tail);
                    }
                    complete = false;
                    break;
                }
                _ => return result,
            }
        }
        if result.diagnostic.is_some() && chunks.len() == count {
            return result;
        }
        result.complete = complete;
        result.chunks = Cow::Owned(chunks);
        result
    }
}

fn codex_exec_failed(output: &str) -> bool {
    let mut lines = output.lines();
    let mut first = lines.next().unwrap_or_default();
    if first.starts_with("Chunk ID: ") {
        first = lines.next().unwrap_or_default();
    }
    first.starts_with("Wall time: ")
        && lines
            .next()
            .and_then(|line| line.strip_prefix("Process exited with code "))
            .and_then(|code| code.parse::<i32>().ok())
            .is_some_and(|code| code != 0)
}

fn clean_codex_user_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Skip Codex system-injected context blocks stored as user messages in rollouts.
    for prefix in [
        "<environment_context>",
        "<INSTRUCTIONS>",
        "<permissions instructions>",
        "# AGENTS.md instructions",
        "<collaboration_mode>",
    ] {
        if trimmed.starts_with(prefix) {
            return None;
        }
    }
    Some(trimmed.to_owned())
}

fn extract_content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| {
                let t = b.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(t, "text" | "input_text" | "output_text" | "") {
                    b.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn extract_tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| {
                b.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| b.as_str())
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(map)) => {
            if let Some(out) = map.get("output").and_then(Value::as_str) {
                return out.to_owned();
            }
            if let Some(stdout) = map.get("stdout").and_then(Value::as_str) {
                return stdout.to_owned();
            }
            serde_json::to_string_pretty(map).unwrap_or_default()
        }
        _ => String::new(),
    }
}

fn format_tool_call(
    name: &str,
    input: &Value,
    cwd: Option<&str>,
) -> (String, Option<String>, bool) {
    let str_field = |keys: &[&str]| -> Option<&str> {
        keys.iter()
            .find_map(|k| input.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "bash" | "shell" | "run_command" | "exec_command" | "shell_command" => {
            if let Some(cmd) = str_field(&["command", "CommandLine", "cmd"]) {
                let first = cmd.lines().next().unwrap_or(cmd);
                let summary = shorten_one_line(first);
                let (detail, _) = truncate_str(cmd, MAX_DETAIL_BYTES);
                return (summary, Some(detail), false);
            }
            if let Some(arr) = input.get("command").and_then(Value::as_array) {
                let joined = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ");
                if !joined.is_empty() {
                    let summary = shorten_one_line(&joined);
                    let (detail, _) = truncate_str(&joined, MAX_DETAIL_BYTES);
                    return (summary, Some(detail), false);
                }
            }
        }
        "edit"
        | "edit_file"
        | "multiedit"
        | "replace_file_content"
        | "multi_replace_file_content" => {
            let path = str_field(&["file_path", "filePath", "path", "Path", "TargetFile"])
                .map(|p| short_path(p, cwd))
                .unwrap_or_default();
            if let Some(diff) = format_edit_diff(input) {
                return (path, Some(diff), true);
            }
            if !path.is_empty() {
                return (path, None, false);
            }
        }
        "apply_patch" => {
            if let Some(patch) = input.as_str().or_else(|| str_field(&["patch", "input"])) {
                let file = patch
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("*** Update File: ")
                            .or_else(|| l.strip_prefix("*** Add File: "))
                            .or_else(|| l.strip_prefix("*** Delete File: "))
                    })
                    .map(|p| short_path(p.trim(), cwd))
                    .unwrap_or_else(|| "patch".into());
                let (detail, _) = truncate_str(patch, MAX_DETAIL_BYTES);
                return (file, Some(detail), true);
            }
        }
        "write" | "write_file" | "write_to_file" => {
            if let Some(path) = str_field(&["file_path", "filePath", "path", "Path", "TargetFile"])
            {
                let summary = short_path(path, cwd);
                let detail = str_field(&["content", "Content", "CodeContent"])
                    .map(|c| truncate_str(c, MAX_DETAIL_BYTES).0);
                return (summary, detail, false);
            }
        }
        "read" | "read_file" | "view_file" => {
            if let Some(path) =
                str_field(&["file_path", "filePath", "path", "Path", "AbsolutePath"])
            {
                return (short_path(path, cwd), None, false);
            }
        }
        "grep" | "glob" | "search_web" => {
            if let Some(pat) = str_field(&["pattern", "query", "Query"]) {
                let scope = str_field(&["path"]).map(|p| short_path(p, cwd));
                let summary = match scope {
                    Some(s) => shorten_one_line(&format!("{pat} in {s}")),
                    None => shorten_one_line(pat),
                };
                return (summary, None, false);
            }
        }
        "agent" | "task" | "invoke_subagent" => {
            if let Some(desc) = str_field(&["description", "Role", "prompt", "Prompt"]) {
                return (shorten_one_line(desc), None, false);
            }
        }
        _ => {}
    }

    // Generic fallback: summarize the first concise string argument, keep bounded JSON detail.
    if let Some(s) = input.as_str() {
        let trimmed = s.trim();
        let (detail, _) = truncate_str(trimmed, MAX_DETAIL_BYTES);
        return (
            shorten_one_line(trimmed),
            (!trimmed.is_empty()).then_some(detail),
            false,
        );
    }
    if let Some(obj) = input.as_object() {
        let summary = str_field(&[
            "description",
            "command",
            "file_path",
            "path",
            "pattern",
            "query",
            "url",
            "skill",
        ])
        .map(|s| short_path(s, cwd))
        .unwrap_or_else(|| {
            obj.values()
                .find_map(Value::as_str)
                .map(shorten_one_line)
                .unwrap_or_default()
        });
        let detail = (!obj.is_empty())
            .then(|| serde_json::to_string_pretty(input).ok())
            .flatten()
            .map(|j| truncate_str(&j, MAX_DETAIL_BYTES).0);
        return (shorten_one_line(&summary), detail, false);
    }
    (String::new(), None, false)
}

fn format_edit_diff(input: &Value) -> Option<String> {
    // A single Claude, Pi or Antigravity call may contain several replacements.
    let edits = input
        .get("edits")
        .or_else(|| input.get("ReplacementChunks"))
        .and_then(Value::as_array)
        .map_or(std::slice::from_ref(input), Vec::as_slice);
    if edits.is_empty() {
        return None;
    }
    let mut out = String::new();
    'edits: for edit in edits {
        let field = |keys: &[&str]| keys.iter().find_map(|key| edit.get(*key)?.as_str());
        let old = field(&[
            "old_string",
            "oldString",
            "oldText",
            "Target",
            "TargetContent",
        ])?;
        let new = field(&[
            "new_string",
            "newString",
            "newText",
            "Replacement",
            "ReplacementContent",
        ])?;
        if !out.is_empty() {
            out.push_str("@@\n");
            if out.len() >= MAX_DETAIL_BYTES {
                break;
            }
        }
        for (prefix, text) in [('-', old), ('+', new)] {
            for line in text.lines() {
                out.push(prefix);
                let remaining = MAX_DETAIL_BYTES.saturating_sub(out.len());
                out.push_str(&line[..line.floor_char_boundary(remaining)]);
                if line.len() >= remaining {
                    break 'edits;
                }
                out.push('\n');
            }
        }
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out.truncate(out.floor_char_boundary(MAX_DETAIL_BYTES));
    Some(out)
}

fn short_path(path: &str, cwd: Option<&str>) -> String {
    if let Some(cwd) = cwd {
        let prefix = cwd.trim_end_matches('/');
        if let Some(rel) = path
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('/'))
            && !rel.is_empty()
        {
            return shorten_one_line(rel);
        }
    }
    shorten_one_line(path)
}

fn shorten_one_line(s: &str) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_SUMMARY_CHARS {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(MAX_SUMMARY_CHARS - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}

fn truncate_str(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_owned(), true)
}

/// Parse an integer epoch timestamp (seconds or ms) or ISO-8601 RFC-3339 string to Unix ms.
fn parse_timestamp_ms(val: Option<&Value>) -> Option<u64> {
    match val? {
        Value::Number(n) => {
            let v = n.as_u64()?;
            // Distinguish seconds (< 10^11) from milliseconds.
            Some(if v < 100_000_000_000 { v * 1000 } else { v })
        }
        Value::String(s) => parse_rfc3339_ms(s),
        _ => None,
    }
}

fn file_identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

pub(crate) enum BoundedLine {
    Eof,
    Incomplete,
    Complete(usize),
    Oversized(u64),
}

/// Reads a single `\n`-terminated line without ever buffering more than `max_bytes + 1` bytes.
/// Oversized lines are skipped in `BufReader`-sized chunks while still reporting their exact
/// byte length so callers advance file offsets cleanly.
pub(crate) fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    use std::io::Read;
    buf.clear();
    let n = reader
        .by_ref()
        .take((max_bytes as u64).saturating_add(1))
        .read_until(b'\n', buf)?;
    if n == 0 {
        return Ok(BoundedLine::Eof);
    }
    if buf.last() == Some(&b'\n') {
        if buf.len() <= max_bytes {
            return Ok(BoundedLine::Complete(n));
        }
        return Ok(BoundedLine::Oversized(n as u64));
    }
    if buf.len() <= max_bytes {
        return Ok(BoundedLine::Incomplete);
    }
    let mut skipped = n as u64;
    buf.clear();
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(BoundedLine::Incomplete);
        }
        if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            reader.consume(take);
            skipped += take as u64;
            return Ok(BoundedLine::Oversized(skipped));
        }
        let len = chunk.len();
        reader.consume(len);
        skipped += len as u64;
    }
}

/// Minimal UTC RFC-3339 parser (`YYYY-MM-DDTHH:MM:SS(.fff)?Z`) without adding extra dependencies.
fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.len() < 20 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let rest = s.get(19..)?;
    let (frac_ms, tz_part) = if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let digits = after_dot.get(..digits_len)?;
        let ms = match digits.len() {
            0 => 0,
            1 => digits.parse::<i64>().ok()? * 100,
            2 => digits.parse::<i64>().ok()? * 10,
            _ => digits.get(..3)?.parse::<i64>().ok()?,
        };
        (ms, after_dot.get(digits_len..)?)
    } else {
        (0, rest)
    };
    let tz_offset_secs: i64 = if tz_part == "Z" || tz_part == "z" {
        0
    } else if tz_part.len() == 6 && matches!(tz_part.as_bytes()[0], b'+' | b'-') {
        if tz_part.as_bytes().get(3) != Some(&b':') {
            return None;
        }
        let sign = if tz_part.starts_with('-') { -1 } else { 1 };
        let oh: i64 = tz_part.get(1..3)?.parse().ok()?;
        let om: i64 = tz_part.get(4..6)?.parse().ok()?;
        if oh > 23 || om > 59 {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };
    let days = days_from_civil(year, month as i64, day as i64);
    let secs = days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_secs;
    u64::try_from(secs * 1000 + frac_ms).ok()
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ---------------------------------------------------------------------------
// Agent media extraction, validation, and safe path / re-hydration reading
// ---------------------------------------------------------------------------

pub(crate) fn is_valid_media_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn sha256_path_id(resolved_path: &Path, cwd: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"path:");
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        hasher.update(resolved_path.as_os_str().as_bytes());
    }
    #[cfg(not(unix))]
    {
        hasher.update(resolved_path.to_string_lossy().as_bytes());
    }
    hasher.update(b"\0");
    if let Some(c) = cwd {
        hasher.update(c.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn normalize_declared_raster_mime(raw: &str) -> Option<&'static str> {
    let base = raw.split(';').next().unwrap_or(raw).trim();
    if base.eq_ignore_ascii_case("image/png") {
        Some("image/png")
    } else if base.eq_ignore_ascii_case("image/jpeg") || base.eq_ignore_ascii_case("image/jpg") {
        Some("image/jpeg")
    } else if base.eq_ignore_ascii_case("image/webp") {
        Some("image/webp")
    } else if base.eq_ignore_ascii_case("image/gif") {
        Some("image/gif")
    } else if base.eq_ignore_ascii_case("image/heic") || base.eq_ignore_ascii_case("image/heif") {
        Some("image/heic")
    } else {
        None
    }
}

fn mime_from_image_extension(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("png") {
        Some("image/png")
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        Some("image/jpeg")
    } else if ext.eq_ignore_ascii_case("webp") {
        Some("image/webp")
    } else if ext.eq_ignore_ascii_case("gif") {
        Some("image/gif")
    } else if ext.eq_ignore_ascii_case("heic") || ext.eq_ignore_ascii_case("heif") {
        Some("image/heic")
    } else {
        None
    }
}

fn detect_raster_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if bytes.len() >= 3 && &bytes[..3] == b"\xff\xd8\xff" {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && matches!(
            &bytes[8..12],
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1"
        )
    {
        return Some("image/heic");
    }
    None
}

fn extract_raster_dimensions(mime: &str, bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    match mime {
        "image/png" => {
            if bytes.len() >= 24 && &bytes[12..16] == b"IHDR" {
                let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
                let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
                return (Some(w), Some(h));
            }
        }
        "image/gif" => {
            if bytes.len() >= 10 {
                let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
                let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
                return (Some(w), Some(h));
            }
        }
        "image/webp" => {
            if bytes.len() >= 30 && &bytes[12..16] == b"VP8X" {
                let w = 1 + (u32::from(bytes[24])
                    | (u32::from(bytes[25]) << 8)
                    | (u32::from(bytes[26]) << 16));
                let h = 1 + (u32::from(bytes[27])
                    | (u32::from(bytes[28]) << 8)
                    | (u32::from(bytes[29]) << 16));
                return (Some(w), Some(h));
            }
            if bytes.len() >= 30 && &bytes[12..16] == b"VP8 " && &bytes[23..26] == b"\x9d\x01\x2a" {
                let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff);
                let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff);
                return (Some(w), Some(h));
            }
            if bytes.len() >= 25 && &bytes[12..16] == b"VP8L" && bytes[20] == 0x2f {
                let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
                let w = (bits & 0x3fff) + 1;
                let h = ((bits >> 14) & 0x3fff) + 1;
                return (Some(w), Some(h));
            }
        }
        "image/jpeg" => {
            let mut i = 2usize;
            while i + 4 <= bytes.len() {
                if bytes[i] != 0xff {
                    i += 1;
                    continue;
                }
                while i < bytes.len() && bytes[i] == 0xff {
                    i += 1;
                }
                if i >= bytes.len() {
                    break;
                }
                let marker = bytes[i];
                i += 1;
                if matches!(marker, 0xd8 | 0xd9 | 0x01 | 0xd0..=0xd7) {
                    continue;
                }
                if i + 2 > bytes.len() {
                    break;
                }
                let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
                if seg_len < 2 || i + seg_len > bytes.len() {
                    break;
                }
                if matches!(
                    marker,
                    0xc0 | 0xc1 | 0xc2 | 0xc3 | 0xc5 | 0xc6 | 0xc7 | 0xc9 | 0xca | 0xcb | 0xcd | 0xce | 0xcf
                ) && seg_len >= 7
                {
                    let h = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
                    let w = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
                    return (Some(w), Some(h));
                }
                i += seg_len;
            }
        }
        _ => {}
    }
    (None, None)
}

fn media_ref_id(m: &AgentMediaRef) -> &str {
    match m {
        AgentMediaRef::Inline { id, .. } | AgentMediaRef::Path { id, .. } => id,
    }
}

fn push_unique_media_ref(out: &mut Vec<AgentMediaRef>, media: AgentMediaRef) {
    let target = media_ref_id(&media);
    if !out.iter().any(|existing| media_ref_id(existing) == target) {
        out.push(media);
    }
}

fn decode_inline_base64_image(
    declared_mime: Option<&str>,
    raw_data: &str,
) -> Option<(&'static str, Vec<u8>)> {
    let (uri_mime, payload) = if let Some(rest) = raw_data.trim().strip_prefix("data:") {
        let (header, b64) = rest.split_once(',')?;
        if !header
            .split(';')
            .any(|seg| seg.trim().eq_ignore_ascii_case("base64"))
        {
            return None;
        }
        let mime = header.split(';').next()?.trim();
        (Some(mime), b64)
    } else {
        (None, raw_data)
    };

    let effective_declared = match (declared_mime, uri_mime) {
        (Some(a), Some(b)) => {
            let na = normalize_declared_raster_mime(a)?;
            let nb = normalize_declared_raster_mime(b)?;
            if na != nb {
                return None;
            }
            Some(na)
        }
        (Some(a), None) => Some(normalize_declared_raster_mime(a)?),
        (None, Some(b)) => Some(normalize_declared_raster_mime(b)?),
        (None, None) => None,
    };

    let owned_compact;
    let compact_bytes: &[u8] = if !payload.bytes().any(|b| b.is_ascii_whitespace()) {
        payload.as_bytes()
    } else {
        owned_compact = payload
            .bytes()
            .filter(|b| !b.is_ascii_whitespace())
            .collect::<Vec<u8>>();
        &owned_compact
    };
    if compact_bytes.is_empty() || (compact_bytes.len() / 4) * 3 > AGENT_MEDIA_MAX_BYTES + 4 {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(compact_bytes)
        .ok()?;
    if decoded.is_empty() || decoded.len() > AGENT_MEDIA_MAX_BYTES {
        return None;
    }
    let detected = detect_raster_mime(&decoded)?;
    if !AGENT_MEDIA_ALLOWED_MIMES.contains(&detected) {
        return None;
    }
    if let Some(decl) = effective_declared
        && decl != detected
    {
        return None;
    }
    Some((detected, decoded))
}

fn lexical_normalize_path(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut out = PathBuf::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                out.push(Component::RootDir.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() || (has_root && out.as_os_str().is_empty()) {
                    return None;
                }
                if has_root && out == Path::new("") {
                    out.push(Component::RootDir.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    if has_root && out.as_os_str().is_empty() {
        return None;
    }
    Some(out)
}

fn percent_decode_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                let byte = ((h << 4) | l) as u8;
                if byte == 0 {
                    return None;
                }
                out.push(byte);
                i += 3;
                continue;
            }
        }
        if bytes[i] == 0 {
            return None;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn resolve_local_image_path(
    raw: &str,
    cwd: Option<&str>,
) -> Option<(PathBuf, &'static str, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    if let Some(colon) = trimmed.find("://") {
        let scheme = &trimmed[..colon];
        if !scheme.eq_ignore_ascii_case("file") {
            return None;
        }
    } else if trimmed.starts_with("data:") {
        return None;
    }

    let decoded_storage: String;
    let raw_path = if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"file://"))
    {
        let rest = &trimmed[7..];
        let path_part = if let Some(after_host) = rest.strip_prefix("localhost/") {
            format!("/{after_host}")
        } else if rest.starts_with('/') {
            rest.to_owned()
        } else {
            return None;
        };
        decoded_storage = percent_decode_path(&path_part)?;
        decoded_storage.as_str()
    } else {
        trimmed
    };

    let candidate = if let Some(rest) = raw_path.strip_prefix("~/") {
        std::env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)?
            .join(rest)
    } else if raw_path.starts_with('/') {
        PathBuf::from(raw_path)
    } else {
        let cwd_path = Path::new(cwd?);
        if !cwd_path.is_absolute() {
            return None;
        }
        cwd_path.join(raw_path)
    };

    let normalized = lexical_normalize_path(&candidate)?;
    let mime = mime_from_image_extension(&normalized)?;
    let filename = normalized
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_owned);
    Some((normalized, mime, filename))
}

fn register_path_ref(
    resolved_path: PathBuf,
    mime: &'static str,
    alt: Option<String>,
    cwd: Option<&str>,
    store: &mut AgentMediaStore,
) -> AgentMediaRef {
    let id = sha256_path_id(&resolved_path, cwd);
    let path_str = resolved_path.to_string_lossy().into_owned();
    store.register_path(
        &id,
        PathMediaEntry {
            resolved_path,
            cwd: cwd.map(str::to_owned),
            mime: Some(mime.to_owned()),
        },
    );
    AgentMediaRef::Path {
        id,
        path: path_str,
        cwd: cwd.map(str::to_owned),
        mime: Some(mime.to_owned()),
        alt,
    }
}

fn register_inline_bytes_ref(
    mime: &'static str,
    bytes: Vec<u8>,
    alt: Option<String>,
    origin: Option<(&Path, u64)>,
    store: &mut AgentMediaStore,
) -> AgentMediaRef {
    let id = sha256_hex(&bytes);
    let byte_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let (width, height) = extract_raster_dimensions(mime, &bytes);
    store.record_inline(&id, mime, bytes, origin);
    AgentMediaRef::Inline {
        id,
        mime: mime.to_owned(),
        width,
        height,
        byte_len,
        alt,
    }
}

fn extract_media_from_block(
    block: &Value,
    cwd: Option<&str>,
    origin: Option<(&Path, u64)>,
    store: &mut AgentMediaStore,
) -> Option<AgentMediaRef> {
    let alt = block
        .get("alt")
        .or_else(|| block.get("filename"))
        .or_else(|| block.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    // 1. Nested `source` object (Anthropic / Claude / Pi style).
    if let Some(source) = block.get("source") {
        let stype = source.get("type").and_then(Value::as_str).unwrap_or("");
        if stype == "base64" || source.get("data").is_some() {
            let declared = source
                .get("media_type")
                .or_else(|| source.get("mimeType"))
                .or_else(|| source.get("mime"))
                .and_then(Value::as_str);
            if let Some(data_str) = source.get("data").and_then(Value::as_str)
                && let Some((mime, bytes)) = decode_inline_base64_image(declared, data_str)
            {
                return Some(register_inline_bytes_ref(mime, bytes, alt, origin, store));
            }
        }
        if let Some(raw_path) = source
            .get("path")
            .or_else(|| source.get("url"))
            .and_then(Value::as_str)
            && let Some((resolved, mime, _fname)) = resolve_local_image_path(raw_path, cwd)
        {
            return Some(register_path_ref(resolved, mime, alt, cwd, store));
        }
    }

    // 2. Direct `data` field + `mimeType` / `mime_type` / `media_type` / `mime` (Pi / OpenCode).
    if let Some(data_str) = block.get("data").and_then(Value::as_str) {
        let declared = block
            .get("mimeType")
            .or_else(|| block.get("mime_type"))
            .or_else(|| block.get("media_type"))
            .or_else(|| block.get("mime"))
            .and_then(Value::as_str);
        if let Some((mime, bytes)) = decode_inline_base64_image(declared, data_str) {
            return Some(register_inline_bytes_ref(mime, bytes, alt, origin, store));
        }
    }

    // 3. `image_url` or `url` (`data:` base64 URI or local/`file://` path — Codex / OpenCode).
    let url_val = block
        .get("image_url")
        .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)))
        .or_else(|| block.get("url").and_then(Value::as_str))
        .or_else(|| block.get("path").and_then(Value::as_str));
    if let Some(raw) = url_val {
        let declared = block
            .get("mimeType")
            .or_else(|| block.get("mime_type"))
            .or_else(|| block.get("mime"))
            .and_then(Value::as_str);
        if raw.trim_start().starts_with("data:") {
            if let Some((mime, bytes)) = decode_inline_base64_image(declared, raw) {
                return Some(register_inline_bytes_ref(mime, bytes, alt, origin, store));
            }
            return None;
        }
        if let Some((resolved, mime, _fname)) = resolve_local_image_path(raw, cwd) {
            return Some(register_path_ref(resolved, mime, alt, cwd, store));
        }
    }

    // 4. Plain string entry (e.g. `agy` path string in an images array).
    if let Some(raw) = block.as_str()
        && let Some((resolved, mime, _fname)) = resolve_local_image_path(raw, cwd)
    {
        return Some(register_path_ref(resolved, mime, None, cwd, store));
    }

    None
}

/// Collects inline base64 images from a single JSON value (for off-lock JSONL re-hydration).
fn collect_inline_images_in_value(val: &Value, target_id: &str) -> Option<(&'static str, Vec<u8>)> {
    collect_inline_images_in_value_depth(val, target_id, 0)
}

fn collect_inline_images_in_value_depth(
    val: &Value,
    target_id: &str,
    depth: u8,
) -> Option<(&'static str, Vec<u8>)> {
    match val {
        Value::Object(map) => {
            if let Some(data_str) = map.get("data").and_then(Value::as_str) {
                let declared = map
                    .get("media_type")
                    .or_else(|| map.get("mimeType"))
                    .or_else(|| map.get("mime_type"))
                    .or_else(|| map.get("mime"))
                    .and_then(Value::as_str);
                if let Some((mime, bytes)) = decode_inline_base64_image(declared, data_str)
                    && sha256_hex(&bytes) == target_id
                {
                    return Some((mime, bytes));
                }
            }
            for key in ["image_url", "url"] {
                if let Some(raw) = map.get(key).and_then(Value::as_str)
                    && raw.trim_start().starts_with("data:")
                {
                    let declared = map
                        .get("mimeType")
                        .or_else(|| map.get("mime_type"))
                        .or_else(|| map.get("mime"))
                        .and_then(Value::as_str);
                    if let Some((mime, bytes)) = decode_inline_base64_image(declared, raw)
                        && sha256_hex(&bytes) == target_id
                    {
                        return Some((mime, bytes));
                    }
                }
            }
            for child in map.values() {
                if let Some(found) = collect_inline_images_in_value_depth(child, target_id, depth) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for child in items {
                if let Some(found) = collect_inline_images_in_value_depth(child, target_id, depth) {
                    return Some(found);
                }
            }
            None
        }
        Value::String(s) if depth < 4 => {
            let trimmed = s.trim();
            if (trimmed.starts_with('[') || trimmed.starts_with('{'))
                && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            {
                return collect_inline_images_in_value_depth(&parsed, target_id, depth + 1);
            }
            None
        }
        _ => None,
    }
}

fn unescape_posix_shell_word(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.next()
        {
            if matches!(
                next,
                ' ' | '\t'
                    | '\\'
                    | '\''
                    | '"'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '<'
                    | '>'
                    | '&'
                    | '|'
                    | ';'
                    | '$'
                    | '`'
                    | '*'
                    | '?'
                    | '!'
                    | '#'
                    | '~'
                    | '='
                    | ','
            ) {
                out.push(next);
            } else {
                out.push('\\');
                out.push(next);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn unescape_double_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.next()
        {
            if matches!(next, '\\' | '"' | '$' | '`') {
                out.push(next);
            } else {
                out.push('\\');
                out.push(next);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn unquote_path_token(raw: &str) -> String {
    let s = raw.trim();
    let s = s.strip_prefix('@').unwrap_or(s);
    if s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2 {
        s[1..s.len() - 1].to_owned()
    } else if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        unescape_double_quoted(&s[1..s.len() - 1])
    } else {
        unescape_posix_shell_word(s)
    }
}

fn split_shell_whitespace(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            match quote {
                Some(q) => {
                    if b == b'\\' && q == b'"' && i + 1 < bytes.len() {
                        i += 1 + line[i + 1..].chars().next().map_or(0, char::len_utf8);
                        continue;
                    }
                    if b == q {
                        quote = None;
                    }
                    i += 1;
                }
                None => {
                    if b == b'\\' && i + 1 < bytes.len() {
                        i += 1 + line[i + 1..].chars().next().map_or(0, char::len_utf8);
                        continue;
                    }
                    if b == b'"' || b == b'\'' {
                        quote = Some(b);
                        i += 1;
                        continue;
                    }
                    if b.is_ascii_whitespace() {
                        break;
                    }
                    i += 1;
                }
            }
        }
        out.push(&line[start..i]);
    }
    out
}

fn is_candidate_path_token(tok: &str) -> bool {
    tok.starts_with('/')
        || tok.starts_with("~/")
        || tok.starts_with("./")
        || tok.starts_with("../")
        || tok
            .as_bytes()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"file://"))
        || (tok.contains('/') && !tok.contains("://") && !tok.starts_with("data:"))
}

fn try_extract_standalone_line_images(
    line: &str,
    cwd: Option<&str>,
    store: &mut AgentMediaStore,
    out: &mut Vec<AgentMediaRef>,
) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Single `[Image: /path/to/img.png]` token on its own line.
    if let Some(inner) = trimmed
        .strip_prefix("[Image:")
        .or_else(|| trimmed.strip_prefix("[image:"))
        .and_then(|s| s.strip_suffix(']'))
    {
        let cand = unquote_path_token(inner);
        if is_candidate_path_token(&cand)
            && let Some((resolved, mime, _fname)) = resolve_local_image_path(&cand, cwd)
        {
            push_unique_media_ref(
                out,
                register_path_ref(resolved, mime, None, cwd, store),
            );
            return true;
        }
    }

    // Whole line (possibly quoted, `@`-prefixed, or shell-escaped) is one path.
    let whole = unquote_path_token(trimmed);
    if is_candidate_path_token(&whole)
        && let Some((resolved, mime, _fname)) = resolve_local_image_path(&whole, cwd)
    {
        push_unique_media_ref(
            out,
            register_path_ref(resolved, mime, None, cwd, store),
        );
        return true;
    }

    // Multiple whitespace-separated paths on a standalone line (respecting shell escapes/quotes).
    let tokens = split_shell_whitespace(trimmed);
    if tokens.is_empty() {
        return false;
    }
    let mut parsed = Vec::with_capacity(tokens.len());
    for raw_tok in tokens {
        let tok = unquote_path_token(raw_tok.trim_end_matches(','));
        if !is_candidate_path_token(&tok) {
            return false;
        }
        let Some(res) = resolve_local_image_path(&tok, cwd) else {
            return false;
        };
        parsed.push(res);
    }
    for (resolved, mime, _fname) in parsed {
        push_unique_media_ref(
            out,
            register_path_ref(resolved, mime, None, cwd, store),
        );
    }
    true
}

fn scan_prose_line_images(
    line: &str,
    cwd: Option<&str>,
    store: &mut AgentMediaStore,
    out: &mut Vec<AgentMediaRef>,
) {
    // 1. Scan quoted strings first so paths with spaces are preserved.
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            if let Some(end_rel) = line[i + 1..].find(quote as char) {
                let inner = unescape_double_quoted(&line[i + 1..i + 1 + end_rel]);
                if is_candidate_path_token(&inner)
                    && let Some((resolved, mime, _fname)) = resolve_local_image_path(&inner, cwd)
                {
                    push_unique_media_ref(
                        out,
                        register_path_ref(resolved, mime, None, cwd, store),
                    );
                }
                i += 1 + end_rel + 1;
                continue;
            }
        }
        i += 1;
    }

    // 2. Scan shell-whitespace tokens (preserving `\ ` and stripping trailing sentence punctuation).
    for raw_tok in split_shell_whitespace(line) {
        let stripped = raw_tok
            .trim_start_matches(['(', '[', '<', '@'])
            .trim_end_matches([',', '.', ';', ':']);
        let tok = unquote_path_token(stripped);
        let tok = tok.trim_end_matches([')', ']', '>']);
        if is_candidate_path_token(tok)
            && let Some((resolved, mime, _fname)) = resolve_local_image_path(tok, cwd)
        {
            push_unique_media_ref(
                out,
                register_path_ref(resolved, mime, None, cwd, store),
            );
        }
    }
}

fn extract_user_prompt_images(
    text: &str,
    cwd: Option<&str>,
    store: &mut AgentMediaStore,
    out: &mut Vec<AgentMediaRef>,
) -> String {
    let mut kept_lines = Vec::new();
    let mut stripped_any = false;
    for line in text.lines() {
        if try_extract_standalone_line_images(line, cwd, store, out) {
            stripped_any = true;
        } else {
            scan_prose_line_images(line, cwd, store, out);
            kept_lines.push(line);
        }
    }
    if stripped_any {
        kept_lines.join("\n").trim().to_owned()
    } else {
        text.to_owned()
    }
}

fn extract_agy_uploaded_media_paths(
    raw: &str,
    cwd: Option<&str>,
    store: &mut AgentMediaStore,
    out: &mut Vec<AgentMediaRef>,
) {
    let mut rest = raw;
    while let Some(start) = rest.find("<ADDITIONAL_METADATA>") {
        let after = &rest[start + "<ADDITIONAL_METADATA>".len()..];
        let Some(end) = after.find("</ADDITIONAL_METADATA>") else {
            break;
        };
        let block = &after[..end];
        if block.contains("The user has uploaded ") {
            for line in block.lines() {
                let cleaned = line.trim().trim_start_matches(['-', '*']).trim();
                let cand = unquote_path_token(cleaned);
                if is_candidate_path_token(&cand)
                    && let Some((resolved, mime, _fname)) = resolve_local_image_path(&cand, cwd)
                {
                    push_unique_media_ref(
                        out,
                        register_path_ref(resolved, mime, None, cwd, store),
                    );
                } else {
                    scan_prose_line_images(cleaned, cwd, store, out);
                }
            }
        }
        rest = &after[end + "</ADDITIONAL_METADATA>".len()..];
    }
}

fn extract_markdown_images(
    text: &str,
    cwd: Option<&str>,
    store: &mut AgentMediaStore,
    out: &mut Vec<AgentMediaRef>,
) {
    let mut in_fence: Option<char> = None;
    let mut non_fenced = String::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(fence_ch) = in_fence {
            if trimmed.starts_with(&fence_ch.to_string().repeat(3)) {
                in_fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            in_fence = Some('`');
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = Some('~');
            continue;
        }
        non_fenced.push_str(line);
        non_fenced.push('\n');
    }

    let bytes = non_fenced.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut run_end = i;
            while run_end < bytes.len() && bytes[run_end] == b'`' {
                run_end += 1;
            }
            let tick_len = run_end - i;
            let mut k = run_end;
            let mut closed_at = None;
            while k < bytes.len() && bytes[k] != b'\n' {
                if bytes[k] == b'`' {
                    let mut close_end = k;
                    while close_end < bytes.len() && bytes[close_end] == b'`' {
                        close_end += 1;
                    }
                    if close_end - k == tick_len {
                        closed_at = Some(close_end);
                        break;
                    }
                    k = close_end;
                } else {
                    k += 1;
                }
            }
            i = closed_at.unwrap_or(run_end);
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'!' && bytes[i + 1] == b'[' {
            let Some(close_bracket_rel) = non_fenced[i + 2..].find(']') else {
                i += 2;
                continue;
            };
            let alt = non_fenced[i + 2..i + 2 + close_bracket_rel].trim();
            let after_bracket = i + 2 + close_bracket_rel + 1;
            if after_bracket < bytes.len() && bytes[after_bracket] == b'(' {
                // Find matching ')' outside optional `<...>`
                let mut j = after_bracket + 1;
                let mut angle_depth = 0usize;
                let mut found_close = None;
                while j < bytes.len() {
                    match bytes[j] {
                        b'<' => angle_depth += 1,
                        b'>' => angle_depth = angle_depth.saturating_sub(1),
                        b')' if angle_depth == 0 => {
                            found_close = Some(j);
                            break;
                        }
                        b'\n' => break,
                        _ => {}
                    }
                    j += 1;
                }
                if let Some(close_paren) = found_close {
                    let inside = non_fenced[after_bracket + 1..close_paren].trim();
                    let target = if let Some(inner) = inside.strip_prefix('<') {
                        inner.split('>').next().unwrap_or("").trim()
                    } else {
                        inside.split_whitespace().next().unwrap_or("")
                    };
                    if let Some((resolved, mime, _fname)) = resolve_local_image_path(target, cwd) {
                        let alt_opt = (!alt.is_empty()).then(|| alt.to_owned());
                        push_unique_media_ref(
                            out,
                            register_path_ref(resolved, mime, alt_opt, cwd, store),
                        );
                    }
                    i = close_paren + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
}

#[cfg(unix)]
fn open_regular_file_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_regular_file_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    std::fs::File::open(path)
}

pub(crate) fn rehydrate_inline_media(
    origin: &InlineOriginLookup,
    id: &str,
) -> Result<(String, Vec<u8>), String> {
    use std::io::{Seek, SeekFrom};
    if !is_valid_media_id(id) {
        return Err("invalid media id".into());
    }
    let mut file = open_regular_file_nofollow(&origin.transcript_path)
        .map_err(|e| format!("failed to open transcript for rehydration: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("failed to stat transcript: {e}"))?;
    if origin.line_offset >= meta.len() {
        return Err("transcript line offset out of range".into());
    }
    file.seek(SeekFrom::Start(origin.line_offset))
        .map_err(|e| format!("failed to seek transcript: {e}"))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let line_status = read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES)
        .map_err(|e| format!("failed to read transcript line: {e}"))?;
    match line_status {
        BoundedLine::Complete(_) => {}
        BoundedLine::Oversized(_) => {
            return Err("transcript line exceeds maximum bounded size".into());
        }
        BoundedLine::Eof | BoundedLine::Incomplete => {
            return Err("transcript line no longer complete".into());
        }
    }
    let val: Value =
        serde_json::from_slice(&line).map_err(|e| format!("invalid transcript JSON: {e}"))?;
    let (mime, bytes) = collect_inline_images_in_value(&val, id)
        .ok_or_else(|| "inline media hash no longer present at recorded line".to_owned())?;
    Ok((mime.to_owned(), bytes))
}

#[cfg(unix)]
fn pread_exact_or_eof(fd: std::os::unix::io::RawFd, mut offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut read_total = 0usize;
    while read_total < buf.len() {
        let rc = unsafe {
            libc::pread(
                fd,
                buf[read_total..].as_mut_ptr().cast(),
                buf.len() - read_total,
                offset as libc::off_t,
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            break;
        }
        read_total += rc as usize;
        offset = offset.saturating_add(rc as u64);
    }
    Ok(read_total)
}

#[cfg(unix)]
fn open_path_under_trusted_root(
    norm_path: &Path,
    trusted_roots: &[(PathBuf, PathBuf)],
) -> Result<std::fs::File, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{FromRawFd, OwnedFd};
    use std::path::Component;

    // Pick longest matching raw or canonical trusted root prefix.
    let mut best: Option<(usize, &Path, Vec<std::ffi::OsString>)> = None;
    for (raw_root, canon_root) in trusted_roots {
        for prefix in [canon_root.as_path(), raw_root.as_path()] {
            if let Ok(rel) = norm_path.strip_prefix(prefix) {
                let comps: Vec<std::ffi::OsString> = rel
                    .components()
                    .filter_map(|c| match c {
                        Component::Normal(s) => Some(s.to_os_string()),
                        _ => None,
                    })
                    .collect();
                if comps.is_empty() {
                    continue;
                }
                let score = prefix.as_os_str().len();
                if best.as_ref().is_none_or(|(best_score, _, _)| score > *best_score) {
                    best = Some((score, canon_root.as_path(), comps));
                }
            }
        }
    }

    let (_, canon_root, comps) =
        best.ok_or_else(|| "media path is outside trusted roots".to_owned())?;

    let root_c = CString::new(canon_root.as_os_str().as_bytes())
        .map_err(|_| "invalid NUL byte in trusted root".to_owned())?;
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if root_fd < 0 {
        return Err(format!(
            "failed to open trusted root: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };

    use std::os::unix::io::AsRawFd;
    for (idx, comp) in comps.iter().enumerate() {
        let is_last = idx + 1 == comps.len();
        let comp_c = CString::new(comp.as_bytes())
            .map_err(|_| "invalid NUL byte in path component".to_owned())?;
        let flags = if is_last {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        };
        let next_fd = unsafe { libc::openat(dir_fd.as_raw_fd(), comp_c.as_ptr(), flags) };
        if next_fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("failed to open media path safely: {err}"));
        }
        let next_owned = unsafe { OwnedFd::from_raw_fd(next_fd) };
        if is_last {
            return Ok(std::fs::File::from(next_owned));
        }
        dir_fd = next_owned;
    }
    Err("empty relative path".into())
}

pub(crate) fn read_path_media(
    entry: &PathMediaEntry,
    id: &str,
    offset: u64,
    max_bytes: usize,
    extra_roots: &[PathBuf],
) -> Result<AgentMediaChunk, String> {
    if !is_valid_media_id(id) {
        return Err("invalid media id".into());
    }
    if max_bytes == 0 || max_bytes > AGENT_MEDIA_CHUNK_MAX as usize {
        return Err("invalid chunk max_bytes".into());
    }
    if offset.checked_add(max_bytes as u64).is_none() {
        return Err("media read range overflow".into());
    }
    if sha256_path_id(&entry.resolved_path, entry.cwd.as_deref()) != id {
        return Err("media id mismatch".into());
    }

    let norm_path = lexical_normalize_path(&entry.resolved_path)
        .ok_or_else(|| "invalid media path".to_owned())?;
    if !norm_path.is_absolute() || mime_from_image_extension(&norm_path).is_none() {
        return Err("unsupported media path or extension".into());
    }

    let mut raw_candidates: Vec<PathBuf> = Vec::new();
    if let Some(cwd) = entry.cwd.as_deref() {
        let p = PathBuf::from(cwd);
        if p.is_absolute() {
            raw_candidates.push(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
    {
        raw_candidates.push(home);
    }
    raw_candidates.push(std::env::temp_dir());
    raw_candidates.push(PathBuf::from("/tmp"));
    raw_candidates.push(PathBuf::from("/private/tmp"));
    raw_candidates.push(PathBuf::from("/var/folders"));
    raw_candidates.push(PathBuf::from("/private/var/folders"));
    for root in extra_roots {
        if root.is_absolute() {
            raw_candidates.push(root.clone());
        }
    }

    let mut trusted_roots = Vec::new();
    for raw in raw_candidates {
        if let Some(norm_raw) = lexical_normalize_path(&raw)
            && norm_raw.parent().is_some()
            && let Ok(canon) = std::fs::canonicalize(&norm_raw)
            && canon.parent().is_some()
        {
            trusted_roots.push((norm_raw, canon));
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let file = open_path_under_trusted_root(&norm_path, &trusted_roots)?;
        let fd = file.as_raw_fd();
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(format!("fstat failed: {}", std::io::Error::last_os_error()));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err("media target is not a regular file".into());
        }
        if st.st_size <= 0 {
            return Err("media file is empty".into());
        }
        let total = st.st_size as u64;
        if total > AGENT_MEDIA_MAX_BYTES as u64 {
            return Err("media file exceeds 24 MiB limit".into());
        }
        if offset > total {
            return Err("media offset out of range".into());
        }

        let mut magic = [0u8; 32];
        let magic_len = pread_exact_or_eof(fd, 0, &mut magic)
            .map_err(|e| format!("failed to read media header: {e}"))?;
        let detected = detect_raster_mime(&magic[..magic_len])
            .ok_or_else(|| "media file is not a valid raster image".to_owned())?;
        if !AGENT_MEDIA_ALLOWED_MIMES.contains(&detected) {
            return Err("media MIME type not allowed".into());
        }

        finalize_path_media_chunk(fd, detected, total, offset, max_bytes)
    }

    #[cfg(not(unix))]
    {
        let _ = (trusted_roots, norm_path);
        Err("path media reading is only supported on unix".into())
    }
}

#[cfg(unix)]
fn finalize_path_media_chunk(
    fd: std::os::unix::io::RawFd,
    detected: &str,
    total: u64,
    offset: u64,
    max_bytes: usize,
) -> Result<AgentMediaChunk, String> {
    let want = (total - offset).min(max_bytes as u64) as usize;
    let mut buf = vec![0u8; want];
    let got = pread_exact_or_eof(fd, offset, &mut buf)
        .map_err(|e| format!("failed to read media chunk: {e}"))?;
    buf.truncate(got);
    if got == 0 && offset < total {
        return Err("media file changed while reading".into());
    }
    let eof = got < want || offset.saturating_add(got as u64) >= total;
    let total_bytes = if got < want {
        offset.saturating_add(got as u64)
    } else {
        total
    };
    Ok(AgentMediaChunk {
        mime: detected.to_owned(),
        data: buf,
        total_bytes,
        eof,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn append(path: &Path, line: &str) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.write_all(line.as_bytes()).unwrap();
    }

    #[test]
    fn parses_claude_transcript_incrementally_and_paginates() {
        let path = std::env::temp_dir().join(format!("thurm-stream-claude-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        append(
            &path,
            concat!(
                r#"{"type":"user","isSidechain":false,"timestamp":"2026-11-28T19:00:00.500Z","cwd":"/repo","message":{"role":"user","content":"Fix login"}}"#, "\n",
                r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"sidechain ignored"}}"#, "\n",
                r#"{"type":"assistant","isSidechain":false,"message":{"role":"assistant","content":[{"type":"thinking","thinking":"Checking auth"},{"type":"tool_use","id":"tu_1","name":"Edit","input":{"file_path":"/repo/src/auth.rs","old_string":"old","new_string":"new"}}]}}"#, "\n",
                r#"{"type":"user","isSidechain":false,"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","content":"Applied edit","is_error":false}]}}"#, "\n",
            ),
        );

        let src = TranscriptSource {
            agent_kind: "claude".into(),
            session_id: Some("sess-1".into()),
            path: path.clone(),
        };
        let mut stream = AgentStream::new();
        let d1 = stream.sync(7, Some(src.clone()), Some("/repo")).expect("initial delta");
        assert!(d1.reset);
        assert_eq!(d1.items.len(), 4);
        assert_eq!(d1.items[0].timestamp_ms, Some(1_795_892_400_500));
        assert!(matches!(&d1.items[0].kind, AgentItemKind::User { text } if text == "Fix login"));
        assert!(matches!(&d1.items[1].kind, AgentItemKind::Thinking { text } if text == "Checking auth"));
        assert!(matches!(
            &d1.items[2].kind,
            AgentItemKind::ToolCall { name, summary, detail: Some(d), is_diff: true, .. }
            if name == "Edit" && summary == "src/auth.rs" && d == "-old\n+new"
        ));
        assert!(matches!(
            &d1.items[3].kind,
            AgentItemKind::ToolResult { call_id, name: Some(n), output, is_error: false, .. }
            if call_id == "tu_1" && n == "Edit" && output == "Applied edit"
        ));

        // Partial line waits for newline.
        append(&path, r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"All "#);
        assert!(stream.sync(7, Some(src.clone()), Some("/repo")).is_none());
        append(&path, "done!\"}]}}\n");
        let d2 = stream.sync(7, Some(src.clone()), Some("/repo")).expect("incremental delta");
        assert!(!d2.reset);
        assert_eq!(d2.items.len(), 1);
        assert_eq!(d2.items[0].seq, 5);
        assert!(matches!(&d2.items[0].kind, AgentItemKind::Assistant { text } if text == "All done!"));

        // Pagination via before_seq.
        let latest = stream.snapshot(7, None, Some(2));
        assert_eq!(latest.items.iter().map(|i| i.seq).collect::<Vec<_>>(), vec![4, 5]);
        assert!(latest.has_more);
        let older = stream.snapshot(7, Some(4), Some(2));
        assert_eq!(older.items.iter().map(|i| i.seq).collect::<Vec<_>>(), vec![2, 3]);
        assert!(older.has_more);
        let oldest = stream.snapshot(7, Some(2), Some(5));
        assert_eq!(oldest.items.iter().map(|i| i.seq).collect::<Vec<_>>(), vec![1]);
        assert!(!oldest.has_more);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn codex_wrapper_requires_literal_calls_and_complete_evidence() {
        use serde_json::json;
        let patch = r#"text(await tools.apply_patch("*** Begin Patch\n*** Delete File: lost\n*** End Patch"))"#;
        for input in [
            format!("// {patch}"), format!("if(false) {patch}"), format!("text(`{patch}`)"),
            format!("/* {patch} */"), patch.replace("lost","lost\" + path + \""),
            "text(await tools.apply_patch(`*** Begin Patch\n*** Delete File: ${path}\n*** End Patch`))".into(),
            format!("{patch}{}", " ".repeat(MAX_DETAIL_BYTES)),
        ] {
            let rows = wrapped_exec(&input,json!("{}"));
            assert!(matches!(&rows[0],AgentItemKind::ToolCall{name,is_diff:false,summary,..} if name=="exec" && !summary.contains("tools.")), "{rows:?}");
        }
        for output in [
            "",
            "{",
            "{} example",
            "Example: {}",
            "Script failed\nWall time 0.1 seconds\nOutput:\n{}",
            r#"{"error":"failure"}"#,
        ] {
            let rows = wrapped_exec(patch, json!(output));
            assert!(
                !rows
                    .iter()
                    .any(|r| matches!(r, AgentItemKind::ToolCall { is_diff: true, .. })),
                "{rows:?}"
            );
        }
        for output in [
            r#"{"output":"exit_code:2","exit_code":0}"#,
            r#"{"output":"example","exit_code":2} is an example"#,
            r#"{"output":"partial","exit_code":2"#,
            r#"{"output":"running","session_id":2}"#,
        ] {
            let rows = wrapped_exec(
                "text(await tools.exec_command({cmd:'echo hi'}))",
                json!(output),
            );
            assert!(
                matches!(
                    &rows[1],
                    AgentItemKind::ToolResult {
                        is_error: false,
                        ..
                    }
                ),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn codex_wrapper_replays_partial_multi_call() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let source = TranscriptSource {
            agent_kind: "codex".into(),
            session_id: Some("test".into()),
            path: path.clone(),
        };
        let mut stream = AgentStream::with_limits(1, 1);
        let mut live = Vec::new();
        let input = r#"// @exec: {"yield_time_ms":100}
const res = await tools.exec_command({cmd:"echo \u2603"}); text(res)
text(await tools.apply_patch("*** Begin Patch\n*** Delete File: old\n*** End Patch"))
text(await tools.apply_patch("*** Begin Patch\n*** Add File: unseen\n+new\n*** End Patch"))
text(await tools.exec_command({cmd:"false"}))"#;
        for payload in [
            json!({"type":"custom_tool_call","name":"exec","call_id":"outer","input":input}),
            json!({"type":"custom_tool_call_output","call_id":"outer","output":json!([
                {"type":"input_text","text":"Script running with cell ID 123\nWall time 0.1 seconds\nOutput:\n"},
                {"type":"input_text","text":r#"{"chunk_id":"a","exit_code":2,"output":"failed"}"#},
                {"type":"input_text","text":"{}"}
            ]).to_string()}),
            json!({"type":"function_call","name":"wait","call_id":"poll","arguments":r#"{"cell_id":"123"}"#}),
            json!({"type":"function_call_output","call_id":"poll","output":exec_blocks("completed",&["{}",r#"{"exit_code":3,"output":"late"}"#])}),
        ] {
            if payload["type"] == "function_call" {
                assert_eq!(live.len(), 4, "{live:?}");
            }
            append(
                &path,
                &format!("{}\n", json!({"type":"response_item","payload":payload})),
            );
            if let Some(delta) = stream.sync_v2(1, Some(source.clone()), None) {
                live.extend(delta.items);
            }
        }
        assert_eq!(live.len(), 10, "{live:?}");
        assert!(
            matches!(&live[6].kind, AgentItemKind::ToolCall { call_id, summary, is_diff: true, .. }
            if call_id == "outer:exec:2" && summary == "unseen")
        );
        assert!(
            matches!(&live[9].kind, AgentItemKind::ToolResult { call_id, is_error: true, output, .. }
            if call_id == "outer:exec:3" && output == "late")
        );
        assert!(
            matches!(&live[0].kind,AgentItemKind::ToolCall{call_id,summary,..} if call_id=="outer" && summary=="echo ☃")
        );
        assert!(
            matches!(&live[1].kind,AgentItemKind::ToolResult{call_id,is_error:true,output,..} if call_id=="outer" && output=="failed")
        );
        assert!(
            matches!(&live[2].kind,AgentItemKind::ToolCall{call_id,summary,is_diff:true,..} if call_id!="outer" && summary=="old")
        );
        for item in live {
            assert_eq!(
                stream.page_v2(1, Some(item.seq + 1), Some(1), None).items,
                [item]
            );
        }
    }

    #[test]
    fn codex_wrapper_top_level_status_and_mismatched_chunks() {
        use serde_json::json;
        let command = "text(await tools.exec_command({cmd:'false'}))";
        for output in [
            json!({"exit_code":2}),
            json!([{"exit_code":2,"output":"bad"}]),
            json!(r#"{"exit_code":2}"#),
        ] {
            let rows = wrapped_exec(command, output);
            assert!(
                matches!(&rows[1], AgentItemKind::ToolResult { is_error: true, .. }),
                "{rows:?}"
            );
        }
        let script = format!(
            r#"{command};text(await tools.apply_patch("*** Begin Patch\n*** Delete File: skipped\n*** End Patch"))"#
        );
        let rows = wrapped_exec(&script, json!("{}\n{}"));
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r, AgentItemKind::ToolCall { is_diff: true, .. })),
            "{rows:?}"
        );
    }

    const EXEC_COMMAND: &str = r#"text(await tools.exec_command({cmd:"false"}))"#;
    const EXEC_PATCH: &str = r#"text(await tools.apply_patch("*** Begin Patch\n*** Add File: sample\n+demo\n*** End Patch"))"#;

    fn exec_blocks(status: &str, chunks: &[&str]) -> Value {
        use serde_json::json;
        let mut blocks = vec![
            json!({"type":"input_text","text":format!("Script {status}\nWall time 0.1 seconds\nOutput:\n")}),
        ];
        blocks.extend(
            chunks
                .iter()
                .map(|text| json!({"type":"input_text","text":text})),
        );
        Value::Array(blocks)
    }

    fn exec_wait_rows(input: &str, cell: &str, polls: &[(Value, Value)]) -> Vec<AgentItemKind> {
        exec_wait_rows_after(
            input,
            exec_blocks(&format!("running with cell ID {cell}"), &[]),
            polls,
        )
    }

    fn exec_wait_rows_after(
        input: &str,
        initial: Value,
        polls: &[(Value, Value)],
    ) -> Vec<AgentItemKind> {
        use serde_json::json;
        let mut stream = AgentStream::new();
        let mut added = Vec::new();
        let mut feed = |payload: Value| {
            stream.parse_codex(
                &json!({"type":"response_item","payload":payload}),
                None,
                (Path::new("rollout"), 0),
                &mut added,
            );
        };
        feed(json!({"type":"custom_tool_call","name":"exec","call_id":"outer","input":input}));
        feed(json!({"type":"custom_tool_call_output","call_id":"outer",
            "output":initial}));
        for (i, (args, output)) in polls.iter().enumerate() {
            let id = format!("wait-{i}");
            feed(
                json!({"type":"function_call","name":"wait","call_id":id,"arguments":args.to_string()}),
            );
            feed(json!({"type":"function_call_output","call_id":id,"output":output}));
        }
        added.into_iter().map(|r| r.item.kind).collect()
    }

    #[test]
    fn codex_wrapper_rejected_wait_preserves_cursor() {
        use serde_json::json;
        let diagnostic = "failed to parse function arguments: invalid type";
        for bad in [
            json!({"cell_id":7}),
            json!({"cell_id":"7","yield_time_ms":"late"}),
        ] {
            let rows = exec_wait_rows(
                EXEC_PATCH,
                "7",
                &[
                    (bad, json!(diagnostic)),
                    (json!({"cell_id":"7"}), exec_blocks("completed", &["{}"])),
                ],
            );
            assert!(
                matches!(&rows[1],AgentItemKind::ToolResult {call_id,output,is_error:true,..}
                if call_id=="wait-0" && output==diagnostic),
                "{rows:?}"
            );
            assert!(
                matches!(&rows[4],AgentItemKind::ToolCall {call_id,is_diff:true,..}
                if call_id=="outer"),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn codex_wrapper_wait_needs_matching_envelope() {
        use serde_json::json;
        let rows = exec_wait_rows(
            EXEC_PATCH,
            "7",
            &[
                (json!({"cell_id":"7"}), json!("{}")),
                (
                    json!({"cell_id":"7"}),
                    exec_blocks("running with cell ID 8", &["{}"]),
                ),
                (json!({"cell_id":"7"}), exec_blocks("completed", &["{}"])),
            ],
        );
        assert_eq!(rows.len(), 8, "{rows:?}");
        assert!(
            matches!(&rows[6], AgentItemKind::ToolCall { is_diff: true, .. }),
            "{rows:?}"
        );
    }

    const EXEC_WARNING: &str = "Warning: truncated output (original token count: 100)\nTotal output lines: 2\n\n{\"exit_code\":2…90 tokens truncated…}\n{}";

    #[test]
    fn codex_wrapper_wait_preview_after_progress() {
        use serde_json::json;
        let first = r#"{"exit_code":0,"output":"first"}"#;
        let large = format!(
            r#"{{"exit_code":2,"output":"late {}"}}"#,
            "x".repeat(512 * 1024)
        );
        let script = format!("{EXEC_COMMAND};{EXEC_COMMAND};{EXEC_PATCH}");
        for (status, body) in [
            ("completed", large.as_str()),
            ("terminated", EXEC_WARNING),
            ("running with cell ID 7", r#"{"exit_code":2"#),
        ] {
            let rows = exec_wait_rows_after(
                &script,
                exec_blocks("running with cell ID 7", &[first]),
                &[
                    (json!({"cell_id":"7"}), exec_blocks(status, &[body])),
                    (
                        json!({"cell_id":"7"}),
                        exec_blocks("completed", &[first, "{}"]),
                    ),
                ],
            );
            assert_eq!(rows.len(), 6, "{status}");
            assert!(
                matches!(&rows[1], AgentItemKind::ToolResult { call_id, output, .. }
                    if call_id == "outer" && output == "first")
            );
            assert!(
                matches!(&rows[3], AgentItemKind::ToolResult { call_id, output, truncated: true, is_error: false, .. }
                    if call_id == "wait-0" && output.contains(&body[..10]) && output.len() <= MAX_RESULT_BYTES),
                "{status} {:?}",
                rows[3]
            );
        }
    }

    #[test]
    fn codex_wrapper_interrupted_wait_keeps_its_own_preview() {
        use serde_json::json;
        let aborted = "aborted by user after 0.1s";
        let standalone = wrapped_exec(EXEC_PATCH, json!(aborted));
        assert!(
            matches!(standalone.as_slice(), [AgentItemKind::ToolResult {
            name: Some(name), output, truncated: false, ..
        }] if name == "exec" && output == aborted),
            "{standalone:?}"
        );
        let rows = exec_wait_rows(
            EXEC_PATCH,
            "7",
            &[
                (json!({"cell_id":"7"}), json!(aborted)),
                (
                    json!({"cell_id":"7"}),
                    exec_blocks("running with cell ID 7", &[]),
                ),
                (json!({"cell_id":"7"}), exec_blocks("terminated", &[])),
            ],
        );
        assert_eq!(rows.len(), 6);
        for (pair, expected) in rows.as_chunks::<2>().0.iter().zip([
            "aborted by user",
            "Script running",
            "Script terminated",
        ]) {
            assert!(
                matches!(&pair[1], AgentItemKind::ToolResult { name: Some(name), output, truncated: false, .. }
                    if name == "wait" && output.starts_with(expected)),
                "{pair:?}"
            );
        }
    }

    #[test]
    fn codex_wrapper_partial_preview_preserves_failure_once() {
        use serde_json::json;
        let script = format!("{EXEC_COMMAND};{EXEC_PATCH}");
        for tail in [r#"{"unfinished":"marker"#, EXEC_WARNING] {
            let output = exec_blocks("completed", &[r#"{"exit_code":2,"output":"bad"}"#, tail]);
            for rows in [
                wrapped_exec(&script, output.clone()),
                exec_wait_rows(&script, "7", &[(json!({"cell_id":"7"}), output)]),
            ] {
                let errors: Vec<_> = rows
                    .iter()
                    .filter_map(|r| match r {
                        AgentItemKind::ToolResult {
                            call_id,
                            is_error: true,
                            ..
                        } => Some(call_id.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(errors, ["outer"]);
                assert!(
                    rows.iter().any(|r| matches!(r, AgentItemKind::ToolResult {
                    output, truncated: true, is_error: false, ..
                } if output == tail)),
                    "{rows:?}"
                );
                assert!(
                    !rows
                        .iter()
                        .any(|r| matches!(r, AgentItemKind::ToolCall { is_diff: true, .. }))
                );
            }
        }
    }

    #[test]
    fn codex_wrapper_truncated_preview_closes_only_visible_call() {
        let script = format!("{EXEC_COMMAND};{EXEC_PATCH}");
        for status in ["completed", "terminated", "running with cell ID 7"] {
            let rows = wrapped_exec(&script, exec_blocks(status, &[EXEC_WARNING]));
            assert_eq!(rows.len(), 2, "{rows:?}");
            assert!(
                matches!(&rows[1], AgentItemKind::ToolResult {
                    call_id, name: Some(name), output, is_error: false, truncated: true
                } if call_id == "outer" && name == "exec_command" && output.ends_with(EXEC_WARNING)),
                "{rows:?}"
            );
            // No patch call was displayed. A neutral result still carries the warning.
            let patch = wrapped_exec(EXEC_PATCH, exec_blocks(status, &[EXEC_WARNING]));
            assert!(
                matches!(patch.as_slice(), [AgentItemKind::ToolResult {
                    call_id, name: Some(name), output, is_error: false, truncated: true
                }] if call_id == "outer" && name == "exec" && output.ends_with(EXEC_WARNING)),
                "{patch:?}"
            );
        }
        let rows = wrapped_exec(EXEC_COMMAND, exec_blocks("completed", &[]));
        assert!(matches!(
            rows.last(),
            Some(AgentItemKind::ToolResult {
                truncated: false,
                is_error: false,
                ..
            })
        ));
        assert_eq!(
            wrapped_exec(EXEC_COMMAND, exec_blocks("running with cell ID 7", &[])).len(),
            1
        );
    }

    #[test]
    fn codex_wrapper_truncated_wait_does_not_shift_later_results() {
        use serde_json::json;
        let script = format!("{EXEC_COMMAND};{EXEC_PATCH}");
        let large = format!("{EXEC_WARNING}{}", "x".repeat(512 * 1024));
        for (status, blocks) in [
            ("completed", &[large.as_str()][..]),
            ("terminated", &[r#"{"exit_code":2"#]),
            ("running with cell ID 7", &[EXEC_WARNING]),
            (
                "completed",
                &[
                    EXEC_WARNING,
                    "[Code Mode session output limit reached: omitted 4 text bytes]",
                    "{}",
                ],
            ),
        ] {
            let rows = exec_wait_rows(
                &script,
                "7",
                &[
                    (json!({"cell_id":"7"}), exec_blocks(status, blocks)),
                    (
                        json!({"cell_id":"7"}),
                        exec_blocks("completed", &[r#"{"exit_code":2}"#, "{}"]),
                    ),
                ],
            );
            assert_eq!(rows.len(), 6, "{status}");
            assert!(
                matches!(&rows[3], AgentItemKind::ToolResult {
                    call_id, output, is_error: false, truncated: true, ..
                } if call_id == "outer" && output.len() <= MAX_RESULT_BYTES && output.contains(&blocks[0][..10])),
                "{status}"
            );
        }
    }

    #[test]
    fn codex_wrapper_truncated_termination_closes_cell() {
        use serde_json::json;
        let rows = exec_wait_rows(
            EXEC_PATCH,
            "7",
            &[
                (json!({"cell_id":"7"}), exec_blocks("terminated", &["{"])),
                (json!({"cell_id":"7"}), exec_blocks("completed", &["{}"])),
            ],
        );
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(
            matches!(&rows[1], AgentItemKind::ToolResult {output,truncated:true,..}
            if output.ends_with('{')),
            "{rows:?}"
        );
    }

    #[test]
    fn codex_wrapper_failed_wait_counts_diagnostic_once() {
        use serde_json::json;
        let mut stream = AgentStream::new();
        let mut added = Vec::new();
        for payload in [
            json!({"type":"custom_tool_call","name":"exec","call_id":"a","input":EXEC_COMMAND}),
            json!({"type":"custom_tool_call_output","call_id":"a","output":exec_blocks("running with cell ID 7",&[])}),
            json!({"type":"function_call","name":"wait","call_id":"w","arguments":{"cell_id":"7"}}),
            json!({"type":"function_call_output","call_id":"w","success":false,"output":exec_blocks("failed",&["Script error:\ndenied"])}),
        ] {
            stream.parse_codex(
                &json!({"type":"response_item","payload":payload}),
                None,
                (Path::new("rollout"), 0),
                &mut added,
            );
        }
        let errors: Vec<_> = added
            .iter()
            .filter_map(|row| match &row.item.kind {
                AgentItemKind::ToolResult {
                    call_id,
                    is_error: true,
                    ..
                } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(errors, ["a"]);
    }

    #[test]
    fn codex_wrapper_terminated_buffer_only() {
        use serde_json::json;
        let script = format!("{EXEC_PATCH};{EXEC_COMMAND};{EXEC_PATCH}");
        for chunks in [vec![], vec!["{}", r#"{"exit_code":2,"output":"bad"}"#]] {
            let rows = exec_wait_rows(
                &script,
                "7",
                &[
                    (
                        json!({"cell_id":"7","terminate":true}),
                        exec_blocks("terminated", &chunks),
                    ),
                    (json!({"cell_id":"7"}), exec_blocks("completed", &["{}"])),
                ],
            );
            assert_eq!(rows.len(), 4 + 2 * chunks.len(), "{rows:?}");
            if !chunks.is_empty() {
                assert!(matches!(
                    &rows[2],
                    AgentItemKind::ToolCall { is_diff: true, .. }
                ));
                assert!(
                    matches!(&rows[5],AgentItemKind::ToolResult{is_error:true,output,..} if output=="bad")
                );
            }
        }
    }

    #[test]
    fn codex_wrapper_wait_keeps_generation() {
        use serde_json::json;
        let rows = exec_wait_rows(
            EXEC_COMMAND,
            "g2:7",
            &[
                (
                    json!({"cell_id":"7"}),
                    exec_blocks("completed", &[r#"{"exit_code":0}"#]),
                ),
                (
                    json!({"cell_id":"g3:7"}),
                    exec_blocks("completed", &[r#"{"exit_code":0}"#]),
                ),
                (
                    json!({"cell_id":"g2:7"}),
                    exec_blocks("completed", &[r#"{"exit_code":2,"output":"late"}"#]),
                ),
            ],
        );
        assert!(
            matches!(rows.last(), Some(AgentItemKind::ToolResult{call_id,is_error:true,output,..})
            if call_id=="outer" && output=="late"),
            "{rows:?}"
        );
    }

    #[test]
    fn codex_wrapper_wait_is_single_use_and_bound_to_cell() {
        use serde_json::json;
        let mut stream = AgentStream::new();
        let mut added = Vec::new();
        let mut feed = |payload: Value| {
            stream.parse_codex(
                &json!({"type":"response_item","payload":payload}),
                None,
                (Path::new("rollout"), 0),
                &mut added,
            );
        };
        let running = exec_blocks("running with cell ID 7", &[]);
        let patch = exec_blocks("completed", &["{}"]);
        feed(json!({"type":"custom_tool_call","name":"exec","call_id":"a","input":EXEC_PATCH}));
        feed(json!({"type":"custom_tool_call_output","call_id":"a","output":running}));
        for (id, ns, cell, output) in [
            ("wrong", "functions", "8", &patch),
            ("client", "client", "7", &patch),
            ("yield", "functions", "7", &running),
        ] {
            feed(
                json!({"type":"function_call","namespace":ns,"name":"wait","call_id":id,"arguments":{"cell_id":cell}}),
            );
            feed(json!({"type":"function_call_output","call_id":id,"output":output}));
        }
        feed(json!({"type":"function_call_output","call_id":"yield","output":patch}));
        feed(
            json!({"type":"function_call","name":"wait","call_id":"stop","arguments":{"cell_id":"7","terminate":true}}),
        );
        feed(
            json!({"type":"function_call_output","call_id":"stop","output":exec_blocks("terminated",&[])}),
        );
        feed(
            json!({"type":"function_call","name":"wait","call_id":"late","arguments":{"cell_id":"7"}}),
        );
        feed(json!({"type":"function_call_output","call_id":"late","output":patch}));
        assert!(
            !added
                .iter()
                .any(|r| matches!(r.item.kind, AgentItemKind::ToolCall { is_diff: true, .. })),
            "{added:?}"
        );
    }

    #[test]
    fn codex_wrapper_probe_blocks() {
        let failed = r#"{"chunk_id":"a","wall_time_seconds":0.00001,"exit_code":2,"original_token_count":1,"output":"bad"}"#;
        let ok = r#"{"chunk_id":"b","wall_time_seconds":0.00002,"exit_code":0,"original_token_count":1,"output":"ok"}"#;
        let rows = wrapped_exec(EXEC_COMMAND, exec_blocks("completed", &[failed]));
        assert!(
            matches!(&rows[1], AgentItemKind::ToolResult { is_error:true, output, .. } if output=="bad")
        );
        let rows = wrapped_exec(EXEC_PATCH, exec_blocks("completed", &["{}"]));
        assert!(
            matches!(&rows[0], AgentItemKind::ToolCall { is_diff:true, summary, .. } if summary=="sample")
        );
        let rows = wrapped_exec(
            &format!("text(await tools.exec_command({{cmd:'true'}})); {EXEC_COMMAND}"),
            exec_blocks("completed", &[ok, failed]),
        );
        assert!(
            matches!(&rows[1], AgentItemKind::ToolResult { is_error:false, output, .. } if output=="ok")
        );
        assert!(
            matches!(&rows[3], AgentItemKind::ToolResult { is_error:true, output, .. } if output=="bad")
        );
    }

    #[test]
    fn codex_wrapper_unsplit_patch_keeps_alignment() {
        let files = (0..33)
            .map(|i| format!("*** Delete File: f{i}\n"))
            .collect::<String>();
        let script = format!(
            "text(await tools.apply_patch(`*** Begin Patch\n{files}*** End Patch`));{EXEC_COMMAND}"
        );
        let rows = wrapped_exec(
            &script,
            exec_blocks("completed", &["{}", r#"{"exit_code":2}"#]),
        );
        assert!(matches!(
            &rows[0],
            AgentItemKind::ToolCall { is_diff: false, .. }
        ));
        assert!(
            matches!(rows.last(), Some(AgentItemKind::ToolResult { name:Some(name), is_error:true,.. }) if name=="exec_command"),
            "{rows:?}"
        );
    }

    #[test]
    fn codex_wrapper_literal_options() {
        let script = r#"text(await tools.exec_command({prefix_rule:["git","show"], additional_permissions:{file_system:{read:['a,b', "c}"],write:[]},network:{enabled:false}},cmd:"git show"}))"#;
        let rows = wrapped_exec(script, exec_blocks("completed", &[r#"{"exit_code":2}"#]));
        assert!(
            matches!(&rows[1], AgentItemKind::ToolResult { is_error: true, .. }),
            "{rows:?}"
        );
        for invalid in [
            "...args",
            "get()",
            "`x${v}`",
            "[[[[[[[[[1]]]]]]]]]",
            "{...obj}",
        ] {
            assert!(
                ExecInput(&script.replace("false", invalid))
                    .calls()
                    .is_none()
            );
        }
        assert!(
            ExecInput(&script.replace("cmd:", "cmd:'other',cmd:"))
                .calls()
                .is_none()
        );
    }

    #[test]
    fn codex_wrapper_marker_whitespace() {
        let script = EXEC_PATCH
            .replace("Begin Patch", "Begin Patch  ")
            .replace("*** End", "  *** End")
            .replace("+demo", "+  demo  ");
        let rows = wrapped_exec(&script, exec_blocks("completed", &["{}"]));
        assert!(
            matches!(&rows[0],AgentItemKind::ToolCall{is_diff:true,detail:Some(s),..} if s=="*** Begin Patch\n*** Add File: sample\n+  demo  \n*** End Patch"),
            "{rows:?}"
        );
    }

    #[test]
    fn codex_wrapper_large_stdout() {
        let rows = wrapped_exec(
            EXEC_COMMAND,
            serde_json::json!({"exit_code":2,"output":"x".repeat(512*1024+1)}),
        );
        assert!(
            matches!(&rows[1],AgentItemKind::ToolResult{is_error:true,truncated:true,output,..} if output.len()==MAX_RESULT_BYTES)
        );
    }

    #[test]
    fn codex_wrapper_overhead() {
        for overhead in ["-0.1", "+0.1", "0.0", "NaN", "bad"] {
            let raw = format!(
                "Script completed\nWall time 0.1 seconds (code-mode 0.2 seconds; overhead {overhead} seconds)\nOutput:\n{{\"exit_code\":2}}"
            );
            let rows = wrapped_exec(EXEC_COMMAND, Value::String(raw));
            assert!(
                matches!(&rows[1],AgentItemKind::ToolResult{is_error,..} if *is_error == overhead.parse::<f64>().is_ok_and(f64::is_finite)),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn codex_wrapper_failed_prefix() {
        let script = format!("{EXEC_PATCH};{EXEC_COMMAND}");
        let rows = wrapped_exec(
            &script,
            exec_blocks("failed", &["{}", "Script error: denied"]),
        );
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(matches!(
            &rows[0],
            AgentItemKind::ToolCall { is_diff: true, .. }
        ));
        assert!(matches!(
            &rows[1],
            AgentItemKind::ToolResult {
                is_error: false,
                ..
            }
        ));
        assert!(
            matches!(&rows[3],AgentItemKind::ToolResult{is_error:true,output,..} if output=="Script error: denied")
        );
        for blocks in [
            vec!["example", "{}", "Script error: denied"],
            vec!["{}", "example", "Script error: denied"],
        ] {
            let rows = wrapped_exec(&script, exec_blocks("failed", &blocks));
            assert!(
                !rows
                    .iter()
                    .any(|r| matches!(r, AgentItemKind::ToolCall { is_diff: true, .. }))
            );
        }
    }

    #[test]
    fn codex_wrapper_files() {
        let rows = wrapped_exec(
            r#"text(await tools.apply_patch(`*** Begin Patch
*** Add File: one.rs
+hello
*** Update File: two.rs
@@
-old
+new
*** End Patch`))"#,
            serde_json::json!([{"type":"input_text","text":"Script completed\nWall time 0.1 seconds\nOutput:\n"},{"type":"input_text","text":"{}"}]),
        );
        let paths: Vec<_> = rows
            .iter()
            .filter_map(|r| match r {
                AgentItemKind::ToolCall {
                    name,
                    summary,
                    is_diff: true,
                    detail: Some(diff),
                    ..
                } if name == "apply_patch" => Some((summary.as_str(), diff.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            paths,
            [
                (
                    "one.rs",
                    "*** Begin Patch\n*** Add File: one.rs\n+hello\n*** End Patch"
                ),
                (
                    "two.rs",
                    "*** Begin Patch\n*** Update File: two.rs\n@@\n-old\n+new\n*** End Patch"
                ),
            ]
        );
        assert_eq!(rows.len(), 4);
        for pair in rows.as_chunks::<2>().0 {
            assert!(
                matches!(&pair[1],AgentItemKind::ToolResult{call_id,is_error:false,..} if matches!(&pair[0], AgentItemKind::ToolCall{call_id:id,..} if id==call_id))
            );
        }
    }

    #[test]
    fn codex_wrapper_multi() {
        let rows = wrapped_exec(
            r#"text(await tools.exec_command({cmd:"true"})); text(await tools.exec_command({cmd:"false"}))"#,
            serde_json::json!(
                "{\"exit_code\":0,\"output\":\"\"}\n{\"exit_code\":2,\"output\":\"bad\"}"
            ),
        );
        assert_eq!(rows.len(), 4);
        assert!(matches!(
            &rows[1],
            AgentItemKind::ToolResult {
                is_error: false,
                ..
            }
        ));
        assert!(matches!(
            &rows[3],
            AgentItemKind::ToolResult { is_error: true, .. }
        ));
    }

    #[test]
    fn codex_wrapper_command() {
        let rows = wrapped_exec(
            r#"text(await tools.exec_command({workdir: ".", cmd:'echo \'ok\'\nfalse'}))"#,
            serde_json::json!(r#"{"exit_code":2,"output":"failed"}"#),
        );
        assert!(
            matches!(&rows[0], AgentItemKind::ToolCall { name, summary, detail:Some(detail), .. } if name == "exec_command" && summary == "echo 'ok'" && detail == "echo 'ok'\nfalse"),
            "{rows:?}"
        );
    }

    fn wrapped_exec(input: &str, output: Value) -> Vec<AgentItemKind> {
        let mut stream = AgentStream::new();
        let mut added = Vec::new();
        for payload in [
            serde_json::json!({"type":"custom_tool_call","call_id":"outer","name":"exec","input":input}),
            serde_json::json!({"type":"custom_tool_call_output","call_id":"outer","output":output}),
        ] {
            stream.parse_codex(
                &serde_json::json!({"type":"response_item","payload":payload}),
                None,
                (Path::new("rollout"), 0),
                &mut added,
            );
        }
        added.into_iter().map(|row| row.item.kind).collect()
    }

    #[test]
    fn codex_wrapper_poll_failure() {
        let rows = wrapped_exec(
            r#"text(await tools.write_stdin({session_id:42,chars:""}))"#,
            serde_json::json!([{"type":"input_text","text":r#"{"exit_code":2,"output":"failed"}"#}]),
        );
        assert!(
            matches!(&rows[1], AgentItemKind::ToolResult { call_id, is_error:true, .. } if call_id == "outer"),
            "{rows:?}"
        );
    }

    #[test]
    fn codex_exit_status_comes_only_from_the_execution_header() {
        assert!(codex_exec_failed(
            "Wall time: 1.0000 seconds\nProcess exited with code 1\nOutput:"
        ));
        for status in ["Process exited with code 0", "Process running with session ID 42"] {
            assert!(!codex_exec_failed(&format!(
                "Wall time: 1.0000 seconds\n{status}\nOutput:\nProcess exited with code 1"
            )));
        }
    }

    #[test]
    fn provider_turns_match_across_live_deltas_and_checkpoint_pages() {
        for (kind, user, progress_and_call, result, reply) in [
            (
                "claude",
                r#"{"type":"user","message":{"role":"user","content":"Run tests"}}"#,
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Checking"},{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"cargo test"}}]}}"#,
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"test failed","is_error":true}]}}"#,
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Tests failed."}]}}"#,
            ),
            (
                "pi",
                r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"Run tests"}]}}"#,
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Checking"},{"type":"toolCall","id":"call_1","name":"bash","arguments":{"command":"cargo test"}}]}}"#,
                r#"{"type":"message","message":{"role":"toolResult","toolCallId":"call_1","toolName":"bash","content":[{"type":"text","text":"test failed"}],"isError":true}}"#,
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Tests failed."}]}}"#,
            ),
            (
                "agy",
                r#"{"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>Run tests</USER_REQUEST>"}"#,
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"Checking","tool_calls":[{"name":"run_command","args":{"CommandLine":"cargo test"}}]}"#,
                r#"{"step_index":2,"type":"GENERIC","status":"DONE","content":"Command exited with code 101.\n\nCommand output:\ntest failed"}"#,
                r#"{"step_index":3,"type":"PLANNER_RESPONSE","content":"Tests failed."}"#,
            ),
            (
                "codex",
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Run tests"}]}}"#,
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Checking"}]}}
{"type":"response_item","payload":{"type":"function_call","call_id":"call_1","name":"exec_command","arguments":"{\"cmd\":\"cargo test\"}"}}"#,
                r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"call_1","output":"Chunk ID: abc123\nWall time: 0.1234 seconds\nProcess exited with code 101\nOriginal token count: 2\nOutput:\ntest failed"}}"#,
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Tests failed."}]}}"#,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("{kind}.jsonl"));
            let mut file = std::fs::File::create_new(&path).unwrap();
            let source = Some(TranscriptSource {
                agent_kind: kind.into(),
                session_id: Some("session".into()),
                path: path.clone(),
            });
            let mut stream = AgentStream::with_limits(1, 1);
            writeln!(file, "{user}").unwrap();
            let first = stream.sync_v2(1, source.clone(), None).unwrap();
            assert!(first.reset && first.supported);
            assert!(
                matches!(&first.items[0].kind, AgentItemKind::User { text } if text == "Run tests"),
                "{kind}"
            );

            write!(file, "{progress_and_call}\n{result}").unwrap();
            let progress = stream.sync_v2(1, source.clone(), None).unwrap();
            assert!(!progress.reset);
            assert_eq!(progress.items.len(), 2, "{kind}");
            assert!(
                matches!(&progress.items[0].kind, AgentItemKind::Assistant { text } if text == "Checking")
            );
            let AgentItemKind::ToolCall {
                call_id,
                name,
                summary,
                ..
            } = &progress.items[1].kind
            else {
                panic!("missing {kind} tool call");
            };
            assert_eq!(summary, "cargo test");

            writeln!(file, "\n{reply}").unwrap();
            let (legacy, live) = stream.sync_v1_v2(1, source.clone(), None).unwrap();
            assert!(!live.reset && !legacy.reset);
            assert_eq!(live.total_items, 5);
            assert_eq!(live.items.len(), 2);
            assert_eq!(legacy.items[0].kind, live.items[0].kind);
            assert!(
                matches!(
                    &live.items[0].kind,
                    AgentItemKind::ToolResult { call_id: id, name: Some(tool), output, is_error: true, .. }
                    if id == call_id && tool == name && output.ends_with("test failed")
                ),
                "{kind}: {:?}",
                live.items[0]
            );
            assert!(
                matches!(&live.items[1].kind, AgentItemKind::Assistant { text } if text == "Tests failed.")
            );
            assert!(stream.sync_v2(1, source, None).is_none());

            let previous = stream.page_v2(1, Some(live.items[1].seq), Some(1), None);
            assert!(previous.has_more);
            assert_eq!(previous.items, live.items[..1], "{kind}");
            let start = stream.page_v2(1, Some(previous.items[0].seq), Some(3), None);
            assert!(!start.has_more);
            assert_eq!(
                start.items,
                [first.items, progress.items].concat(),
                "{kind}"
            );
        }
    }

    #[test]
    fn codex_exit_status_requires_a_builtin_call_even_on_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let mut file = std::fs::File::create_new(&path).unwrap();
        let source = TranscriptSource {
            agent_kind: "codex".into(),
            session_id: Some("session".into()),
            path,
        };
        let mut stream = AgentStream::with_limits(1, 1);
        file.write_all(br#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Run tests"}]}}
"#).unwrap();
        assert!(stream.sync_v2(1, Some(source.clone()), None).unwrap().reset);
        file.write_all(br#"{"type":"response_item","payload":{"type":"function_call","namespace":"","name":"exec_command","call_id":"start","arguments":{"cmd":"cargo test"}}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"start","output":"Wall time: 0.1 seconds\nProcess running with session ID 42\nOutput:\n"}}
{"type":"response_item","payload":{"type":"function_call","namespace":"functions","name":"write_stdin","call_id":"poll","arguments":{"session_id":42,"chars":""}}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"poll","output":"Wall time: 1 second\nProcess exited with code 101\nOutput:\ntest failed"}}
{"type":"response_item","payload":{"type":"function_call","namespace":"client","name":"exec_command","call_id":"client"}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"client","output":"Wall time: 1 second\nProcess exited with code 101\nOutput:\nexample"}}
{"type":"response_item","payload":{"type":"custom_tool_call","name":"write_stdin","call_id":"custom"}}
{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"custom","output":"Wall time: 1 second\nProcess exited with code 101\nOutput:\nexample"}}
{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}}
"#).unwrap();
        let live = stream.sync_v2(1, Some(source), None).unwrap();
        assert_eq!(live.items.len(), 9);
        for (i, (id, tool, failed)) in [
            ("start", "exec_command", false),
            ("poll", "write_stdin", true),
            ("client", "exec_command", false),
            ("custom", "write_stdin", false),
        ]
        .into_iter()
        .enumerate()
        {
            let call = &live.items[2 * i];
            let result = &live.items[2 * i + 1];
            assert!(
                matches!(&call.kind, AgentItemKind::ToolCall { call_id, name, .. }
                if call_id == id && name == tool)
            );
            assert!(
                matches!(&result.kind, AgentItemKind::ToolResult { call_id, name: Some(name), is_error, .. }
                if call_id == id && name == tool && *is_error == failed),
                "{:?}",
                result.kind
            );
            let page = stream.page_v2(1, Some(result.seq + 1), Some(1), None);
            assert_eq!(page.items, std::slice::from_ref(result));
        }
    }

    #[test]
    fn provider_file_tools_keep_the_edited_path_and_diff() {
        use serde_json::json;

        for (name, input) in [
            (
                "Edit",
                json!({"file_path": "/repo/src/a.rs", "old_string": "before", "new_string": "after"}),
            ),
            (
                "edit",
                json!({"path": "src/a.rs", "oldText": "before", "newText": "after"}),
            ),
            (
                "edit_file",
                json!({"Path": "/repo/src/a.rs", "Target": "before", "Replacement": "after"}),
            ),
            (
                "replace_file_content",
                json!({"TargetFile": "/repo/src/a.rs", "TargetContent": "before", "ReplacementContent": "after"}),
            ),
            (
                "multi_replace_file_content",
                json!({"TargetFile": "/repo/src/a.rs", "ReplacementChunks": [{"TargetContent": "before", "ReplacementContent": "after"}]}),
            ),
            (
                "edit",
                json!({"path": "src/a.rs", "edits": [{"oldText": "before", "newText": "after"}]}),
            ),
            (
                "MultiEdit",
                json!({"file_path": "/repo/src/a.rs", "edits": [{"old_string": "before", "new_string": "after"}]}),
            ),
            (
                "apply_patch",
                json!(
                    "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-before\n+after\n*** End Patch"
                ),
            ),
        ] {
            let (path, detail, is_diff) = format_tool_call(name, &input, Some("/repo"));
            assert_eq!(path, "src/a.rs", "{name}");
            assert!(
                is_diff && detail.unwrap().contains("-before\n+after"),
                "{name}"
            );
        }
        let edits = json!({"path": "a.rs", "edits": [
            {"oldText": "a", "newText": ""}, {"oldText": "b", "newText": "c"}
        ]});
        let (_, detail, is_diff) = format_tool_call("edit", &edits, None);
        assert!(is_diff && detail.unwrap().ends_with("-b\n+c"));
        let write = json!({"TargetFile": "/repo/a.rs", "CodeContent": "hello"});
        assert_eq!(
            format_tool_call("write_to_file", &write, Some("/repo")),
            ("a.rs".into(), Some("hello".into()), false)
        );
        let read = json!({"AbsolutePath": "/repo/a.rs", "Description": "check"});
        assert_eq!(
            format_tool_call("view_file", &read, Some("/repo")).0,
            "a.rs"
        );
        let large = json!({"oldText": "🍏".repeat(MAX_DETAIL_BYTES), "newText": ""});
        let detail = format_edit_diff(&large).unwrap();
        assert!(detail.len() <= MAX_DETAIL_BYTES && detail.starts_with("-🍏"));
        assert!(format_edit_diff(&json!({"edits": []})).is_none());
        assert!(format_edit_diff(&json!({"edits": [{"newText": "partial"}]})).is_none());
    }

    #[test]
    fn codex_command_overrides_respect_flat_and_grouped_namespaces() {
        let flat = serde_json::json!([
            {"name": "exec_command", "namespace": null},
            {"name": "write_stdin", "namespace": "client"}
        ]);
        let overrides =
            CodexCommandOverrides::from_session(&serde_json::json!({"dynamic_tools": flat}));
        assert!(!overrides.is_builtin("exec_command"));
        assert!(overrides.is_builtin("write_stdin"));
        let grouped = serde_json::json!([
            {"type": "namespace", "name": "functions", "tools": [
                {"type": "function", "name": "exec_command"},
                {"type": "function", "name": "write_stdin"}
            ]}
        ]);
        let mut meta = serde_json::json!({"dynamic_tools": grouped});
        for (version, reserved) in [
            ("0.149.0", false),
            ("0.150.0", true),
            ("0.180.0", true),
            ("0.151.0-alpha.1", true),
            ("0.180.0-alpha.1", true),
            ("0.181.0-alpha.1", true),
            ("0.181.0-alpha.33", true),
            ("0.181.0-alpha.34", false),
            ("0.181.0", false),
            ("0.180.0-alpha.bad", false),
            ("0.180.0-preview.1", false),
            ("0.150.0-alpha.1", true),
            ("0.150.0-alpha.12.1", true),
            ("0.150.0-alpha.0", false),
            ("0.181.0-alpha.033", false),
            ("unknown", false),
            ("1.0.0", false),
        ] {
            meta["cli_version"] = version.into();
            let overrides = CodexCommandOverrides::from_session(&meta);
            assert_eq!(overrides.is_builtin("exec_command"), reserved, "{version}");
            assert!(!overrides.is_builtin("write_stdin"));
        }
    }

    fn check_codex_rollout(records: &str, expected: &[(&str, &str, bool)]) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let mut file = std::fs::File::create_new(&path).unwrap();
        let source = TranscriptSource {
            agent_kind: "codex".into(),
            session_id: Some("client".into()),
            path,
        };
        let mut stream = AgentStream::with_limits(1, 1);
        let mut live = Vec::new();
        for line in records.lines() {
            writeln!(file, "{line}").unwrap();
            if let Some(delta) = stream.sync_v2(1, Some(source.clone()), None) {
                live.extend(delta.items);
            }
        }
        assert_eq!(live.len(), expected.len() * 2 + 1);
        for (result, &(id, tool, failed)) in live.iter().skip(1).step_by(2).zip(expected) {
            assert!(
                matches!(&result.kind, AgentItemKind::ToolResult { call_id, name: Some(name), is_error, .. }
                    if call_id == id && name == tool && *is_error == failed),
                "{:?}",
                result.kind
            );
            let page = stream.page_v2(1, Some(result.seq + 1), Some(1), None);
            assert_eq!(page.items, std::slice::from_ref(result));
        }
    }

    #[test]
    fn codex_tagged_client_command_before_name_reservation() {
        check_codex_rollout(
            r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"session_meta","payload":{"session_id":"01970000-0000-7000-8000-000000000001","id":"01970000-0000-7000-8000-000000000001","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp","originator":"codex_cli_rs","cli_version":"0.145.0","source":"cli","history_mode":"legacy","dynamic_tools":[{"type":"function","name":"exec_command","description":"Example","inputSchema":{}}]}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"false\"}","call_id":"client"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"client","output":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}}"#,
            &[("client", "exec_command", false)],
        );
    }

    #[test]
    fn codex_paginated_poll_uses_the_launch_completion_id() {
        check_codex_rollout(
            r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"session_meta","payload":{"session_id":"01970000-0000-7000-8000-000000000001","id":"01970000-0000-7000-8000-000000000001","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp","originator":"codex_cli_rs","cli_version":"0.180.0","source":"cli","history_mode":"paginated","dynamic_tools":[{"type":"function","name":"exec_command","description":"Example","inputSchema":{},"outputSchema":null}]}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"false\"}","call_id":"shadowed"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"01970000-0000-7000-8000-000000000001","turn_id":"turn","completed_at_ms":1767225600000,"item":{"type":"CommandExecution","id":"shadowed","command":["sh","-c","false"],"cwd":"/tmp","parsed_cmd":[],"source":"unified_exec_startup","status":"failed","exit_code":1}}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"shadowed","output":"[truncated]"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"sleep 2; exit 1\",\"yield_time_ms\":100}","call_id":"launch"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"launch","output":"Chunk ID: abc123\nWall time: 0.1000 seconds\nProcess running with session ID 42\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"dynamic_tools_updated","payload":{"thread_id":"01970000-0000-7000-8000-000000000001","tools":[{"type":"function","name":"write_stdin","description":"Example","inputSchema":{},"outputSchema":null}]}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"write_stdin","arguments":"{\"session_id\":42,\"chars\":\"\"}","call_id":"poll"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"01970000-0000-7000-8000-000000000001","turn_id":"turn","completed_at_ms":1767225600000,"item":{"type":"CommandExecution","id":"launch","command":["sh","-c","sleep 2; exit 1"],"cwd":"/tmp","parsed_cmd":[],"source":"unified_exec_startup","status":"failed","exit_code":1,"process_id":"42"}}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"poll","output":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}}"#,
            &[
                ("shadowed", "exec_command", true),
                ("launch", "exec_command", false),
                ("poll", "write_stdin", true),
            ],
        );
    }

    #[test]
    fn codex_paginated_dynamic_poll_ignores_exit_header() {
        check_codex_rollout(
            r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"session_meta","payload":{"session_id":"01970000-0000-7000-8000-000000000001","id":"01970000-0000-7000-8000-000000000001","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp","originator":"codex_cli_rs","cli_version":"0.180.0","source":"cli","history_mode":"paginated","dynamic_tools":[{"type":"function","name":"write_stdin","description":"Example","inputSchema":{},"outputSchema":null}]}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"write_stdin","arguments":"{\"session_id\":42,\"chars\":\"\"}","call_id":"client"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"01970000-0000-7000-8000-000000000001","turn_id":"turn","completed_at_ms":1767225600000,"item":{"type":"DynamicToolCall","id":"client","tool":"write_stdin","arguments":{"session_id":42,"chars":""},"status":"completed","success":true,"content_items":[{"type":"inputText","text":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}]}}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"client","output":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}}"#,
            &[("client", "write_stdin", false)],
        );
    }

    #[test]
    fn codex_legacy_clear_can_race_turn_start_or_sampling() {
        let start = r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}"#;
        let clear = r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"dynamic_tools_updated","payload":{"thread_id":"01970000-0000-7000-8000-000000000001","tools":[]}}"#;
        let rollout = r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"session_meta","payload":{"session_id":"01970000-0000-7000-8000-000000000001","id":"01970000-0000-7000-8000-000000000001","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp","originator":"codex_cli_rs","cli_version":"0.180.0","source":"cli","history_mode":"legacy","dynamic_tools":[{"type":"function","name":"write_stdin","description":"Example","inputSchema":{},"outputSchema":null}]}}
{events}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"write_stdin","arguments":"{\"session_id\":42,\"chars\":\"\"}","call_id":"client"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"client","output":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"next"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"write_stdin","arguments":"{\"session_id\":42,\"chars\":\"\"}","call_id":"poll"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"poll","output":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}}"#;
        for events in [format!("{start}\n{clear}"), format!("{clear}\n{start}")] {
            check_codex_rollout(
                &rollout.replace("{events}", &events),
                &[
                    ("client", "write_stdin", false),
                    ("poll", "write_stdin", false),
                ],
            );
        }
    }

    #[test]
    fn codex_reserved_command_keeps_legacy_exit_status() {
        let rollout = r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"session_meta","payload":{"session_id":"01970000-0000-7000-8000-000000000001","id":"01970000-0000-7000-8000-000000000001","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp","originator":"codex_cli_rs","cli_version":"0.180.0","source":"cli","history_mode":"legacy","dynamic_tools":[{"type":"function","name":"exec_command","description":"Example","inputSchema":{},"outputSchema":null}]}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"false\"}","call_id":"reserved"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"reserved","output":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"false\"}","call_id":"blocks"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"blocks","output":[{"type":"input_text","text":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}]}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}}"#;
        for version in ["0.180.0", "0.181.0-alpha.33"] {
            check_codex_rollout(
                &rollout.replace("0.180.0", version),
                &[
                    ("reserved", "exec_command", true),
                    ("blocks", "exec_command", false),
                ],
            );
        }
    }

    #[test]
    fn codex_legacy_catalog_changes_preserve_in_flight_and_ambiguous_calls() {
        check_codex_rollout(
            r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"session_meta","payload":{"session_id":"01970000-0000-7000-8000-000000000001","id":"01970000-0000-7000-8000-000000000001","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp","originator":"codex_cli_rs","cli_version":"0.180.0","source":"cli","history_mode":"legacy","dynamic_tools":[]}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"write_stdin","arguments":"{\"session_id\":42,\"chars\":\"\"}","call_id":"before"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"dynamic_tools_updated","payload":{"thread_id":"01970000-0000-7000-8000-000000000001","tools":[{"type":"function","name":"write_stdin","description":"Example","inputSchema":{},"outputSchema":null}]}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"before","output":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"write_stdin","arguments":"{\"session_id\":42,\"chars\":\"\"}","call_id":"late"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"late","output":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"write_stdin","arguments":"{\"session_id\":42,\"chars\":\"\"}","call_id":"pending"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"dynamic_tools_updated","payload":{"thread_id":"01970000-0000-7000-8000-000000000001","tools":[{"type":"namespace","name":"client","description":"Client","tools":[{"type":"function","name":"write_stdin","description":"Example","inputSchema":{},"outputSchema":null}]}]}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"pending","output":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"replaced"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"write_stdin","arguments":"{\"session_id\":42,\"chars\":\"\"}","call_id":"replaced"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"replaced","output":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"dynamic_tools_updated","payload":{"thread_id":"01970000-0000-7000-8000-000000000001","tools":[{"type":"function","name":"write_stdin","description":"Example","inputSchema":{},"outputSchema":null}]}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"dynamic_tools_updated","payload":{"thread_id":"01970000-0000-7000-8000-000000000001","tools":[]}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"replaced"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"cleared"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call","name":"write_stdin","arguments":"{\"session_id\":42,\"chars\":\"\"}","call_id":"cleared"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"cleared","output":"Chunk ID: abc123\nWall time: 0.0100 seconds\nProcess exited with code 1\nOriginal token count: 0\nOutput:\n"}}
{"timestamp":"2026-01-01T00:00:00.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}}"#,
            &[
                ("before", "write_stdin", true),
                ("late", "write_stdin", false),
                ("pending", "write_stdin", false),
                ("replaced", "write_stdin", false),
                ("cleared", "write_stdin", false),
            ],
        );
    }

    #[test]
    fn parses_pi_codex_and_agy_transcripts() {
        let dir = std::env::temp_dir().join(format!("thurm-stream-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Pi
        let pi_path = dir.join("pi.jsonl");
        append(
            &pi_path,
            concat!(
                r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"Run tests"}],"timestamp":1700000000123}}"#, "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"cargo test"}}]}}"#, "\n",
                r#"{"type":"message","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{"type":"text","text":"ok"}],"isError":false}}"#, "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Tests passed."}]}}"#, "\n",
            ),
        );
        let mut s = AgentStream::new();
        let d = s
            .sync(
                1,
                Some(TranscriptSource {
                    agent_kind: "pi".into(),
                    session_id: Some("p1".into()),
                    path: pi_path,
                }),
                None,
            )
            .unwrap();
        assert_eq!(d.items.len(), 4);
        assert!(matches!(&d.items[1].kind, AgentItemKind::ToolCall { name, summary, .. } if name == "bash" && summary == "cargo test"));
        assert!(matches!(&d.items[3].kind, AgentItemKind::Assistant { text } if text == "Tests passed."));

        // Codex
        let codex_path = dir.join("codex.jsonl");
        append(
            &codex_path,
            concat!(
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>skip</environment_context>"}]}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Refactor parser"}]}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"custom_tool_call","call_id":"k1","name":"apply_patch","input":"*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-a\n+b\n*** End Patch"}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"k1","output":"Success"}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done refactoring."}]}}"#, "\n",
            ),
        );
        let d = s
            .sync(
                1,
                Some(TranscriptSource {
                    agent_kind: "codex".into(),
                    session_id: Some("x1".into()),
                    path: codex_path,
                }),
                None,
            )
            .unwrap();
        assert!(d.reset);
        assert_eq!(d.items.len(), 4);
        assert!(matches!(&d.items[0].kind, AgentItemKind::User { text } if text == "Refactor parser"));
        assert!(matches!(&d.items[1].kind, AgentItemKind::ToolCall { name, summary, is_diff: true, .. } if name == "apply_patch" && summary == "src/lib.rs"));
        assert!(matches!(&d.items[3].kind, AgentItemKind::Assistant { text } if text == "Done refactoring."));

        // Antigravity
        let agy_path = dir.join("transcript.jsonl");
        append(
            &agy_path,
            concat!(
                r#"{"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>\nCheck diff\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-11-28T21:09:41+01:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>Model changed</USER_SETTINGS_CHANGE>"}"#, "\n",
                r#"{"step_index":1,"type":"USER_INPUT","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n<SYSTEM_MESSAGE>background task finished</SYSTEM_MESSAGE>"}"#, "\n",
                r#"{"step_index":2,"type":"PLANNER_RESPONSE","thinking":"Inspecting repo","content":"Looking now","tool_calls":[{"name":"run_command","args":{"CommandLine":"git status"}},{"name":"run_command","args":{"CommandLine":"cargo test"}}]}"#, "\n",
                r#"{"step_index":3,"type":"GENERIC","status":"DONE","content":"Created At: 2026-11-28T21:12:04+01:00\nCompleted At: 2026-11-28T21:12:06+01:00\nCommand exited with code 0.\n\nCommand output:\nOn branch main"}"#, "\n",
                r#"{"step_index":4,"type":"GENERIC","status":"DONE","content":"Created At: 2026-11-28T21:12:06+01:00\nCompleted At: 2026-11-28T21:12:08+01:00\nCommand exited with code 101.\n\nCommand output:\ntest failed"}"#, "\n",
                r#"{"step_index":5,"type":"GENERIC","status":"ERROR","error":"orphan step error"}"#, "\n",
            ),
        );
        let d = s
            .sync(
                1,
                Some(TranscriptSource {
                    agent_kind: "agy".into(),
                    session_id: Some("a1".into()),
                    path: agy_path,
                }),
                None,
            )
            .unwrap();
        assert_eq!(d.items.len(), 8);
        assert!(matches!(&d.items[0].kind, AgentItemKind::User { text } if text == "Check diff"));
        assert!(matches!(&d.items[1].kind, AgentItemKind::Thinking { text } if text == "Inspecting repo"));
        assert!(matches!(&d.items[2].kind, AgentItemKind::Assistant { text } if text == "Looking now"));
        assert!(matches!(&d.items[3].kind, AgentItemKind::ToolCall { call_id, name, summary, .. } if call_id == "agy-2-0" && name == "run_command" && summary == "git status"));
        assert!(matches!(&d.items[4].kind, AgentItemKind::ToolCall { call_id, name, summary, .. } if call_id == "agy-2-1" && name == "run_command" && summary == "cargo test"));
        assert!(matches!(
            &d.items[5].kind,
            AgentItemKind::ToolResult { call_id, name: Some(n), output, is_error: false, .. }
            if call_id == "agy-2-0" && n == "run_command" && output.starts_with("Command exited with code 0.")
        ));
        assert!(matches!(
            &d.items[6].kind,
            AgentItemKind::ToolResult { call_id, name: Some(n), output, is_error: true, .. }
            if call_id == "agy-2-1" && n == "run_command" && output.starts_with("Command exited with code 101.")
        ));
        assert!(matches!(
            &d.items[7].kind,
            AgentItemKind::Notice { text, is_error: true } if text == "orphan step error"
        ));

        // Claude synthetic XML wrappers stripped from user messages.
        assert_eq!(
            clean_user_prompt("<system-reminder>internal</system-reminder>\nFix bug"),
            Some("Fix bug".into())
        );
        assert_eq!(
            clean_user_prompt("please strip <system-reminder> tags"),
            Some("please strip <system-reminder> tags".into())
        );
        assert_eq!(
            clean_user_prompt("<task-notification><summary>done</summary></task-notification>"),
            None
        );
        assert_eq!(
            clean_agy_user_input(
                "<USER_REQUEST>\nFix <USER_REQUEST>foo</USER_REQUEST> leak\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>"
            ),
            Some("Fix <USER_REQUEST>foo</USER_REQUEST> leak".into())
        );
        assert_eq!(
            clean_agy_user_input(
                "<USER_REQUEST>\n\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe user has uploaded 1 image(s):\n- /tmp/a.jpg\n</ADDITIONAL_METADATA>"
            ),
            Some("[Uploaded media]".into())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_fixture_covers_wrappers_sidechains_interrupts_tools_and_errors() {
        let path = std::env::temp_dir().join(format!(
            "thurm-fixture-claude-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        append(
            &path,
            concat!(
                // Synthetic-only user line must be dropped completely.
                r#"{"type":"user","isSidechain":false,"timestamp":"2026-11-28T19:00:00Z","cwd":"/work","message":{"role":"user","content":"<local-command-caveat>Caveat: ignore</local-command-caveat>"}}"#, "\n",
                // User content block array with synthetic reminder + real request.
                r#"{"type":"user","isSidechain":false,"timestamp":"2026-11-28T19:00:01Z","cwd":"/work","message":{"role":"user","content":[{"type":"text","text":"<system-reminder>hook note</system-reminder>\nRefactor `git.rs` please"}]}}"#, "\n",
                // Sidechain entries are ignored.
                r#"{"type":"assistant","isSidechain":true,"message":{"role":"assistant","content":[{"type":"text","text":"subagent noise"}]}}"#, "\n",
                // Assistant thinking + Bash + Grep tool calls.
                r#"{"type":"assistant","isSidechain":false,"timestamp":"2026-11-28T19:00:02Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Inspecting git helper"},{"type":"tool_use","id":"call_bash","name":"Bash","input":{"command":"cargo test -p thurm-daemon"}},{"type":"tool_use","id":"call_grep","name":"Grep","input":{"pattern":"run_git","path":"/work/src"}}]}}"#, "\n",
                // Tool results (one error, one ok).
                r#"{"type":"user","isSidechain":false,"timestamp":"2026-11-28T19:00:03Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_bash","content":"test failed","is_error":true},{"type":"tool_result","tool_use_id":"call_grep","content":[{"type":"text","text":"src/git.rs:480"}],"is_error":false}]}}"#, "\n",
                // Interrupted turn notice.
                r#"{"type":"user","isSidechain":false,"timestamp":"2026-11-28T19:00:04Z","interruptedMessageId":"msg_1","message":{"role":"user","content":"[Request interrupted by user]"}}"#, "\n",
            ),
        );

        let mut stream = AgentStream::new();
        let d = stream
            .sync(
                1,
                Some(TranscriptSource {
                    agent_kind: "claude".into(),
                    session_id: Some("c-fix".into()),
                    path: path.clone(),
                }),
                Some("/work"),
            )
            .expect("delta");
        assert_eq!(d.items.len(), 7);
        assert!(matches!(&d.items[0].kind, AgentItemKind::User { text } if text == "Refactor `git.rs` please"));
        assert!(matches!(&d.items[1].kind, AgentItemKind::Thinking { text } if text == "Inspecting git helper"));
        assert!(matches!(&d.items[2].kind, AgentItemKind::ToolCall { call_id, name, summary, .. } if call_id == "call_bash" && name == "Bash" && summary == "cargo test -p thurm-daemon"));
        assert!(matches!(&d.items[3].kind, AgentItemKind::ToolCall { call_id, name, summary, .. } if call_id == "call_grep" && name == "Grep" && summary == "run_git in src"));
        assert!(matches!(&d.items[4].kind, AgentItemKind::ToolResult { call_id, name: Some(n), output, is_error: true, .. } if call_id == "call_bash" && n == "Bash" && output == "test failed"));
        assert!(matches!(&d.items[5].kind, AgentItemKind::ToolResult { call_id, name: Some(n), output, is_error: false, .. } if call_id == "call_grep" && n == "Grep" && output == "src/git.rs:480"));
        assert!(matches!(&d.items[6].kind, AgentItemKind::Notice { text, is_error: false } if text == "Interrupted by user"));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn codex_fixture_covers_context_filtering_duplicate_assistant_and_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-fixture-codex-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Case 1: response_item assistant suppresses duplicate event_msg.agent_message.
        let p1 = dir.join("dedup.jsonl");
        append(
            &p1,
            concat!(
                r##"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions\nfollow rules"}]}}"##, "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<permissions instructions>sandbox</permissions instructions>"}]}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<collaboration_mode>default</collaboration_mode>"}]}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Ship the fix"}]}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"reasoning","summary":[{"text":"Checking tests"}]}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"function_call","call_id":"fc_1","name":"exec_command","arguments":"{\"cmd\":\"cargo clippy\"}"}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"fc_1","output":"Finished"}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"All green."}]}}"#, "\n",
                // Duplicate event_msg must be suppressed once response_item assistant was seen.
                r#"{"type":"event_msg","payload":{"type":"agent_message","message":"All green."}}"#, "\n",
                r#"{"type":"event_msg","payload":{"type":"task_complete","error":{"message":"rate limited"}}}"#, "\n",
            ),
        );
        let mut s = AgentStream::new();
        let d1 = s
            .sync(
                1,
                Some(TranscriptSource {
                    agent_kind: "codex".into(),
                    session_id: Some("x-dedup".into()),
                    path: p1,
                }),
                None,
            )
            .expect("delta");
        assert_eq!(d1.items.len(), 6);
        assert!(matches!(&d1.items[0].kind, AgentItemKind::User { text } if text == "Ship the fix"));
        assert!(matches!(&d1.items[1].kind, AgentItemKind::Thinking { text } if text == "Checking tests"));
        assert!(matches!(&d1.items[2].kind, AgentItemKind::ToolCall { call_id, name, summary, .. } if call_id == "fc_1" && name == "exec_command" && summary == "cargo clippy"));
        assert!(matches!(&d1.items[3].kind, AgentItemKind::ToolResult { call_id, name: Some(n), output, .. } if call_id == "fc_1" && n == "exec_command" && output == "Finished"));
        assert!(matches!(&d1.items[4].kind, AgentItemKind::Assistant { text } if text == "All green."));
        assert!(matches!(&d1.items[5].kind, AgentItemKind::Notice { text, is_error: true } if text == "rate limited"));

        // Case 2: rollout with only event_msg.agent_message still surfaces assistant reply.
        let p2 = dir.join("fallback.jsonl");
        append(
            &p2,
            concat!(
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Status?"}]}}"#, "\n",
                r#"{"type":"event_msg","payload":{"type":"agent_message","message":"Ready to merge."}}"#, "\n",
            ),
        );
        let d2 = s
            .sync(
                1,
                Some(TranscriptSource {
                    agent_kind: "codex".into(),
                    session_id: Some("x-fallback".into()),
                    path: p2,
                }),
                None,
            )
            .expect("delta");
        assert!(d2.reset);
        assert_eq!(d2.items.len(), 2);
        assert!(matches!(&d2.items[1].kind, AgentItemKind::Assistant { text } if text == "Ready to merge."));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_and_agy_fixtures_cover_errors_background_tasks_and_stale_call_clearing() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-fixture-pi-agy-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Pi fixture with thinking, error tool result, and assistant errorMessage.
        let pi_path = dir.join("pi.jsonl");
        append(
            &pi_path,
            concat!(
                r#"{"type":"message","message":{"role":"user","content":"Check build","timestamp":1700000000000}}"#, "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Running check"},{"type":"toolCall","id":"p1","name":"bash","arguments":{"command":"cargo check"}}],"errorMessage":"provider warning"}}"#, "\n",
                r#"{"type":"message","message":{"role":"toolResult","toolCallId":"p1","content":[{"type":"text","text":"compile error"}],"isError":true}}"#, "\n",
            ),
        );
        let mut s = AgentStream::new();
        let dp = s
            .sync(
                1,
                Some(TranscriptSource {
                    agent_kind: "pi".into(),
                    session_id: Some("pi-1".into()),
                    path: pi_path,
                }),
                None,
            )
            .expect("pi delta");
        assert_eq!(dp.items.len(), 5);
        assert!(matches!(&dp.items[0].kind, AgentItemKind::User { text } if text == "Check build"));
        assert!(matches!(&dp.items[1].kind, AgentItemKind::Thinking { text } if text == "Running check"));
        assert!(matches!(&dp.items[2].kind, AgentItemKind::ToolCall { call_id, name, .. } if call_id == "p1" && name == "bash"));
        assert!(matches!(&dp.items[3].kind, AgentItemKind::Notice { text, is_error: true } if text == "provider warning"));
        assert!(matches!(&dp.items[4].kind, AgentItemKind::ToolResult { call_id, name: Some(n), output, is_error: true, .. } if call_id == "p1" && n == "bash" && output == "compile error"));

        // Antigravity fixture: interrupted tool call followed by new USER_INPUT must not mis-pair,
        // and RUNNING backgrounded task / ERROR status both produce proper ToolResults.
        let agy_path = dir.join("agy.jsonl");
        append(
            &agy_path,
            concat!(
                r#"{"step_index":0,"type":"PLANNER_RESPONSE","tool_calls":[{"name":"run_command","args":{"CommandLine":"sleep 60"}}]}"#, "\n",
                // User interrupts before GENERIC was written, starts a fresh turn:
                r#"{"step_index":1,"type":"USER_INPUT","content":"<USER_REQUEST>\nRun fast check\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>"}"#, "\n",
                r#"{"step_index":2,"type":"PLANNER_RESPONSE","tool_calls":[{"name":"run_command","args":{"CommandLine":"just test"}},{"name":"edit_file","args":{"Path":"/repo/a.rs","Target":"old","Replacement":"new"}}]}"#, "\n",
                r#"{"step_index":3,"type":"GENERIC","status":"RUNNING","content":"Created At: 2026-11-28T21:00:00+01:00\nTool is running as a background task with task id: t-3"}"#, "\n",
                r#"{"step_index":4,"type":"GENERIC","status":"ERROR","error":"target not found","content":"Created At: 2026-11-28T21:00:01+01:00\nCompleted At: 2026-11-28T21:00:01+01:00\nEncountered error: target not found"}"#, "\n",
            ),
        );
        let da = s
            .sync(
                1,
                Some(TranscriptSource {
                    agent_kind: "agy".into(),
                    session_id: Some("agy-1".into()),
                    path: agy_path,
                }),
                Some("/repo"),
            )
            .expect("agy delta");
        assert_eq!(da.items.len(), 6);
        // Step 3 pairs with agy-2-0 (NOT stale agy-0-0).
        assert!(matches!(
            &da.items[4].kind,
            AgentItemKind::ToolResult { call_id, name: Some(n), output, is_error: false, .. }
            if call_id == "agy-2-0" && n == "run_command" && output.starts_with("Tool is running as a background task")
        ));
        // Step 4 pairs with agy-2-1 and marks is_error = true.
        assert!(matches!(
            &da.items[5].kind,
            AgentItemKind::ToolResult { call_id, name: Some(n), is_error: true, .. }
            if call_id == "agy-2-1" && n == "edit_file"
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paginates_beyond_max_stored_items_on_demand_with_checkpoints() {
        let path = std::env::temp_dir().join(format!(
            "thurm-stream-checkpoints-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let mut f = std::fs::File::create(&path).unwrap();
            for i in 1..=25u64 {
                writeln!(
                    f,
                    r#"{{"type":"user","isSidechain":false,"message":{{"role":"user","content":"msg-{i}"}}}}"#
                )
                .unwrap();
            }
        }

        // Keep only the latest 8 items in memory, with checkpoints every 5 items.
        let mut stream = AgentStream::with_limits(8, 5);
        let src = TranscriptSource {
            agent_kind: "claude".into(),
            session_id: Some("long".into()),
            path: path.clone(),
        };
        let _ = stream.sync(9, Some(src), None);
        assert_eq!(stream.items.len(), 8);
        assert_eq!(stream.items.front().unwrap().item.seq, 18);

        // Latest page from memory still knows more history exists on disk.
        let p_latest = stream.page(9, None, Some(5), None);
        assert_eq!(
            p_latest.items.iter().map(|i| i.seq).collect::<Vec<_>>(),
            vec![21, 22, 23, 24, 25]
        );
        assert!(p_latest.has_more);

        // Page crossing the in-memory boundary (needs seq 16..=20, where 16..=17 were evicted).
        let p_cross = stream.page(9, Some(21), Some(5), None);
        assert_eq!(
            p_cross.items.iter().map(|i| i.seq).collect::<Vec<_>>(),
            vec![16, 17, 18, 19, 20]
        );
        assert!(p_cross.has_more);
        assert!(matches!(&p_cross.items[0].kind, AgentItemKind::User { text } if text == "msg-16"));

        // Page deep in evicted history using checkpoints (seq 6..=10).
        let p_mid = stream.page(9, Some(11), Some(5), None);
        assert_eq!(
            p_mid.items.iter().map(|i| i.seq).collect::<Vec<_>>(),
            vec![6, 7, 8, 9, 10]
        );
        assert!(p_mid.has_more);
        assert!(matches!(&p_mid.items[0].kind, AgentItemKind::User { text } if text == "msg-6"));

        // Oldest page reaches seq 1 and sets has_more = false.
        let p_oldest = stream.page(9, Some(6), Some(10), None);
        assert_eq!(
            p_oldest.items.iter().map(|i| i.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        assert!(!p_oldest.has_more);
        assert!(matches!(&p_oldest.items[0].kind, AgentItemKind::User { text } if text == "msg-1"));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn non_ascii_rfc3339_timezone_returns_none_without_panicking() {
        assert_eq!(parse_rfc3339_ms("2026-11-28T21:00:00+é:00"), None);
        assert_eq!(parse_rfc3339_ms("2026-11-28T21:00:00+01:é"), None);
        assert_eq!(parse_rfc3339_ms("2026-11-28T21:00:00+99:00"), None);
        assert!(parse_rfc3339_ms("2026-11-28T21:00:00+01:00").is_some());
    }

    #[test]
    fn bounded_line_reader_skips_oversized_lines_without_buffering_them() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"{\"a\":1}\n");
        raw.extend(std::iter::repeat_n(b'x', 200));
        raw.push(b'\n');
        raw.extend_from_slice(b"{\"b\":2}\n");
        raw.extend_from_slice(b"partial-no-nl");

        let mut reader = BufReader::with_capacity(16, raw.as_slice());
        let mut buf = Vec::new();
        assert!(matches!(
            read_bounded_line(&mut reader, &mut buf, 32).unwrap(),
            BoundedLine::Complete(8)
        ));
        assert_eq!(buf, b"{\"a\":1}\n");
        assert!(matches!(
            read_bounded_line(&mut reader, &mut buf, 32).unwrap(),
            BoundedLine::Oversized(201)
        ));
        assert!(buf.capacity() < 128);
        assert!(matches!(
            read_bounded_line(&mut reader, &mut buf, 32).unwrap(),
            BoundedLine::Complete(8)
        ));
        assert_eq!(buf, b"{\"b\":2}\n");
        assert!(matches!(
            read_bounded_line(&mut reader, &mut buf, 32).unwrap(),
            BoundedLine::Incomplete
        ));

        // End-to-end poll + disk replay across an oversized (> MAX_LINE_BYTES) line.
        let path = std::env::temp_dir().join(format!(
            "thurm-stream-oversized-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let mut f = std::fs::File::create(&path).unwrap();
            writeln!(
                f,
                r#"{{"type":"user","isSidechain":false,"message":{{"role":"user","content":"before"}}}}"#
            )
            .unwrap();
            f.write_all(b"{\"type\":\"user\",\"blob\":\"").unwrap();
            let chunk = vec![b'z'; 64 * 1024];
            for _ in 0..66 {
                f.write_all(&chunk).unwrap();
            }
            f.write_all(b"\"}\n").unwrap();
            writeln!(
                f,
                r#"{{"type":"user","isSidechain":false,"message":{{"role":"user","content":"after"}}}}"#
            )
            .unwrap();
        }
        let mut stream = AgentStream::with_limits(1, 1).with_max_line_bytes(4 * 1024 * 1024);
        let src = TranscriptSource {
            agent_kind: "claude".into(),
            session_id: Some("big-line".into()),
            path: path.clone(),
        };
        let d = stream.sync(1, Some(src), None).expect("delta");
        assert_eq!(d.items.len(), 1);
        assert_eq!(d.items[0].seq, 2);
        assert!(matches!(&d.items[0].kind, AgentItemKind::User { text } if text == "after"));
        let older = stream.page(1, Some(2), Some(5), None);
        assert_eq!(older.items.len(), 1);
        assert_eq!(older.items[0].seq, 1);
        assert!(matches!(&older.items[0].kind, AgentItemKind::User { text } if text == "before"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn checkpoints_are_capped_and_still_paginate_early_and_middle_history() {
        let path =
            std::env::temp_dir().join(format!("thurm-stream-cp-cap-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let mut f = std::fs::File::create(&path).unwrap();
            for i in 1..=100u64 {
                writeln!(
                    f,
                    r#"{{"type":"user","isSidechain":false,"message":{{"role":"user","content":"m-{i}"}}}}"#
                )
                .unwrap();
            }
        }
        let mut stream = AgentStream::with_limits(5, 2).with_checkpoint_limit(6);
        let src = TranscriptSource {
            agent_kind: "claude".into(),
            session_id: Some("cp-cap".into()),
            path: path.clone(),
        };
        let _ = stream.sync(1, Some(src), None);
        assert!(
            stream.checkpoints.len() <= 6,
            "checkpoints: {}",
            stream.checkpoints.len()
        );

        let early = stream.page(1, Some(6), Some(5), None);
        assert_eq!(
            early.items.iter().map(|i| i.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        assert!(matches!(&early.items[0].kind, AgentItemKind::User { text } if text == "m-1"));

        let mid = stream.page(1, Some(51), Some(5), None);
        assert_eq!(
            mid.items.iter().map(|i| i.seq).collect::<Vec<_>>(),
            vec![46, 47, 48, 49, 50]
        );
        assert!(matches!(&mid.items[0].kind, AgentItemKind::User { text } if text == "m-46"));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn atomic_replacement_with_equal_or_larger_new_inode_resets_stream() {
        let base = std::env::temp_dir().join(format!("thurm-stream-ino-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join("session.jsonl");
        let tmp = base.join("session.jsonl.tmp");

        let line_a = "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"alpha\"}}\n";
        let line_b = "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"bravo\"}}\n";
        let line_c = "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"charlie-longer\"}}\n";
        assert_eq!(line_a.len(), line_b.len());

        std::fs::write(&path, line_a).unwrap();
        let src = TranscriptSource {
            agent_kind: "claude".into(),
            session_id: Some("ino".into()),
            path: path.clone(),
        };
        let mut stream = AgentStream::new();
        let first = stream.sync(1, Some(src.clone()), None).unwrap();
        assert!(first.reset);
        assert!(matches!(&first.items[0].kind, AgentItemKind::User { text } if text == "alpha"));

        // Replace atomically with a distinct inode of the exact same byte length.
        std::fs::write(&tmp, line_b).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let eq_delta = stream
            .sync(1, Some(src.clone()), None)
            .expect("equal-size replacement delta");
        assert!(eq_delta.reset);
        assert_eq!(eq_delta.items.len(), 1);
        assert_eq!(eq_delta.items[0].seq, 1);
        assert!(matches!(&eq_delta.items[0].kind, AgentItemKind::User { text } if text == "bravo"));

        // Replace atomically with a distinct inode of a larger byte length.
        std::fs::write(&tmp, format!("{line_b}{line_c}")).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let larger_delta = stream
            .sync(1, Some(src), None)
            .expect("larger replacement delta");
        assert!(larger_delta.reset);
        assert_eq!(larger_delta.items.len(), 2);
        assert_eq!(larger_delta.items[0].seq, 1);
        assert_eq!(larger_delta.items[1].seq, 2);
        assert!(
            matches!(&larger_delta.items[1].kind, AgentItemKind::User { text } if text == "charlie-longer")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn paging_from_disk_rejects_replaced_or_truncated_transcript() {
        let base =
            std::env::temp_dir().join(format!("thurm-stream-stale-page-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join("session.jsonl");
        let tmp = base.join("session.jsonl.tmp");

        let mut original = String::new();
        for i in 1..=20 {
            original.push_str(&format!(
                "{{\"type\":\"user\",\"isSidechain\":false,\"message\":{{\"role\":\"user\",\"content\":\"orig-{i}\"}}}}\n"
            ));
        }
        std::fs::write(&path, &original).unwrap();
        let src = TranscriptSource {
            agent_kind: "claude".into(),
            session_id: Some("stale-page".into()),
            path: path.clone(),
        };

        // Keep only the last 5 items in memory so paging older items hits disk.
        let mut stream = AgentStream::new();
        stream.max_stored_items = 5;
        stream.sync_v1_v2(1, Some(src), None);
        assert_eq!(stream.items.front().unwrap().item.seq, 16);

        // Sanity check: before replacement, paging older items succeeds from disk.
        let before = stream.page(1, Some(16), Some(5), None);
        assert_eq!(before.items.len(), 5);
        assert!(matches!(
            &before.items[0].kind,
            AgentItemKind::User { text } if text == "orig-11"
        ));

        // Atomically replace with a different inode of equal/larger size without syncing.
        let mut replacement = String::new();
        for i in 1..=25 {
            replacement.push_str(&format!(
                "{{\"type\":\"user\",\"isSidechain\":false,\"message\":{{\"role\":\"user\",\"content\":\"replaced-{i}\"}}}}\n"
            ));
        }
        std::fs::write(&tmp, &replacement).unwrap();
        std::fs::rename(&tmp, &path).unwrap();

        let p1 = stream.page(1, Some(16), Some(5), None);
        assert!(
            p1.items.is_empty(),
            "page must not return items from replaced inode: {:?}",
            p1.items
        );
        let p2 = stream.page_v2(1, Some(16), Some(5), None);
        assert!(
            p2.items.is_empty(),
            "page_v2 must not return items from replaced inode: {:?}",
            p2.items
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn find_codex_rollout_prefers_newest_files_beyond_budget() {
        let base = std::env::temp_dir().join(format!("thurm-codex-rollout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let day = base.join("2026/11/30");
        std::fs::create_dir_all(&day).unwrap();
        for i in 1..=20u32 {
            let name = format!("rollout-{i:04}-other.jsonl");
            std::fs::write(day.join(name), b"{}\n").unwrap();
        }
        let newest = day.join("rollout-0021-target-session.jsonl");
        std::fs::write(&newest, b"{}\n").unwrap();

        let found = find_codex_rollout(&base, "target-session", 6);
        assert_eq!(found, Some(newest));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn opencode_transcript_path_resolves_xdg_and_rejects_traversal() {
        assert_eq!(
            opencode_transcript_path_with(None, Some("ses_123"), Some(Path::new("/home/u"))),
            Some(PathBuf::from("/home/u/.local/state/thurm/opencode/ses_123.jsonl"))
        );
        assert_eq!(
            opencode_transcript_path_with(
                Some(std::ffi::OsStr::new("/state")),
                Some("ses_123"),
                Some(Path::new("/home/u")),
            ),
            Some(PathBuf::from("/state/thurm/opencode/ses_123.jsonl"))
        );
        for bad in ["", "   ", ".", "..", "a/b", "a\\b", "foo..bar", "a\0b"] {
            assert_eq!(
                opencode_transcript_path_with(None, Some(bad), Some(Path::new("/home/u"))),
                None,
                "{bad:?}"
            );
        }
        assert_eq!(
            resolve_transcript_path("opencode", Some("/custom/oc.jsonl"), Some("ses_1"), None),
            Some(PathBuf::from("/custom/oc.jsonl"))
        );
    }

    #[test]
    fn parses_opencode_plugin_and_raw_transcripts_and_paginates() {
        let dir = std::env::temp_dir().join(format!("thurm-stream-opencode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let path = dir.join("ses_oc.jsonl");
        let long_output = "x".repeat(MAX_RESULT_BYTES + 128);
        let long_result_line = serde_json::json!({
            "type": "opencode.tool_result",
            "callID": "call_trunc",
            "tool": "read",
            "status": "completed",
            "output": long_output,
            "isError": false,
            "timestamp": 1_700_000_005_000u64,
        })
        .to_string();
        append(
            &path,
            &format!(
                "{}{}\n{}",
                concat!(
                    r#"{"type":"ai-title","aiTitle":"Refactor OpenCode parser"}"#, "\n",
                    r#"{"type":"opencode.part","sessionID":"ses_oc","partID":"p1","role":"user","partType":"text","text":"Fix auth bug","timestamp":1700000001000}"#, "\n",
                    r#"{"type":"opencode.part","sessionID":"ses_oc","partID":"p2","role":"assistant","partType":"reasoning","text":"Checking auth module","timestamp":1700000002000}"#, "\n",
                    r#"{"type":"opencode.tool_call","sessionID":"ses_oc","callID":"call_1","tool":"edit","input":{"filePath":"/repo/src/auth.rs","oldString":"old","newString":"new"},"timestamp":1700000003000}"#, "\n",
                    r#"{"type":"opencode.tool_result","sessionID":"ses_oc","callID":"call_1","tool":"edit","status":"completed","output":"Edited src/auth.rs","isError":false,"timestamp":1700000003500}"#, "\n",
                    r#"{"type":"opencode.tool_call","sessionID":"ses_oc","callID":"call_2","tool":"bash","input":{"command":"cargo test"},"timestamp":1700000004000}"#, "\n",
                    r#"{"type":"opencode.tool_result","sessionID":"ses_oc","callID":"call_2","status":"error","error":"exit status 101","isError":true,"timestamp":1700000004500}"#, "\n",
                    r#"{"type":"opencode.tool_call","sessionID":"ses_oc","callID":"call_trunc","tool":"read","input":{"filePath":"/repo/README.md"},"timestamp":1700000004800}"#, "\n",
                ),
                long_result_line,
                concat!(
                    r#"{"type":"opencode.part","sessionID":"ses_oc","partID":"p3","role":"assistant","partType":"text","text":"Tests failed on auth.","timestamp":1700000006000}"#, "\n",
                    r#"{"type":"opencode.notice","sessionID":"ses_oc","text":"Rate limit exceeded","isError":true,"timestamp":1700000007000}"#, "\n",
                    // Raw OpenCode message + parts compatibility.
                    r#"{"info":{"role":"user","time":{"created":1700000008000}},"parts":[{"type":"text","text":"Retry please"}]}"#, "\n",
                    r#"{"info":{"role":"assistant","time":{"created":1700000009000},"error":{"data":{"message":"Provider timeout"}}},"parts":[{"type":"reasoning","text":"Retrying"},{"type":"tool","callID":"raw_1","tool":"bash","state":{"status":"pending","input":{"command":"ls"}}},{"type":"tool","callID":"raw_1","tool":"bash","state":{"status":"completed","input":{"command":"ls"},"output":"Cargo.toml"}},{"type":"text","text":"Listed files."}]}"#, "\n",
                ),
            ),
        );

        let mut stream = AgentStream::with_limits(8, 3);
        let src = TranscriptSource {
            agent_kind: "opencode".into(),
            session_id: Some("ses_oc".into()),
            path: path.clone(),
        };
        let d = stream.sync(5, Some(src), Some("/repo")).expect("opencode delta");
        assert_eq!(d.total_items, 16);

        let all = stream.page(5, None, Some(20), Some("/repo"));
        let early = stream.page(5, Some(9), Some(8), Some("/repo"));
        assert_eq!(early.items.len(), 8);
        assert!(!early.has_more);
        assert!(matches!(&early.items[0].kind, AgentItemKind::User { text } if text == "Fix auth bug"));
        assert!(matches!(&early.items[1].kind, AgentItemKind::Thinking { text } if text == "Checking auth module"));
        assert!(matches!(
            &early.items[2].kind,
            AgentItemKind::ToolCall { call_id, name, summary, detail: Some(diff), is_diff: true }
            if call_id == "call_1" && name == "edit" && summary == "src/auth.rs" && diff == "-old\n+new"
        ));
        assert!(matches!(
            &early.items[3].kind,
            AgentItemKind::ToolResult { call_id, name: Some(n), output, is_error: false, truncated: false }
            if call_id == "call_1" && n == "edit" && output == "Edited src/auth.rs"
        ));
        assert!(matches!(
            &early.items[4].kind,
            AgentItemKind::ToolCall { call_id, name, summary, .. }
            if call_id == "call_2" && name == "bash" && summary == "cargo test"
        ));
        assert!(matches!(
            &early.items[5].kind,
            AgentItemKind::ToolResult { call_id, name: Some(n), output, is_error: true, .. }
            if call_id == "call_2" && n == "bash" && output == "exit status 101"
        ));
        assert!(matches!(
            &early.items[6].kind,
            AgentItemKind::ToolCall { call_id, name, summary, .. }
            if call_id == "call_trunc" && name == "read" && summary == "README.md"
        ));
        assert!(matches!(
            &early.items[7].kind,
            AgentItemKind::ToolResult { call_id, name: Some(n), output, is_error: false, truncated: true }
            if call_id == "call_trunc" && n == "read" && output.len() == MAX_RESULT_BYTES
        ));

        assert_eq!(all.items.len(), 8);
        assert!(all.has_more);
        assert!(matches!(&all.items[0].kind, AgentItemKind::Assistant { text } if text == "Tests failed on auth."));
        assert!(matches!(&all.items[1].kind, AgentItemKind::Notice { text, is_error: true } if text == "Rate limit exceeded"));
        assert!(matches!(&all.items[2].kind, AgentItemKind::User { text } if text == "Retry please"));
        assert!(matches!(&all.items[3].kind, AgentItemKind::Thinking { text } if text == "Retrying"));
        assert!(matches!(&all.items[4].kind, AgentItemKind::ToolCall { call_id, name, summary, .. } if call_id == "raw_1" && name == "bash" && summary == "ls"));
        assert!(matches!(&all.items[5].kind, AgentItemKind::ToolResult { call_id, name: Some(n), output, is_error: false, .. } if call_id == "raw_1" && n == "bash" && output == "Cargo.toml"));
        assert!(matches!(&all.items[6].kind, AgentItemKind::Assistant { text } if text == "Listed files."));
        assert!(matches!(&all.items[7].kind, AgentItemKind::Notice { text, is_error: true } if text == "Provider timeout"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn minimal_png_2x3() -> Vec<u8> {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&2u32.to_be_bytes());
        png.extend_from_slice(&3u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0]);
        png.extend_from_slice(&[0u8; 4]);
        png
    }

    fn minimal_gif_4x5() -> Vec<u8> {
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&4u16.to_le_bytes());
        gif.extend_from_slice(&5u16.to_le_bytes());
        gif.extend_from_slice(&[0, 0, 0]);
        gif
    }

    fn minimal_jpeg_7x9() -> Vec<u8> {
        vec![
            0xff, 0xd8, // SOI
            0xff, 0xc0, 0x00, 0x0b, 0x08, // SOF0
            0x00, 0x09, // height = 9
            0x00, 0x07, // width = 7
            0x03, 0x01, 0x11, 0x00, // components
            0xff, 0xd9, // EOI
        ]
    }

    fn minimal_webp_11x13() -> Vec<u8> {
        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&26u32.to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(b"VP8X");
        webp.extend_from_slice(&10u32.to_le_bytes());
        webp.extend_from_slice(&[0u8; 4]);
        // width - 1 = 10 (24-bit LE), height - 1 = 12 (24-bit LE)
        webp.extend_from_slice(&[10, 0, 0, 12, 0, 0]);
        webp
    }

    fn minimal_heic() -> Vec<u8> {
        let mut heic = Vec::new();
        heic.extend_from_slice(&16u32.to_be_bytes());
        heic.extend_from_slice(b"ftypheic");
        heic.extend_from_slice(&[0u8; 4]);
        heic
    }

    #[test]
    fn extracts_inline_and_path_media_across_all_agents_and_preserves_v1() {
        use base64::Engine;
        let dir = std::env::temp_dir().join(format!("thurm-stream-media-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets")).unwrap();

        let png = minimal_png_2x3();
        let gif = minimal_gif_4x5();
        let jpeg = minimal_jpeg_7x9();
        let webp = minimal_webp_11x13();
        let heic = minimal_heic();
        std::fs::write(dir.join("shot.png"), &png).unwrap();
        std::fs::write(dir.join("assets/chart.webp"), &webp).unwrap();
        std::fs::write(dir.join("photo.heic"), &heic).unwrap();

        let b64_png = base64::engine::general_purpose::STANDARD.encode(&png);
        let b64_gif = base64::engine::general_purpose::STANDARD.encode(&gif);
        let b64_jpeg = base64::engine::general_purpose::STANDARD.encode(&jpeg);
        let b64_svg = base64::engine::general_purpose::STANDARD.encode(b"<svg/>");
        let b64_spoof = base64::engine::general_purpose::STANDARD.encode(b"<html>not png</html>");

        let cwd = dir.to_str().unwrap();

        // 1. Claude: inline base64 PNG, spoofed PNG rejected, standalone upload stripped in V2, prose preserved, markdown image + HTTP/SVG rejected.
        let claude_path = dir.join("claude.jsonl");
        let standalone_shot = dir.join("shot.png");
        let standalone_line = format!(
            "{{\"type\":\"user\",\"isSidechain\":false,\"message\":{{\"role\":\"user\",\"content\":\"{}\\nExplain this\"}}}}",
            standalone_shot.display()
        );
        let inline_line = format!(
            "{{\"type\":\"user\",\"isSidechain\":false,\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"image\",\"source\":{{\"type\":\"base64\",\"media_type\":\"image/png\",\"data\":\"{b64_png}\"}}}},{{\"type\":\"image\",\"source\":{{\"type\":\"base64\",\"media_type\":\"image/svg+xml\",\"data\":\"{b64_svg}\"}}}},{{\"type\":\"image\",\"source\":{{\"type\":\"base64\",\"media_type\":\"image/png\",\"data\":\"{b64_spoof}\"}}}},{{\"type\":\"text\",\"text\":\"Look at ./assets/chart.webp and compare\"}}]}}}}"
        );
        let assistant_line = r#"{"type":"assistant","isSidechain":false,"message":{"role":"assistant","content":[{"type":"text","text":"Here is the chart:\n![Chart](./assets/chart.webp)\n![Remote](https://example.com/a.png)\n![Vec](./bad.svg)\n`![InlineCode](./shot.png)`"}]}}"#;
        append(&claude_path, &format!("{standalone_line}\n{inline_line}\n{assistant_line}\n"));

        let mut stream = AgentStream::new();
        let src = TranscriptSource {
            agent_kind: "claude".into(),
            session_id: Some("c-media".into()),
            path: claude_path,
        };
        let d_v2 = stream.sync_v2(1, Some(src), Some(cwd)).unwrap();
        assert_eq!(d_v2.items.len(), 3);

        // Item 0: standalone path stripped in V2, preserved in V1.
        assert!(matches!(&d_v2.items[0].kind, AgentItemKind::User { text } if text == "Explain this"));
        assert_eq!(d_v2.items[0].attachments.len(), 1);
        let shot_id = match &d_v2.items[0].attachments[0] {
            AgentMediaRef::Path { id, path, mime, .. } => {
                assert_eq!(mime.as_deref(), Some("image/png"));
                assert!(path.ends_with("shot.png"));
                id.clone()
            }
            other => panic!("expected Path media ref, got {other:?}"),
        };

        let v1_snap = stream.page(1, None, Some(10), Some(cwd));
        assert!(matches!(&v1_snap.items[0].kind, AgentItemKind::User { text } if text.contains("shot.png") && text.contains("Explain this")));

        // Item 1: inline PNG (with dimensions 2x3) + prose path; SVG and magic-spoofed blobs dropped.
        assert!(matches!(&d_v2.items[1].kind, AgentItemKind::User { text } if text == "Look at ./assets/chart.webp and compare"));
        assert_eq!(d_v2.items[1].attachments.len(), 2);
        let inline_id = match &d_v2.items[1].attachments[0] {
            AgentMediaRef::Inline { id, mime, width, height, byte_len, .. } => {
                assert_eq!(mime, "image/png");
                assert_eq!(*width, Some(2));
                assert_eq!(*height, Some(3));
                assert_eq!(*byte_len, png.len() as u64);
                assert_eq!(id, &sha256_hex(&png));
                id.clone()
            }
            other => panic!("expected Inline media ref, got {other:?}"),
        };
        assert!(matches!(&d_v2.items[1].attachments[1], AgentMediaRef::Path { mime, .. } if mime.as_deref() == Some("image/webp")));

        // Item 2: assistant markdown local raster extracted; https://, .svg, inline code ignored.
        assert_eq!(d_v2.items[2].attachments.len(), 1);
        assert!(matches!(
            &d_v2.items[2].attachments[0],
            AgentMediaRef::Path { alt, mime, .. }
            if alt.as_deref() == Some("Chart") && mime.as_deref() == Some("image/webp")
        ));

        // Test inline read + path read off stream.
        let chunk = stream
            .media_store
            .read_inline_chunk(&inline_id, 0, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(chunk.data, png);
        assert!(chunk.eof);

        let path_entry = stream
            .media_store
            .lookup_path(&shot_id)
            .unwrap();
        let path_chunk = read_path_media(path_entry, &shot_id, 0, 1024, &[])
            .unwrap();
        assert_eq!(path_chunk.data, png);
        assert_eq!(path_chunk.mime, "image/png");

        // 2. Codex input_image data URI + Pi image block + OpenCode file part + Agy [Uploaded media].
        let mut s2 = AgentStream::new();
        let codex_path = dir.join("codex.jsonl");
        append(
            &codex_path,
            &format!(
                "{}\n",
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [
                            {"type": "input_image", "image_url": format!("data:image/jpeg;base64,{b64_jpeg}")},
                            {"type": "input_text", "text": "Inspect"}
                        ]
                    }
                })
            ),
        );
        let d_codex = s2
            .sync_v2(
                2,
                Some(TranscriptSource {
                    agent_kind: "codex".into(),
                    session_id: Some("cx".into()),
                    path: codex_path,
                }),
                Some(cwd),
            )
            .unwrap();
        assert_eq!(d_codex.items[0].attachments.len(), 1);
        assert!(matches!(
            &d_codex.items[0].attachments[0],
            AgentMediaRef::Inline { mime, width: Some(7), height: Some(9), .. }
            if mime == "image/jpeg"
        ));

        let mut s3 = AgentStream::new();
        let pi_path = dir.join("pi.jsonl");
        append(
            &pi_path,
            &format!(
                "{}\n",
                serde_json::json!({
                    "type": "message",
                    "message": {
                        "role": "user",
                        "content": [{"type": "image", "mimeType": "image/gif", "data": b64_gif}]
                    }
                })
            ),
        );
        let d_pi = s3
            .sync_v2(
                3,
                Some(TranscriptSource {
                    agent_kind: "pi".into(),
                    session_id: Some("pi".into()),
                    path: pi_path,
                }),
                Some(cwd),
            )
            .unwrap();
        assert_eq!(d_pi.items[0].attachments.len(), 1);
        assert!(matches!(
            &d_pi.items[0].attachments[0],
            AgentMediaRef::Inline { mime, width: Some(4), height: Some(5), .. }
            if mime == "image/gif"
        ));

        let mut s4 = AgentStream::new();
        let agy_path = dir.join("agy.jsonl");
        append(
            &agy_path,
            &format!(
                "{}\n",
                serde_json::json!({
                    "type": "USER_INPUT",
                    "content": format!("<USER_REQUEST>\n\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe user has uploaded 1 image(s):\n- {}\n</ADDITIONAL_METADATA>", dir.join("photo.heic").display())
                })
            ),
        );
        let d_agy = s4
            .sync_v2(
                4,
                Some(TranscriptSource {
                    agent_kind: "agy".into(),
                    session_id: Some("ag".into()),
                    path: agy_path,
                }),
                Some(cwd),
            )
            .unwrap();
        assert!(matches!(&d_agy.items[0].kind, AgentItemKind::User { text } if text.is_empty()));
        assert_eq!(d_agy.items[0].attachments.len(), 1);
        assert!(matches!(
            &d_agy.items[0].attachments[0],
            AgentMediaRef::Path { mime, .. } if mime.as_deref() == Some("image/heic")
        ));
        // V1 keeps "[Uploaded media]"
        let agy_v1 = s4.page(4, None, Some(5), Some(cwd));
        assert!(matches!(&agy_v1.items[0].kind, AgentItemKind::User { text } if text == "[Uploaded media]"));

        let mut s5 = AgentStream::new();
        let oc_path = dir.join("opencode.jsonl");
        append(
            &oc_path,
            &format!(
                "{}\n",
                serde_json::json!({
                    "info": {"role": "user"},
                    "parts": [
                        {"type": "file", "mime": "image/webp", "url": dir.join("assets/chart.webp").to_string_lossy(), "filename": "chart.webp"},
                        {"type": "text", "text": "Check chart"}
                    ]
                })
            ),
        );
        let d_oc = s5
            .sync_v2(
                5,
                Some(TranscriptSource {
                    agent_kind: "opencode".into(),
                    session_id: Some("oc".into()),
                    path: oc_path,
                }),
                Some(cwd),
            )
            .unwrap();
        assert_eq!(d_oc.items[0].attachments.len(), 1);
        assert!(matches!(
            &d_oc.items[0].attachments[0],
            AgentMediaRef::Path { mime, .. } if mime.as_deref() == Some("image/webp")
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inline_media_lru_eviction_rehydrates_from_jsonl_and_page_v2_merges_media_store() {
        use base64::Engine;
        let dir = std::env::temp_dir().join(format!("thurm-stream-rehydrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Build two 17 MiB valid PNG-headered payloads -> combined 34 MiB > 32 MiB cache cap, so #1 is evicted from inline_blobs.
        let mut big1 = minimal_png_2x3();
        big1.resize(17 * 1024 * 1024, 0x41);
        let mut big2 = minimal_png_2x3();
        big2.resize(17 * 1024 * 1024, 0x42);

        let b1 = base64::engine::general_purpose::STANDARD.encode(&big1);
        let b2 = base64::engine::general_purpose::STANDARD.encode(&big2);
        let id1 = sha256_hex(&big1);
        let id2 = sha256_hex(&big2);

        let path = dir.join("rehydrate.jsonl");
        append(
            &path,
            &format!(
                "{}\n{}\n{}\n",
                serde_json::json!({"type":"user","isSidechain":false,"message":{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":b1}},{"type":"text","text":"first"}]}}),
                serde_json::json!({"type":"user","isSidechain":false,"message":{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":b2}},{"type":"text","text":"second"}]}}),
                serde_json::json!({"type":"user","isSidechain":false,"message":{"role":"user","content":"third"}}),
            ),
        );

        let mut stream = AgentStream::with_limits(1, 1);
        let src = TranscriptSource {
            agent_kind: "claude".into(),
            session_id: Some("rehyd".into()),
            path: path.clone(),
        };
        let _ = stream.sync_v2(1, Some(src), None);

        // id2 is cached; id1 was evicted from inline_blobs by the 32 MiB budget.
        assert!(stream.media_store.read_inline_chunk(&id2, 0, 16).is_some());
        assert!(stream.media_store.read_inline_chunk(&id1, 0, 16).is_none());

        // Paginating back to seq 1 merges InlineOrigin into live media_store and rehydrates from JSONL off-lock!
        let older = stream.page_v2(1, Some(3), Some(2), None);
        assert_eq!(media_ref_id(&older.items[0].attachments[0]), id1);
        let origin = stream.media_store.lookup_inline_origin(&id1).unwrap();
        let (mime, rehydrated) = rehydrate_inline_media(&origin, &id1).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(rehydrated, big1);

        // Reject > 24 MiB inline base64 image.
        let mut huge = minimal_png_2x3();
        huge.resize(AGENT_MEDIA_MAX_BYTES + 1, 0x55);
        let b_huge = base64::engine::general_purpose::STANDARD.encode(&huge);
        assert!(decode_inline_base64_image(Some("image/png"), &b_huge).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn read_path_media_rejects_symlinks_outside_roots_magic_mismatch_and_overflow() {
        let dir = std::env::temp_dir().join(format!("thurm-stream-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();

        let real_png = dir.join("sub/real.png");
        let png = minimal_png_2x3();
        std::fs::write(&real_png, &png).unwrap();

        let outside_dir = std::env::temp_dir().join(format!("thurm-stream-sec-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside_dir);
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_png = outside_dir.join("secret.png");
        std::fs::write(&outside_png, &png).unwrap();

        // 1. Leaf symlink inside trusted root -> rejected with ELOOP.
        let leaf_link = dir.join("sub/leaf_link.png");
        std::os::unix::fs::symlink(&outside_png, &leaf_link).unwrap();
        let leaf_id = sha256_path_id(&leaf_link, dir.to_str());
        let leaf_entry = PathMediaEntry {
            resolved_path: leaf_link,
            cwd: dir.to_str().map(str::to_owned),
            mime: Some("image/png".into()),
        };
        assert!(read_path_media(&leaf_entry, &leaf_id, 0, 1024, &[]).is_err());

        // 2. Intermediate symlink directory -> rejected.
        let dir_link = dir.join("escape_dir");
        std::os::unix::fs::symlink(&outside_dir, &dir_link).unwrap();
        let escaped = dir_link.join("secret.png");
        let escaped_id = sha256_path_id(&escaped, dir.to_str());
        let escaped_entry = PathMediaEntry {
            resolved_path: escaped,
            cwd: dir.to_str().map(str::to_owned),
            mime: Some("image/png".into()),
        };
        assert!(read_path_media(&escaped_entry, &escaped_id, 0, 1024, &[]).is_err());

        // 3. Outside trusted roots (/etc/not_allowed.png) -> rejected.
        let outside_path = PathBuf::from("/etc/not_allowed.png");
        let out_id = sha256_path_id(&outside_path, dir.to_str());
        let out_entry = PathMediaEntry {
            resolved_path: outside_path,
            cwd: dir.to_str().map(str::to_owned),
            mime: Some("image/png".into()),
        };
        assert!(read_path_media(&out_entry, &out_id, 0, 1024, &[]).is_err());

        // 4. Magic mismatch (.png extension containing HTML) -> rejected.
        let spoof_png = dir.join("sub/spoof.png");
        std::fs::write(&spoof_png, b"<!doctype html><html></html>").unwrap();
        let spoof_id = sha256_path_id(&spoof_png, dir.to_str());
        let spoof_entry = PathMediaEntry {
            resolved_path: spoof_png,
            cwd: dir.to_str().map(str::to_owned),
            mime: Some("image/png".into()),
        };
        assert!(read_path_media(&spoof_entry, &spoof_id, 0, 1024, &[]).is_err());

        // 5. offset + max_bytes overflow -> rejected.
        let ok_id = sha256_path_id(&real_png, dir.to_str());
        let ok_entry = PathMediaEntry {
            resolved_path: real_png,
            cwd: dir.to_str().map(str::to_owned),
            mime: Some("image/png".into()),
        };
        assert!(read_path_media(&ok_entry, &ok_id, u64::MAX - 4, 16, &[]).is_err());
        assert!(read_path_media(&ok_entry, &ok_id, 0, 1024, &[]).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside_dir);
    }

    #[test]
    fn extract_markdown_images_handles_multitick_and_unclosed_backticks() {
        let dir = std::env::temp_dir().join(format!("thurm-stream-mdticks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_str().unwrap();

        let mut store = AgentMediaStore::default();
        let mut out = Vec::new();
        let md = "Skip ``![ignored](a.png)`` and keep scanning after unclosed ` here: ![valid](b.png)\nAlso skip ``![with `tick`](c.png)``\n";
        extract_markdown_images(md, Some(cwd), &mut store, &mut out);

        assert_eq!(out.len(), 1);
        assert!(matches!(
            &out[0],
            AgentMediaRef::Path { path, alt, .. }
            if path.ends_with("/b.png") && alt.as_deref() == Some("valid")
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_tool_call_output_extracts_raw_and_json_array_image_blocks() {
        use base64::Engine;
        let dir = std::env::temp_dir().join(format!("thurm-stream-cxout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_str().unwrap();

        let png = minimal_png_2x3();
        let jpeg = minimal_jpeg_7x9();
        let b64_png = base64::engine::general_purpose::STANDARD.encode(&png);
        let b64_jpeg = base64::engine::general_purpose::STANDARD.encode(&jpeg);

        let path = dir.join("codex-tool-out.jsonl");
        let encoded_output = serde_json::json!([
            {"type": "input_text", "text": "screenshot captured"},
            {"type": "input_image", "image_url": format!("data:image/jpeg;base64,{b64_jpeg}")}
        ])
        .to_string();
        append(
            &path,
            &format!(
                "{}\n{}\n",
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "function_call_output",
                        "call_id": "call_arr",
                        "output": [
                            {"type": "output_text", "text": "rendered"},
                            {"type": "output_image", "image_url": format!("data:image/png;base64,{b64_png}")}
                        ]
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call_output",
                        "call_id": "call_str",
                        "output": encoded_output
                    }
                }),
            ),
        );

        let mut stream = AgentStream::new();
        let d = stream
            .sync_v2(
                7,
                Some(TranscriptSource {
                    agent_kind: "codex".into(),
                    session_id: Some("cx-out".into()),
                    path: path.clone(),
                }),
                Some(cwd),
            )
            .unwrap();
        assert_eq!(d.items.len(), 2);

        assert!(matches!(
            &d.items[0].kind,
            AgentItemKind::ToolResult { call_id, output, .. }
            if call_id == "call_arr" && output == "rendered"
        ));
        assert_eq!(d.items[0].attachments.len(), 1);
        assert!(matches!(
            &d.items[0].attachments[0],
            AgentMediaRef::Inline { mime, width: Some(2), height: Some(3), .. }
            if mime == "image/png"
        ));

        assert!(matches!(
            &d.items[1].kind,
            AgentItemKind::ToolResult { call_id, output, .. }
            if call_id == "call_str" && output == "screenshot captured"
        ));
        assert_eq!(d.items[1].attachments.len(), 1);
        assert!(matches!(
            &d.items[1].attachments[0],
            AgentMediaRef::Inline { mime, width: Some(7), height: Some(9), .. }
            if mime == "image/jpeg"
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rehydrate_inline_media_finds_codex_json_stringified_output_images() {
        use base64::Engine;
        let dir = std::env::temp_dir().join(format!("thurm-rehyd-cxstr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut big1 = minimal_png_2x3();
        big1.resize(17 * 1024 * 1024, 0x41);
        let mut big2 = minimal_png_2x3();
        big2.resize(17 * 1024 * 1024, 0x42);
        let b1 = base64::engine::general_purpose::STANDARD.encode(&big1);
        let b2 = base64::engine::general_purpose::STANDARD.encode(&big2);
        let id1 = sha256_hex(&big1);

        let path = dir.join("codex-rehyd.jsonl");
        let encoded_output = serde_json::json!([
            {"type": "input_text", "text": "captured"},
            {"type": "input_image", "image_url": format!("data:image/png;base64,{b1}")}
        ])
        .to_string();
        append(
            &path,
            &format!(
                "{}\n{}\n",
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call_output",
                        "call_id": "c1",
                        "output": encoded_output
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_image", "image_url": format!("data:image/png;base64,{b2}")}]
                    }
                }),
            ),
        );

        let mut stream = AgentStream::new();
        let _ = stream.sync_v2(
            1,
            Some(TranscriptSource {
                agent_kind: "codex".into(),
                session_id: Some("cx-rehyd".into()),
                path: path.clone(),
            }),
            None,
        );

        // id1 was evicted from inline_blobs by the 32 MiB budget; InlineOrigin must still rehydrate it.
        assert!(stream.media_store.read_inline_chunk(&id1, 0, 16).is_none());
        let origin = stream.media_store.lookup_inline_origin(&id1).expect("origin recorded");
        let (mime, bytes) = rehydrate_inline_media(&origin, &id1)
            .expect("rehydrate_inline_media must parse JSON-stringified Codex output arrays");
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, big1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn extract_user_prompt_images_unescapes_shell_escaped_space_paths() {
        let dir = std::env::temp_dir().join(format!("thurm-escaped-space-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let spaced_dir = dir.join("dir with spaces");
        std::fs::create_dir_all(&spaced_dir).unwrap();

        let png = minimal_png_2x3();
        let img = spaced_dir.join("shot 1.png");
        std::fs::write(&img, &png).unwrap();

        let escaped = format!(
            "{}/shot\\ 1.png",
            spaced_dir.to_string_lossy().replace(' ', "\\ ")
        );
        let jsonl = dir.join("claude.jsonl");
        append(
            &jsonl,
            &format!(
                "{}\n",
                serde_json::json!({
                    "type": "user",
                    "isSidechain": false,
                    "message": {
                        "role": "user",
                        "content": format!("{escaped}\nInspect this screenshot")
                    }
                })
            ),
        );

        let mut stream = AgentStream::new();
        let delta = stream
            .sync_v2(
                1,
                Some(TranscriptSource {
                    agent_kind: "claude".into(),
                    session_id: Some("sp".into()),
                    path: jsonl,
                }),
                dir.to_str(),
            )
            .expect("delta");
        assert_eq!(delta.items[0].attachments.len(), 1);
        let id = media_ref_id(&delta.items[0].attachments[0]);
        let entry = stream.media_store.lookup_path(id).expect("path entry");
        let chunk = read_path_media(entry, id, 0, 1024, &[])
            .expect("shell-escaped path with spaces must resolve and read cleanly");
        assert_eq!(chunk.data, png);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn read_path_media_rejects_root_cwd_trusted_root_bypass() {
        let entry = PathMediaEntry {
            resolved_path: PathBuf::from("/etc/hosts.png"),
            cwd: Some("/".into()),
            mime: Some("image/png".into()),
        };
        let id = sha256_path_id(&entry.resolved_path, Some("/"));
        let err = read_path_media(&entry, &id, 0, 1024, &[])
            .expect_err("cwd='/' must never be accepted as a trusted root");
        assert!(
            err.contains("outside trusted roots"),
            "expected trusted-roots rejection before filesystem open, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn truncated_file_during_read_errors_on_empty_and_sets_eof_on_short_read() {
        use std::os::unix::io::AsRawFd;

        let dir = std::env::temp_dir().join(format!("thurm-stream-trunc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shrinking.png");

        let mut png = minimal_png_2x3();
        png.resize(64, 0x22);
        std::fs::write(&path, &png).unwrap();

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let stale_total = file.metadata().unwrap().len();
        assert_eq!(stale_total, 64);

        // Shrink file so offset=48 is past actual EOF (got == 0 while offset < stale_total).
        file.set_len(32).unwrap();
        let err = finalize_path_media_chunk(file.as_raw_fd(), "image/png", stale_total, 48, 32)
            .expect_err("got == 0 with offset < total must fail instead of returning eof=false");
        assert!(err.contains("changed while reading"));

        // Short read (offset=16, want=32, file ends at 32 -> got=16 < want) must return eof=true.
        let chunk = finalize_path_media_chunk(file.as_raw_fd(), "image/png", stale_total, 16, 32)
            .expect("short read should succeed with eof=true");
        assert!(chunk.eof);
        assert_eq!(chunk.data.len(), 16);
        assert_eq!(chunk.total_bytes, 32);

        drop(file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multibyte_utf8_straddling_byte_7_and_escaped_multibyte_tokens_never_panic() {
        // 1. `is_candidate_path_token` with curly apostrophes / accented chars straddling byte 7.
        assert!(!is_candidate_path_token("doesn’t"));
        assert!(!is_candidate_path_token("can’t"));
        assert!(!is_candidate_path_token("café"));
        assert!(is_candidate_path_token("didn’t/foo.png"));
        assert!(is_candidate_path_token("café/img.png"));
        assert!(is_candidate_path_token("file://localhost/café/img.png"));
        assert!(is_candidate_path_token("FILE://localhost/café/img.png"));

        // 2. `resolve_local_image_path` on multibyte UTF-8 strings straddling byte 7.
        assert!(resolve_local_image_path("doesn’t", Some("/tmp")).is_none());
        assert!(resolve_local_image_path("can’t", Some("/tmp")).is_none());
        let (rel1, mime1, _) =
            resolve_local_image_path("didn’t/foo.png", Some("/tmp")).expect("didn’t/foo.png");
        assert_eq!(rel1, PathBuf::from("/tmp/didn’t/foo.png"));
        assert_eq!(mime1, "image/png");

        let (rel2, mime2, _) =
            resolve_local_image_path("café/img.png", Some("/tmp")).expect("café/img.png");
        assert_eq!(rel2, PathBuf::from("/tmp/café/img.png"));
        assert_eq!(mime2, "image/png");

        let (uri1, mime3, _) =
            resolve_local_image_path("file://localhost/café/img.png", Some("/tmp"))
                .expect("file://localhost/café/img.png");
        assert_eq!(uri1, PathBuf::from("/café/img.png"));
        assert_eq!(mime3, "image/png");

        let (uri2, _, _) =
            resolve_local_image_path("FILE:///caf%C3%A9/img.png", Some("/tmp"))
                .expect("FILE:///caf%C3%A9/img.png");
        assert_eq!(uri2, PathBuf::from("/café/img.png"));

        // 3. `split_shell_whitespace` on backslash-escaped multibyte characters.
        assert_eq!(split_shell_whitespace(r"foo\’bar"), vec![r"foo\’bar"]);
        assert_eq!(
            split_shell_whitespace(r#""foo\’bar" doesn’t didn’t/foo.png"#),
            vec![r#""foo\’bar""#, "doesn’t", "didn’t/foo.png"]
        );

        // 4. End-to-end `AgentStream::sync_v2` (SubscribeAgentV2 path) with prose containing
        //    multibyte apostrophes/accents, escaped multibyte text, and multibyte image paths.
        let dir = std::env::temp_dir().join(format!("thurm-utf8-media-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("didn’t")).unwrap();
        std::fs::create_dir_all(dir.join("café")).unwrap();
        let png = minimal_png_2x3();
        std::fs::write(dir.join("didn’t/foo.png"), &png).unwrap();
        let cafe_img = dir.join("café/img.png");
        std::fs::write(&cafe_img, &png).unwrap();

        let jsonl = dir.join("claude.jsonl");
        let file_uri = format!("file://localhost{}", cafe_img.display());
        append(
            &jsonl,
            &format!(
                "{}\n",
                serde_json::json!({
                    "type": "user",
                    "isSidechain": false,
                    "message": {
                        "role": "user",
                        "content": format!(
                            "It doesn’t work and can’t load foo\\’bar; see didn’t/foo.png and {file_uri}"
                        )
                    }
                })
            ),
        );

        let mut stream = AgentStream::new();
        let delta = stream
            .sync_v2(
                1,
                Some(TranscriptSource {
                    agent_kind: "claude".into(),
                    session_id: Some("utf8".into()),
                    path: jsonl,
                }),
                dir.to_str(),
            )
            .expect("sync_v2 must handle multibyte UTF-8 tokens without panicking");
        assert_eq!(delta.items[0].attachments.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decode_inline_base64_image_handles_compact_and_whitespace_wrapped_payloads() {
        let png = minimal_png_2x3();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        assert!(!encoded.bytes().any(|b| b.is_ascii_whitespace()));

        // Fast path: no whitespace, direct byte decode.
        let (mime1, bytes1) =
            decode_inline_base64_image(Some("image/png"), &encoded).expect("compact base64");
        assert_eq!(mime1, "image/png");
        assert_eq!(bytes1, png);

        // Slow path: wrapped with newlines and spaces.
        let wrapped = format!(
            "  {}\r\n{}\t  ",
            &encoded[..encoded.len() / 2],
            &encoded[encoded.len() / 2..]
        );
        let (mime2, bytes2) =
            decode_inline_base64_image(Some("image/png"), &wrapped).expect("wrapped base64");
        assert_eq!(mime2, "image/png");
        assert_eq!(bytes2, png);
    }

    #[test]
    fn recency_map_preserves_lru_eviction_order_and_compacts_tombstones() {
        let mut map = RecencyMap::new();
        map.insert("a", 1u32);
        map.insert("b", 2u32);
        map.insert("c", 3u32);
        // Repeatedly touch "a" to trigger tombstone compaction and move "a" to MRU.
        for _ in 0..100 {
            map.touch("a");
        }
        assert!(map.order.len() <= 64);
        assert_eq!(map.pop_oldest(), Some(("b".into(), 2)));
        assert_eq!(map.pop_oldest(), Some(("c".into(), 3)));
        assert_eq!(map.pop_oldest(), Some(("a".into(), 1)));
        assert_eq!(map.pop_oldest(), None);

        // Duplicate-key insert overwrites value and promotes key to MRU for both into_ordered()
        // and pop_oldest().
        let mut dup = RecencyMap::new();
        dup.insert("a", 1u32);
        dup.insert("b", 2u32);
        dup.insert("c", 3u32);
        dup.insert("a", 10u32);
        assert_eq!(dup.len(), 3);
        assert_eq!(dup.get("a"), Some(&10));
        assert_eq!(
            dup.into_ordered().collect::<Vec<_>>(),
            vec![("b".into(), 2), ("c".into(), 3), ("a".into(), 10)]
        );

        let mut dup_pop = RecencyMap::new();
        dup_pop.insert("a", 1u32);
        dup_pop.insert("b", 2u32);
        dup_pop.insert("c", 3u32);
        dup_pop.insert("a", 10u32);
        dup_pop.insert("b", 20u32);
        assert_eq!(dup_pop.pop_oldest(), Some(("c".into(), 3)));
        assert_eq!(dup_pop.pop_oldest(), Some(("a".into(), 10)));
        assert_eq!(dup_pop.pop_oldest(), Some(("b".into(), 20)));
        assert_eq!(dup_pop.pop_oldest(), None);
    }

    #[test]
    fn acp_exit_resumes_transcript_detection() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-agent-stream-acp-exit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"user","isSidechain":false,"timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"from file"}}"#,
                "\n",
            ),
        )
        .unwrap();
        let source = TranscriptSource {
            agent_kind: "claude".into(),
            session_id: Some("file-session".into()),
            path,
        };

        let mut stream = AgentStream::new();
        assert!(!stream.is_acp_mode());
        let _ = stream.reset_acp(7, "claude".into(), Some("acp-session".into()));
        assert!(stream.is_acp_mode());
        let _ = stream.push_acp_item(
            7,
            AgentItemKind::User {
                text: "from acp".into(),
            },
            Some(1),
        );
        // While ACP is active, transcript detection is suppressed.
        assert!(stream.sync_v1_v2(7, Some(source.clone()), None).is_none());

        // Leaving ACP mode lets sync_v1_v2 resume transcript detection.
        assert!(stream.exit_acp_mode());
        assert!(!stream.is_acp_mode());
        assert!(!stream.exit_acp_mode());

        let (_, v2) = stream
            .sync_v1_v2(7, Some(source), None)
            .expect("transcript sync should resume after exiting ACP mode");
        assert!(v2.reset);
        assert!(v2.supported);
        assert_eq!(v2.session_id.as_deref(), Some("file-session"));
        assert_eq!(v2.items.len(), 1);
        assert!(matches!(
            &v2.items[0].kind,
            AgentItemKind::User { text } if text == "from file"
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_paging_stops_when_in_memory_history_exhausted() {
        let mut stream = AgentStream::with_limits(3, 10);
        let _ = stream.reset_acp(4, "claude".into(), Some("acp-1".into()));
        for n in 1..=5 {
            let (v1, v2) = stream.push_acp_item(
                4,
                AgentItemKind::Assistant {
                    text: format!("msg {n}"),
                },
                Some(n),
            );
            assert!(!v1.has_more);
            assert!(!v2.has_more);
        }
        // Only seqs 3, 4, 5 remain in memory (1 and 2 were evicted with no file backing).
        let p1 = stream.page_v2(4, None, Some(2), None);
        assert_eq!(p1.items.iter().map(|i| i.seq).collect::<Vec<_>>(), vec![4, 5]);
        assert!(p1.has_more);

        let p2 = stream.page_v2(4, Some(4), Some(2), None);
        assert_eq!(p2.items.iter().map(|i| i.seq).collect::<Vec<_>>(), vec![3]);
        assert!(!p2.has_more);

        let p3 = stream.page_v2(4, Some(3), Some(2), None);
        assert!(p3.items.is_empty());
        assert!(!p3.has_more);

        let s2 = stream.snapshot_v2(4, Some(4), Some(2));
        assert_eq!(s2.items.iter().map(|i| i.seq).collect::<Vec<_>>(), vec![3]);
        assert!(!s2.has_more);

        let s3 = stream.snapshot_v2(4, Some(3), Some(2));
        assert!(s3.items.is_empty());
        assert!(!s3.has_more);

        // Even after exit_acp_mode() and before the next sync_v1_v2, the empty-path ACP history
        // remains in-memory only and must not advertise nonexistent disk pages.
        assert!(stream.exit_acp_mode());
        let after_exit = stream.page_v2(4, Some(4), Some(2), None);
        assert_eq!(
            after_exit.items.iter().map(|i| i.seq).collect::<Vec<_>>(),
            vec![3]
        );
        assert!(!after_exit.has_more);
        let after_exit_empty = stream.page_v2(4, Some(3), Some(2), None);
        assert!(after_exit_empty.items.is_empty());
        assert!(!after_exit_empty.has_more);
    }
}
