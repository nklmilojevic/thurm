//! Incremental structured transcript reader for coding agents (`CAP_AGENT_STREAM`).
//!
//! Tails the on-disk JSONL transcript of a running agent (Claude Code, Codex, Pi, Antigravity,
//! OpenCode) and normalizes entries into provider-agnostic [`AgentItem`] records for mobile / UI
//! views. Only instantiated while at least one client subscribes to or pages a pane's agent
//! stream.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;
use thurm_proto::{AgentItem, AgentItemKind, AgentStreamDelta, AgentStreamSnapshot, PaneId};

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
/// Maximum bytes read for a single JSONL line (skip pathological multi-MB blobs safely).
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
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
    let app_dir = hook_path
        .and_then(|p| {
            Path::new(p)
                .ancestors()
                .find(|a| {
                    matches!(
                        a.file_name().and_then(|n| n.to_str()),
                        Some("brain" | "annotations")
                    )
                })
                .and_then(Path::parent)
                .map(Path::to_path_buf)
        })
        .or_else(|| {
            let h = home?;
            let cli = h.join(".gemini/antigravity-cli");
            if cli.is_dir() {
                return Some(cli);
            }
            let app = h.join(".gemini/antigravity");
            if app.is_dir() {
                return Some(app);
            }
            Some(cli)
        })?;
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
    let base = std::env::var_os("CODEX_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".codex")))?
        .join("sessions");
    if !base.is_dir() {
        return None;
    }
    find_codex_rollout(&base, id, 512)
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

fn safe_session_id(session_id: Option<&str>) -> Option<&str> {
    let id = session_id?.trim();
    if id.is_empty()
        || id == "."
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.contains('\0')
    {
        return None;
    }
    Some(id)
}

/// Snapshot of parser state immediately before a JSONL line so [`AgentStream::page`] can
/// seek near `before_seq` when scrolling past the in-memory tail window.
#[derive(Clone, Debug)]
struct StreamCheckpoint {
    seq_before: u64,
    offset: u64,
    tool_names: HashMap<String, String>,
    tool_names_order: VecDeque<String>,
    agy_pending_calls: VecDeque<(String, String)>,
    codex_saw_response_assistant: bool,
}

/// Live incremental transcript parser for a single pane.
///
/// Sequence numbers (`AgentItem.seq`) are 1-based and strictly deterministic for a given
/// transcript file: `cwd` only affects display formatting of tool summaries, never which
/// items are emitted or in what order.
#[derive(Debug)]
pub struct AgentStream {
    source: Option<TranscriptSource>,
    offset: u64,
    file_id: Option<(u64, u64)>,
    items: VecDeque<AgentItem>,
    next_seq: u64,
    max_stored_items: usize,
    checkpoint_stride: u64,
    effective_checkpoint_stride: u64,
    max_checkpoints: usize,
    checkpoints: Vec<StreamCheckpoint>,
    /// Maps tool call id -> tool name so subsequent tool results carry the tool name.
    tool_names: HashMap<String, String>,
    tool_names_order: VecDeque<String>,
    /// FIFO queue of Antigravity `(call_id, name)` entries awaiting their matching `GENERIC` result.
    agy_pending_calls: VecDeque<(String, String)>,
    /// Tracks whether Codex `response_item` already emitted assistant text in this session,
    /// avoiding duplicate emissions from `event_msg.agent_message`.
    codex_saw_response_assistant: bool,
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
            checkpoint_stride: CHECKPOINT_STRIDE,
            effective_checkpoint_stride: CHECKPOINT_STRIDE,
            max_checkpoints: MAX_CHECKPOINTS,
            checkpoints: Vec::new(),
            tool_names: HashMap::new(),
            tool_names_order: VecDeque::new(),
            agy_pending_calls: VecDeque::new(),
            codex_saw_response_assistant: false,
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

    fn record_tool_name(&mut self, call_id: &str, name: &str) {
        if call_id.is_empty() {
            return;
        }
        if !self.tool_names.contains_key(call_id) {
            self.tool_names_order.push_back(call_id.to_owned());
        }
        self.tool_names.insert(call_id.to_owned(), name.to_owned());
        while self.tool_names.len() > MAX_TOOL_NAMES {
            if let Some(old) = self.tool_names_order.pop_front() {
                self.tool_names.remove(&old);
            } else {
                break;
            }
        }
    }

    /// Synchronize with the pane's current transcript source, returning a delta when the session
    /// switched/reset or new items were appended.
    pub fn sync(
        &mut self,
        pane: PaneId,
        source: Option<TranscriptSource>,
        cwd: Option<&str>,
    ) -> Option<AgentStreamDelta> {
        let changed = match (&self.source, &source) {
            (Some(a), Some(b)) => a.path != b.path || a.agent_kind != b.agent_kind,
            (None, None) => false,
            _ => true,
        };

        if changed {
            self.reset(source);
            self.poll(cwd);
            let (items, has_more) = self.slice(None, Some(DEFAULT_LIMIT));
            return Some(AgentStreamDelta {
                pane,
                supported: self.source.is_some(),
                agent_kind: self.source.as_ref().map(|s| s.agent_kind.clone()),
                session_id: self.source.as_ref().and_then(|s| s.session_id.clone()),
                reset: true,
                items,
                has_more,
                total_items: self.next_seq,
            });
        }

        if let (Some(cur), Some(next)) = (&mut self.source, &source)
            && cur.session_id != next.session_id
            && next.session_id.is_some()
        {
            cur.session_id = next.session_id.clone();
        }

        let (reset, added) = self.poll(cwd);
        if reset {
            let (items, has_more) = self.slice(None, Some(DEFAULT_LIMIT));
            return Some(AgentStreamDelta {
                pane,
                supported: self.source.is_some(),
                agent_kind: self.source.as_ref().map(|s| s.agent_kind.clone()),
                session_id: self.source.as_ref().and_then(|s| s.session_id.clone()),
                reset: true,
                items,
                has_more,
                total_items: self.next_seq,
            });
        }
        if added.is_empty() {
            return None;
        }
        Some(AgentStreamDelta {
            pane,
            supported: self.source.is_some(),
            agent_kind: self.source.as_ref().map(|s| s.agent_kind.clone()),
            session_id: self.source.as_ref().and_then(|s| s.session_id.clone()),
            reset: false,
            items: added,
            has_more: false,
            total_items: self.next_seq,
        })
    }

    /// Build a snapshot slice from the in-memory tail window.
    pub fn snapshot(
        &self,
        pane: PaneId,
        before_seq: Option<u64>,
        limit: Option<u32>,
    ) -> AgentStreamSnapshot {
        let (items, has_more) = self.slice(before_seq, limit);
        AgentStreamSnapshot {
            pane,
            supported: self.source.is_some(),
            agent_kind: self.source.as_ref().map(|s| s.agent_kind.clone()),
            session_id: self.source.as_ref().and_then(|s| s.session_id.clone()),
            items,
            has_more,
            total_items: self.next_seq,
        }
    }

    /// Build a page snapshot for `Request::AgentStreamPage`, falling back to an on-demand
    /// checkpointed file scan when `before_seq` reaches older than the in-memory window.
    pub fn page(
        &self,
        pane: PaneId,
        before_seq: Option<u64>,
        limit: Option<u32>,
        cwd: Option<&str>,
    ) -> AgentStreamSnapshot {
        let Some(bs) = before_seq else {
            return self.snapshot(pane, None, limit);
        };
        let first_in_mem = self.items.front().map_or(1, |i| i.seq);
        if first_in_mem <= 1 {
            return self.snapshot(pane, Some(bs), limit);
        }
        let cap = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize;
        let target_end = bs.min(self.next_seq.saturating_add(1));
        if target_end <= 1 {
            return AgentStreamSnapshot {
                pane,
                supported: self.source.is_some(),
                agent_kind: self.source.as_ref().map(|s| s.agent_kind.clone()),
                session_id: self.source.as_ref().and_then(|s| s.session_id.clone()),
                items: Vec::new(),
                has_more: false,
                total_items: self.next_seq,
            };
        }
        let target_start = target_end.saturating_sub(cap as u64).max(1);
        if target_start >= first_in_mem {
            return self.snapshot(pane, Some(bs), limit);
        }

        let Some(source) = &self.source else {
            return self.snapshot(pane, Some(bs), limit);
        };
        let items = self
            .read_range_from_disk(source, target_start, target_end, cap, cwd)
            .unwrap_or_else(|| self.slice(Some(bs), limit).0);
        let has_more = items.first().is_some_and(|i| i.seq > 1);
        AgentStreamSnapshot {
            pane,
            supported: true,
            agent_kind: Some(source.agent_kind.clone()),
            session_id: source.session_id.clone(),
            items,
            has_more,
            total_items: self.next_seq,
        }
    }

    fn read_range_from_disk(
        &self,
        source: &TranscriptSource,
        target_start: u64,
        target_end: u64,
        cap: usize,
        cwd: Option<&str>,
    ) -> Option<Vec<AgentItem>> {
        let (mut f, _) = crate::transcript::open_regular_file(&source.path)?;
        let cp = self
            .checkpoints
            .iter()
            .rfind(|c| c.seq_before < target_start);
        let mut replay = AgentStream::new();
        replay.max_stored_items = cap.max(1);
        if let Some(cp) = cp {
            f.seek(SeekFrom::Start(cp.offset)).ok()?;
            replay.next_seq = cp.seq_before;
            replay.tool_names = cp.tool_names.clone();
            replay.tool_names_order = cp.tool_names_order.clone();
            replay.agy_pending_calls = cp.agy_pending_calls.clone();
            replay.codex_saw_response_assistant = cp.codex_saw_response_assistant;
        }
        let mut reader = BufReader::new(f);
        let mut line = Vec::new();
        let mut window: VecDeque<AgentItem> = VecDeque::with_capacity(cap.min(256));
        let mut added = Vec::new();
        while replay.next_seq < target_end.saturating_sub(1) {
            match read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES) {
                Ok(BoundedLine::Complete(_)) => {
                    added.clear();
                    replay.consume_line(&source.agent_kind, &line, cwd, &mut added);
                    for item in added.drain(..) {
                        if item.seq >= target_end {
                            break;
                        }
                        if item.seq >= target_start {
                            if window.len() >= cap {
                                window.pop_front();
                            }
                            window.push_back(item);
                        }
                    }
                }
                Ok(BoundedLine::Oversized(_)) => continue,
                Ok(BoundedLine::Eof | BoundedLine::Incomplete) | Err(_) => break,
            }
        }
        Some(window.into_iter().collect())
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
    }

    fn slice(&self, before_seq: Option<u64>, limit: Option<u32>) -> (Vec<AgentItem>, bool) {
        let cap = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize;
        let end = match before_seq {
            Some(seq) => self.items.partition_point(|item| item.seq < seq),
            None => self.items.len(),
        };
        let start = end.saturating_sub(cap);
        let items: Vec<AgentItem> = self.items.range(start..end).cloned().collect();
        let has_more = match items.first() {
            Some(first) => first.seq > 1,
            None => before_seq.is_some_and(|bs| bs > 1) && self.next_seq > 0,
        };
        (items, has_more)
    }

    /// Incrementally read newly appended complete JSONL lines.
    /// Returns `(truncated_or_replaced_and_reset, newly_parsed_items)`.
    fn poll(&mut self, cwd: Option<&str>) -> (bool, Vec<AgentItem>) {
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
            match read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES) {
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
                    self.consume_line(&source.agent_kind, &line, cwd, &mut added);
                }
                Ok(BoundedLine::Oversized(skipped)) => {
                    self.offset += skipped;
                }
                Ok(BoundedLine::Eof | BoundedLine::Incomplete) | Err(_) => break,
            }
        }
        (did_reset, added)
    }

    fn push_kind(
        &mut self,
        timestamp_ms: Option<u64>,
        kind: AgentItemKind,
        added: &mut Vec<AgentItem>,
    ) {
        self.next_seq += 1;
        let item = AgentItem {
            seq: self.next_seq,
            timestamp_ms,
            kind,
        };
        if self.items.len() >= self.max_stored_items {
            self.items.pop_front();
        }
        self.items.push_back(item.clone());
        added.push(item);
    }

    fn consume_line(
        &mut self,
        kind: &str,
        line: &[u8],
        cwd: Option<&str>,
        added: &mut Vec<AgentItem>,
    ) {
        let Ok(val) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        match kind {
            "claude" => self.parse_claude(&val, cwd, added),
            "pi" => self.parse_pi(&val, cwd, added),
            "codex" => self.parse_codex(&val, cwd, added),
            "agy" => self.parse_agy(&val, cwd, added),
            "opencode" => self.parse_opencode(&val, cwd, added),
            _ => self.parse_claude(&val, cwd, added),
        }
    }

    fn parse_claude(&mut self, val: &Value, cwd: Option<&str>, added: &mut Vec<AgentItem>) {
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
                            let (text, _) = truncate_str(&clean, MAX_TEXT_BYTES);
                            self.push_kind(ts, AgentItemKind::User { text }, added);
                        }
                    }
                    Value::Array(blocks) => {
                        for block in blocks {
                            let Some(btype) = block.get("type").and_then(Value::as_str) else {
                                continue;
                            };
                            match btype {
                                "text" => {
                                    if let Some(t) = block.get("text").and_then(Value::as_str)
                                        && let Some(clean) = clean_user_prompt(t)
                                    {
                                        let (text, _) = truncate_str(&clean, MAX_TEXT_BYTES);
                                        self.push_kind(ts, AgentItemKind::User { text }, added);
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
                                    let raw = extract_tool_result_text(block.get("content"));
                                    let (output, truncated) =
                                        truncate_str(raw.trim(), MAX_RESULT_BYTES);
                                    let name = self.tool_names.get(&call_id).cloned();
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
                                }
                                _ => {}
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
                                    self.push_kind(ts, AgentItemKind::Assistant { text }, added);
                                }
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
                            self.record_tool_name(&call_id, &name);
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
            }
            _ => {}
        }
    }

    fn parse_pi(&mut self, val: &Value, cwd: Option<&str>, added: &mut Vec<AgentItem>) {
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
                let text = extract_content_text(msg.get("content"));
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                    self.push_kind(ts, AgentItemKind::User { text }, added);
                }
            }
            "assistant" => {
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
                                        self.push_kind(
                                            ts,
                                            AgentItemKind::Assistant { text },
                                            added,
                                        );
                                    }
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
                                self.record_tool_name(&call_id, &name);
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
                    .or_else(|| self.tool_names.get(&call_id).cloned());
                let is_error = msg
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let raw = extract_content_text(msg.get("content"));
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
            }
            _ => {}
        }
    }

    fn parse_codex(&mut self, val: &Value, cwd: Option<&str>, added: &mut Vec<AgentItem>) {
        let Some(rec_type) = val.get("type").and_then(Value::as_str) else {
            return;
        };
        let Some(payload) = val.get("payload") else {
            return;
        };
        let ts = parse_timestamp_ms(val.get("timestamp"));

        match rec_type {
            "response_item" => {
                let Some(ptype) = payload.get("type").and_then(Value::as_str) else {
                    return;
                };
                match ptype {
                    "message" => {
                        let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
                        let text = extract_content_text(payload.get("content"));
                        match role {
                            "user" => {
                                if let Some(clean) = clean_codex_user_text(&text) {
                                    let (text, _) = truncate_str(&clean, MAX_TEXT_BYTES);
                                    self.push_kind(ts, AgentItemKind::User { text }, added);
                                }
                            }
                            "assistant" => {
                                let trimmed = text.trim();
                                if !trimmed.is_empty() {
                                    self.codex_saw_response_assistant = true;
                                    let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                                    self.push_kind(ts, AgentItemKind::Assistant { text }, added);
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
                        self.record_tool_name(&call_id, &name);
                        let raw_args = payload.get("arguments").or_else(|| payload.get("input"));
                        let parsed_args = match raw_args {
                            Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                                .unwrap_or_else(|_| Value::String(s.clone())),
                            Some(other) => other.clone(),
                            None => Value::Null,
                        };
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
                        let name = self.tool_names.get(&call_id).cloned();
                        let raw = extract_tool_result_text(payload.get("output"));
                        let (output, truncated) = truncate_str(raw.trim(), MAX_RESULT_BYTES);
                        self.push_kind(
                            ts,
                            AgentItemKind::ToolResult {
                                call_id,
                                name,
                                output,
                                is_error: false,
                                truncated,
                            },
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
                    "agent_message" if !self.codex_saw_response_assistant => {
                        if let Some(msg) = payload.get("message").and_then(Value::as_str) {
                            let trimmed = msg.trim();
                            if !trimmed.is_empty() {
                                let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                                self.push_kind(ts, AgentItemKind::Assistant { text }, added);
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

    fn parse_agy(&mut self, val: &Value, cwd: Option<&str>, added: &mut Vec<AgentItem>) {
        let Some(rec_type) = val.get("type").and_then(Value::as_str) else {
            return;
        };
        let ts = parse_timestamp_ms(val.get("created_at"));
        match rec_type {
            "USER_INPUT" => {
                self.agy_pending_calls.clear();
                if let Some(content) = val.get("content").and_then(Value::as_str)
                    && let Some(clean) = clean_agy_user_input(content)
                {
                    let (text, _) = truncate_str(&clean, MAX_TEXT_BYTES);
                    self.push_kind(ts, AgentItemKind::User { text }, added);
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
                if let Some(content) = val.get("content").and_then(Value::as_str) {
                    let trimmed = content.trim();
                    if !trimmed.is_empty() {
                        let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                        self.push_kind(ts, AgentItemKind::Assistant { text }, added);
                    }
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

    fn parse_opencode(&mut self, val: &Value, cwd: Option<&str>, added: &mut Vec<AgentItem>) {
        if let Some(rec_type) = val.get("type").and_then(Value::as_str) {
            let ts = parse_timestamp_ms(val.get("timestamp"));
            match rec_type {
                "opencode.part" => {
                    let role = val.get("role").and_then(Value::as_str).unwrap_or("assistant");
                    let part_type = val
                        .get("partType")
                        .and_then(Value::as_str)
                        .unwrap_or("text");
                    let trimmed = val.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    if trimmed.is_empty() {
                        return;
                    }
                    match (role, part_type) {
                        ("user", "text") => {
                            let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                            self.push_kind(ts, AgentItemKind::User { text }, added);
                        }
                        (_, "reasoning" | "thinking") => {
                            let (text, _) = truncate_str(trimmed, MAX_THINKING_BYTES);
                            self.push_kind(ts, AgentItemKind::Thinking { text }, added);
                        }
                        (_, "text") => {
                            let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                            self.push_kind(ts, AgentItemKind::Assistant { text }, added);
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
                    self.record_tool_name(&call_id, &name);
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
                        .or_else(|| self.tool_names.get(&call_id).cloned());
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
                "text" | "reasoning" | "tool" => {
                    let role = val.get("role").and_then(Value::as_str).unwrap_or("assistant");
                    self.parse_opencode_raw_part(val, role, ts, cwd, added);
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
            for part in parts {
                self.parse_opencode_raw_part(part, role, msg_ts, cwd, added);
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

    fn parse_opencode_raw_part(
        &mut self,
        part: &Value,
        role: &str,
        fallback_ts: Option<u64>,
        cwd: Option<&str>,
        added: &mut Vec<AgentItem>,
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
                let (text, _) = truncate_str(trimmed, MAX_TEXT_BYTES);
                if role == "user" {
                    self.push_kind(ts, AgentItemKind::User { text }, added);
                } else {
                    self.push_kind(ts, AgentItemKind::Assistant { text }, added);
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
                    self.record_tool_name(&call_id, &name);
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
        "edit" | "edit_file" | "multiedit" => {
            let path = str_field(&["file_path", "filePath", "path", "Path"])
                .map(|p| short_path(p, cwd))
                .unwrap_or_default();
            let old = input
                .get("old_string")
                .or_else(|| input.get("oldString"))
                .or_else(|| input.get("Target"))
                .and_then(Value::as_str);
            let new = input
                .get("new_string")
                .or_else(|| input.get("newString"))
                .or_else(|| input.get("Replacement"))
                .and_then(Value::as_str);
            if let (Some(old), Some(new)) = (old, new) {
                let diff = format_edit_diff(old, new);
                let (detail, _) = truncate_str(&diff, MAX_DETAIL_BYTES);
                return (path, Some(detail), true);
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
        "write" | "write_file" => {
            if let Some(path) = str_field(&["file_path", "filePath", "path", "Path"]) {
                let summary = short_path(path, cwd);
                let detail = str_field(&["content", "Content"])
                    .map(|c| truncate_str(c, MAX_DETAIL_BYTES).0);
                return (summary, detail, false);
            }
        }
        "read" | "read_file" => {
            if let Some(path) = str_field(&["file_path", "filePath", "path", "Path"]) {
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

fn format_edit_diff(old: &str, new: &str) -> String {
    let mut out = String::new();
    for line in old.lines() {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in new.lines() {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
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
        assert_eq!(stream.items.front().unwrap().seq, 18);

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
        let mut stream = AgentStream::with_limits(1, 1);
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
}
