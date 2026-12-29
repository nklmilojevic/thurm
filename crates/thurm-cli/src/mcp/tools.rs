//! Typed MCP tool definitions, strict JSON Schema validation, SGR 8 sanitization,
//! and scope-enforced daemon dispatch for `thurm mcp`.

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use thurm_client::{Client, ClientError};
use thurm_proto::ext::method;
use thurm_proto::{
    AgentStatus, CAP_EXT, CAP_GIT_DIFF, CAP_GIT_DIFF_SCOPES, CAP_PORTS, CAP_TODO, CAP_UNDO_CLOSE,
    CaptureOpts, CreatePane, GitDiffScope, LAYOUT_NO_WINDOW, MAX_UNDOABLE_FOR_SECS, PaneId,
    Request, Response, SplitDir, TODO_MAX_ITEMS, TODO_MAX_NAME_BYTES, TODO_MAX_TEXT_BYTES,
    TODO_MAX_TITLE_BYTES, TodoGroup, TodoOp, TodoStatus, UI_TOO_OLD, UiCommand, WaitCondition,
    WaitOutcome,
};

use super::scope::{
    AuthorizedScope, MAX_BROWSER_URL_BYTES, ScopeError, ScopeMode, fetch_layout, fetch_live_panes,
    local_pane_workspace, validate_browser_url,
};

const MAX_CAPTURE_BYTES_DEFAULT: usize = 131_072;
const MAX_CAPTURE_BYTES_LIMIT: usize = 524_288;
const MIN_CAPTURE_BYTES_LIMIT: usize = 1024;
const MAX_SEND_TEXT_BYTES: usize = 1_048_576;
const MAX_SEND_KEYS: usize = 256;
const MAX_WAIT_TIMEOUT_SECS: f64 = 1800.0;
const MIN_WAIT_TIMEOUT_SECS: f64 = 0.1;
const MAX_WAIT_IDLE_MS: u64 = 300_000;
const MIN_WAIT_IDLE_MS: u64 = 50;
const MAX_WAIT_REGEX_BYTES: usize = 4096;
const MAX_SPLIT_ARGS: usize = 256;
const MAX_SPLIT_CMD_BYTES: usize = 65_536;
const MAX_SPLIT_CWD_BYTES: usize = 4096;
const MAX_TODO_MARKDOWN_BYTES: usize = 1_048_576;
const MAX_DIFF_COMMITS_LIMIT: u32 = 50;

/// Errors returned by [`call_tool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolCallError {
    /// Schema, type, range, or missing-anchor-pane violation -> JSON-RPC `-32602`.
    InvalidParams(String),
    /// Authorization or runtime/daemon failure -> MCP `isError: true` envelope.
    Runtime {
        code: &'static str,
        message: String,
    },
}

impl ToolCallError {
    fn runtime(code: &'static str, message: impl Into<String>) -> Self {
        Self::Runtime {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn error_payload(&self) -> Value {
        match self {
            Self::InvalidParams(msg) => json!({
                "error": {
                    "code": "INVALID_PARAMS",
                    "message": msg,
                }
            }),
            Self::Runtime { code, message } => json!({
                "error": {
                    "code": code,
                    "message": message,
                }
            }),
        }
    }
}

impl From<ScopeError> for ToolCallError {
    fn from(err: ScopeError) -> Self {
        match err {
            ScopeError::InvalidParams(msg) => Self::InvalidParams(msg),
            ScopeError::ForbiddenWorkspace(msg) => Self::runtime("FORBIDDEN_WORKSPACE", msg),
            ScopeError::PaneNotFound(pane) => {
                Self::runtime("PANE_NOT_FOUND", format!("pane {pane} not found"))
            }
            ScopeError::InvalidState(msg) => Self::runtime("INVALID_STATE", msg),
            ScopeError::DaemonError(msg) => Self::runtime("DAEMON_ERROR", msg),
        }
    }
}

impl From<ClientError> for ToolCallError {
    fn from(err: ClientError) -> Self {
        Self::runtime("DAEMON_ERROR", err.to_string())
    }
}

/// Returns the MCP `tools/list` definitions for all 16 typed tools.
pub(crate) fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "panes_list",
            "description": "List terminal panes visible within the authorized MCP scope.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "only_agents": { "type": "boolean", "description": "Only return panes with a detected coding agent." },
                    "include_exited": { "type": "boolean", "description": "Include held panes whose process has exited." }
                }
            }
        }),
        json!({
            "name": "pane_info",
            "description": "Return detailed metadata, terminal modes, focus, and workspace info for an authorized pane.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Target pane ID (defaults to session anchor pane when active)." }
                }
            }
        }),
        json!({
            "name": "pane_split",
            "description": "Create a new pane and split an authorized pane in the Thurm layout.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Target pane ID to split (defaults to session anchor pane)." },
                    "dir": { "type": "string", "enum": ["right", "down", "left", "up"], "description": "Split direction (default: right)." },
                    "command": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": MAX_SPLIT_ARGS,
                        "description": "Command argv array (program + args); defaults to login shell when omitted."
                    },
                    "cwd": { "type": "string", "maxLength": MAX_SPLIT_CWD_BYTES, "description": "Working directory for the new pane." },
                    "size_percent": { "type": "integer", "minimum": 1, "maximum": 99, "description": "New pane's percentage share of the split (1-99)." },
                    "hold": { "type": "boolean", "description": "Keep the pane open after its command exits (default: false)." },
                    "background": { "type": "boolean", "description": "Keep focus where it is instead of focusing the new pane (default: true)." }
                }
            }
        }),
        json!({
            "name": "pane_close",
            "description": "Close an authorized pane, optionally keeping it in undo-close quarantine.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["pane"],
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Authorized pane ID to close." },
                    "undoable_secs": { "type": "integer", "minimum": 1, "maximum": MAX_UNDOABLE_FOR_SECS, "description": "Optional quarantine TTL in seconds (1-600) for undo-close." }
                }
            }
        }),
        json!({
            "name": "pane_send",
            "description": "Send literal text or tmux-style key names to an authorized pane.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Target pane ID (defaults to session anchor pane)." },
                    "text": { "type": "string", "maxLength": MAX_SEND_TEXT_BYTES, "description": "Text to type or paste into the pane (mutually exclusive with keys)." },
                    "keys": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": MAX_SEND_KEYS,
                        "description": "Key names such as Enter, C-c, Up, Escape (mutually exclusive with text)."
                    },
                    "enter": { "type": "boolean", "description": "Append Enter (CR) after sending text (default: true)." },
                    "paste": { "type": "boolean", "description": "Send text using bracketed paste (default: false)." }
                }
            }
        }),
        json!({
            "name": "pane_wait",
            "description": "Wait for a condition on an authorized pane (idle, prompt, exit, regex match, or agent state).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Target pane ID (defaults to session anchor pane)." },
                    "condition": {
                        "type": "string",
                        "enum": ["idle", "prompt", "exit", "match", "agent_free", "agent_done", "agent_waiting"],
                        "description": "Condition to wait for (default: idle)."
                    },
                    "idle_ms": { "type": "integer", "minimum": MIN_WAIT_IDLE_MS, "maximum": MAX_WAIT_IDLE_MS, "description": "Quiet period in milliseconds for idle condition (default: 1000)." },
                    "match_regex": { "type": "string", "maxLength": MAX_WAIT_REGEX_BYTES, "description": "Regular expression to match against the screen (required iff condition == match)." },
                    "timeout_secs": { "type": "number", "minimum": MIN_WAIT_TIMEOUT_SECS, "maximum": MAX_WAIT_TIMEOUT_SECS, "description": "Bounded wait timeout in seconds (default: 30.0)." }
                }
            }
        }),
        json!({
            "name": "pane_capture",
            "description": "Capture screen or scrollback text from an authorized pane (with SGR 8 concealed text blanked).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Target pane ID (defaults to session anchor pane)." },
                    "lines": { "type": "integer", "minimum": 1, "maximum": 50_000, "description": "Capture only the last N lines (screen + scrollback)." },
                    "scrollback": { "type": "boolean", "description": "Include full scrollback history (default: false)." },
                    "ansi": { "type": "boolean", "description": "Preserve ANSI SGR escape sequences (concealed SGR 8 text is still blanked; default: false)." },
                    "max_bytes": { "type": "integer", "minimum": MIN_CAPTURE_BYTES_LIMIT, "maximum": MAX_CAPTURE_BYTES_LIMIT, "description": "Maximum UTF-8 byte length of returned text (default: 131072, max: 524288)." }
                }
            }
        }),
        json!({
            "name": "todo_lists",
            "description": "List non-empty todo checklists visible within the authorized MCP scope.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }
        }),
        json!({
            "name": "todo_get",
            "description": "Fetch an authorized pane's todo checklist or an allowed shared named checklist.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Pane ID (mutually exclusive with list; defaults to anchor pane)." },
                    "list": { "type": "string", "minLength": 1, "maxLength": TODO_MAX_NAME_BYTES, "description": "Shared named checklist key (mutually exclusive with pane)." }
                }
            }
        }),
        json!({
            "name": "todo_set",
            "description": "Replace an authorized todo checklist from Markdown or structured groups.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Pane ID (mutually exclusive with list; defaults to anchor pane)." },
                    "list": { "type": "string", "minLength": 1, "maxLength": TODO_MAX_NAME_BYTES, "description": "Shared named checklist key (mutually exclusive with pane)." },
                    "markdown": { "type": "string", "maxLength": MAX_TODO_MARKDOWN_BYTES, "description": "Checklist in Markdown format (mutually exclusive with groups)." },
                    "groups": {
                        "type": "array",
                        "maxItems": thurm_proto::TODO_MAX_GROUPS,
                        "description": "Structured todo groups (mutually exclusive with markdown).",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "title": { "type": "string", "maxLength": TODO_MAX_TITLE_BYTES },
                                "progress": { "type": ["number", "null"], "minimum": 0.0, "maximum": 1.0 },
                                "items": {
                                    "type": "array",
                                    "maxItems": TODO_MAX_ITEMS,
                                    "items": {
                                        "type": "object",
                                        "additionalProperties": false,
                                        "required": ["text"],
                                        "properties": {
                                            "id": { "type": "integer", "minimum": 0 },
                                            "text": { "type": "string", "minLength": 1, "maxLength": TODO_MAX_TEXT_BYTES },
                                            "status": { "type": "string", "enum": ["pending", "active", "done"] }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }),
        json!({
            "name": "todo_mutate",
            "description": "Apply an atomic mutation operation to an authorized todo checklist.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["op"],
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Pane ID (mutually exclusive with list; defaults to anchor pane)." },
                    "list": { "type": "string", "minLength": 1, "maxLength": TODO_MAX_NAME_BYTES, "description": "Shared named checklist key (mutually exclusive with pane)." },
                    "op": {
                        "type": "string",
                        "enum": [
                            "add_group",
                            "add_item",
                            "set_status",
                            "toggle_item",
                            "next",
                            "edit_item",
                            "remove_items",
                            "set_group_progress",
                            "rename_group",
                            "remove_group"
                        ],
                        "description": "Mutation operation to apply."
                    },
                    "title": { "type": "string", "maxLength": TODO_MAX_TITLE_BYTES },
                    "group": { "type": "string", "maxLength": TODO_MAX_TITLE_BYTES },
                    "text": { "type": "string", "maxLength": TODO_MAX_TEXT_BYTES },
                    "id": { "type": "integer", "minimum": 1 },
                    "ids": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 1 },
                        "maxItems": TODO_MAX_ITEMS
                    },
                    "status": { "type": "string", "enum": ["pending", "active", "done"] },
                    "progress": { "type": ["number", "null"], "minimum": 0.0, "maximum": 1.0 }
                }
            }
        }),
        json!({
            "name": "todo_clear",
            "description": "Clear (delete) an authorized todo checklist.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Pane ID (mutually exclusive with list; defaults to anchor pane)." },
                    "list": { "type": "string", "minLength": 1, "maxLength": TODO_MAX_NAME_BYTES, "description": "Shared named checklist key (mutually exclusive with pane)." }
                }
            }
        }),
        json!({
            "name": "diff_get",
            "description": "Inspect scoped git diff for an authorized pane's working directory.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Target pane ID (defaults to session anchor pane)." },
                    "scope": { "type": "string", "enum": ["working", "staged", "unstaged", "commit"], "description": "Diff scope (default: working)." },
                    "rev": { "type": "string", "maxLength": thurm_proto::MAX_COMMIT_REF_BYTES, "description": "Commit ref when scope == commit (defaults to HEAD)." },
                    "stat_only": { "type": "boolean", "description": "Omit unified diff patches and return file +/- stats only (default: false)." }
                }
            }
        }),
        json!({
            "name": "diff_commits",
            "description": "List recent git commits in an authorized pane's repository.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Target pane ID (defaults to session anchor pane)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_DIFF_COMMITS_LIMIT, "description": "Maximum number of commits to return (1-50, default: 20)." }
                }
            }
        }),
        json!({
            "name": "ports_list",
            "description": "List listening TCP ports for an authorized pane or all authorized panes.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Optional authorized pane ID; when omitted, filters all panes by scope." }
                }
            }
        }),
        json!({
            "name": "browser_open",
            "description": "Open an http:// or https:// URL in the Thurm app associated with an authorized pane.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["url"],
                "properties": {
                    "pane": { "type": "integer", "minimum": 0, "description": "Target pane ID (defaults to session anchor pane)." },
                    "url": { "type": "string", "maxLength": MAX_BROWSER_URL_BYTES, "description": "HTTP or HTTPS URL with non-empty host." },
                    "leaf": { "type": "boolean", "description": "Prefer Thurm's built-in Leaf browser panel when available (default: false)." }
                }
            }
        }),
    ]
}

/// Dispatches a typed MCP tool call after strict validation and scope authorization.
pub(crate) fn call_tool(
    client: &Client,
    scope: &AuthorizedScope,
    name: &str,
    arguments: Value,
) -> Result<Value, ToolCallError> {
    let args = expect_object(arguments)?;
    match name {
        "panes_list" => handle_panes_list(client, scope, &args),
        "pane_info" => handle_pane_info(client, scope, &args),
        "pane_split" => handle_pane_split(client, scope, &args),
        "pane_close" => handle_pane_close(client, scope, &args),
        "pane_send" => handle_pane_send(client, scope, &args),
        "pane_wait" => handle_pane_wait(client, scope, &args),
        "pane_capture" => handle_pane_capture(client, scope, &args),
        "todo_lists" => handle_todo_lists(client, scope, &args),
        "todo_get" => handle_todo_get(client, scope, &args),
        "todo_set" => handle_todo_set(client, scope, &args),
        "todo_mutate" => handle_todo_mutate(client, scope, &args),
        "todo_clear" => handle_todo_clear(client, scope, &args),
        "diff_get" => handle_diff_get(client, scope, &args),
        "diff_commits" => handle_diff_commits(client, scope, &args),
        "ports_list" => handle_ports_list(client, scope, &args),
        "browser_open" => handle_browser_open(client, scope, &args),
        other => Err(ToolCallError::InvalidParams(format!(
            "unknown tool {other:?}"
        ))),
    }
}

fn handle_panes_list(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["only_agents", "include_exited"])?;
    let only_agents = opt_bool(args, "only_agents")?.unwrap_or(false);
    let include_exited = opt_bool(args, "include_exited")?.unwrap_or(false);

    let panes = match client.request(Request::ListPanes)? {
        Response::Panes(p) => p,
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected ListPanes response: {other:?}"),
            ));
        }
    };
    let layout = fetch_layout(client)?;
    let live_panes: HashSet<PaneId> = panes.iter().map(|p| p.id).collect();
    let focused_panes: HashSet<PaneId> = match client.request(Request::FocusHistory) {
        Ok(Response::FocusHistory(h)) => h
            .into_iter()
            .filter(|r| r.focused)
            .map(|r| r.pane)
            .collect(),
        _ => HashSet::new(),
    };

    let mut out = Vec::new();
    for p in panes {
        if !scope.is_pane_allowed(p.id, &live_panes, layout.as_ref()) {
            continue;
        }
        if !include_exited && !p.alive {
            continue;
        }
        if only_agents && p.agent.is_none() {
            continue;
        }
        let mut entry = crate::pane_json(&p);
        entry["focused"] = json!(focused_panes.contains(&p.id));
        if let Some((ws_id, ws_name)) = layout.as_ref().and_then(|l| local_pane_workspace(l, p.id))
        {
            entry["workspace_id"] = json!(ws_id);
            entry["workspace_name"] = json!(ws_name);
        }
        out.push(entry);
    }

    Ok(json!({
        "scope": scope.describe_json(),
        "panes": out,
    }))
}

fn handle_pane_info(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["pane"])?;
    let pane = scope.resolve_target_pane(opt_u64(args, "pane", 0, u64::MAX)?)?;
    scope.authorize_pane(client, pane)?;

    let info_resp = match client.request(Request::PaneInfo { pane })? {
        Response::PaneInfo(p) => p,
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected PaneInfo response: {other:?}"),
            ));
        }
    };

    let mut info = crate::pane_json(&info_resp);
    if let Ok(Response::PaneModes(m)) = client.request(Request::PaneModes { pane }) {
        info["alt_screen"] = json!(m.alt_screen);
        info["mouse"] = json!(m.mouse);
        info["bracketed_paste"] = json!(m.bracketed_paste);
        info["focus_reports"] = json!(m.focus_reports);
    }
    if let Ok(Response::FocusHistory(h)) = client.request(Request::FocusHistory) {
        info["focused"] = json!(h.iter().any(|r| r.pane == pane && r.focused));
    }
    let layout = fetch_layout(client)?;
    let ws = layout.as_ref().and_then(|l| local_pane_workspace(l, pane));
    info["workspace_id"] = json!(ws.as_ref().map(|(id, _)| *id));
    info["workspace_name"] = json!(ws.map(|(_, name)| name));

    Ok(info)
}

fn handle_pane_split(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(
        args,
        &[
            "pane",
            "dir",
            "command",
            "cwd",
            "size_percent",
            "hold",
            "background",
        ],
    )?;

    let target = scope.resolve_target_pane(opt_u64(args, "pane", 0, u64::MAX)?)?;
    let dir = match opt_string(args, "dir", 16)?.as_deref() {
        None | Some("right") => SplitDir::Right,
        Some("down") => SplitDir::Down,
        Some("left") => SplitDir::Left,
        Some("up") => SplitDir::Up,
        Some(other) => {
            return Err(ToolCallError::InvalidParams(format!(
                "invalid 'dir' {other:?}; expected one of right, down, left, up"
            )));
        }
    };

    let command = if let Some(cmd) = opt_string_array(args, "command", 1, MAX_SPLIT_ARGS)? {
        if cmd[0].is_empty() {
            return Err(ToolCallError::InvalidParams(
                "'command[0]' cannot be empty".into(),
            ));
        }
        let mut total_bytes: usize = 0;
        for arg in &cmd {
            if arg.contains('\0') {
                return Err(ToolCallError::InvalidParams(
                    "'command' arguments must not contain NUL bytes".into(),
                ));
            }
            total_bytes = total_bytes.saturating_add(arg.len());
            if total_bytes > MAX_SPLIT_CMD_BYTES {
                return Err(ToolCallError::InvalidParams(format!(
                    "'command' exceeds maximum total size of {MAX_SPLIT_CMD_BYTES} bytes"
                )));
            }
        }
        Some(cmd)
    } else {
        None
    };

    let cwd = if let Some(cwd) = opt_string(args, "cwd", MAX_SPLIT_CWD_BYTES)? {
        if cwd.chars().any(|c| c == '\0' || c.is_control()) {
            return Err(ToolCallError::InvalidParams(
                "'cwd' must not contain NUL or control characters".into(),
            ));
        }
        Some(cwd)
    } else {
        None
    };

    let size_percent = opt_u64(args, "size_percent", 1, 99)?.map(|n| n as u8);
    let hold = opt_bool(args, "hold")?.unwrap_or(false);
    let background = opt_bool(args, "background")?.unwrap_or(true);

    // Authorize target pane BEFORE creating any child pane.
    scope.authorize_pane(client, target)?;

    let size = crate::pane_info(client, target)
        .map(|i| i.size)
        .unwrap_or_default();

    let new_pane = match client.request(Request::CreatePane(CreatePane {
        command,
        cwd,
        env: Vec::new(),
        size,
        agent_preset: None,
        inherit_cwd_from: Some(target),
        hold,
        fork_from: None,
    }))? {
        Response::PaneCreated { pane } => pane,
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected CreatePane response: {other:?}"),
            ));
        }
    };

    scope.register_session_pane(new_pane);

    let open_res = client.request(Request::Ui(UiCommand::Open {
        pane: new_pane,
        split: Some(dir),
        target: Some(target),
        new_window: false,
        percent: size_percent,
        background,
    }));

    let (shown, warning) = match open_res {
        Ok(_) => (true, None),
        Err(ClientError::Daemon(ref e)) if e == UI_TOO_OLD => {
            let fallback_res = client.request(Request::Ui(UiCommand::Split {
                target: Some(target),
                pane: new_pane,
                dir,
            }));
            match fallback_res {
                Ok(_) => (true, None),
                Err(ClientError::Daemon(ref e2)) if e2 == LAYOUT_NO_WINDOW => {
                    (false, Some(e2.clone()))
                }
                Err(e2) => {
                    let _ = client.request(Request::ClosePane { pane: new_pane });
                    scope.evict_session_pane(new_pane);
                    return Err(ToolCallError::runtime("DAEMON_ERROR", e2.to_string()));
                }
            }
        }
        Err(ClientError::Daemon(ref e)) if e == LAYOUT_NO_WINDOW => (false, Some(e.clone())),
        Err(e) => {
            let _ = client.request(Request::ClosePane { pane: new_pane });
            scope.evict_session_pane(new_pane);
            return Err(ToolCallError::runtime("DAEMON_ERROR", e.to_string()));
        }
    };

    let mut out = json!({
        "pane": new_pane,
        "target": target,
        "shown": shown,
    });
    if let Some(w) = warning {
        out["warning"] = json!(w);
    }
    Ok(out)
}

fn handle_pane_close(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["pane", "undoable_secs"])?;
    let pane = req_u64(args, "pane", 0, u64::MAX)?;
    let undoable_secs =
        opt_u64(args, "undoable_secs", 1, u64::from(MAX_UNDOABLE_FOR_SECS))?.map(|v| v as u32);

    let supports_undo = client.has_capability(CAP_UNDO_CLOSE);
    if undoable_secs.is_some() && !supports_undo {
        return Err(ToolCallError::runtime(
            "CAPABILITY_UNSUPPORTED",
            "daemon does not support undoable close (missing undo_close capability)",
        ));
    }

    scope.authorize_pane(client, pane)?;

    let requests = crate::build_close_requests(&[pane], undoable_secs, supports_undo)
        .map_err(ToolCallError::InvalidParams)?;
    for req in requests {
        client.request(req)?;
    }

    scope.evict_session_pane(pane);

    let mut out = json!({
        "pane": pane,
        "closed": true,
    });
    if let Some(secs) = undoable_secs {
        out["undoable_secs"] = json!(secs);
    }
    Ok(out)
}

fn handle_pane_send(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["pane", "text", "keys", "enter", "paste"])?;
    let pane = scope.resolve_target_pane(opt_u64(args, "pane", 0, u64::MAX)?)?;
    let text = opt_string(args, "text", MAX_SEND_TEXT_BYTES)?;
    let keys = opt_string_array(args, "keys", 1, MAX_SEND_KEYS)?;
    let enter = opt_bool(args, "enter")?;
    let paste = opt_bool(args, "paste")?;

    match (text, keys) {
        (Some(_), Some(_)) => Err(ToolCallError::InvalidParams(
            "'text' and 'keys' are mutually exclusive".into(),
        )),
        (None, None) => Err(ToolCallError::InvalidParams(
            "one of 'text' or 'keys' is required".into(),
        )),
        (Some(text), None) => {
            let enter = enter.unwrap_or(true);
            let paste = paste.unwrap_or(false);
            scope.authorize_pane(client, pane)?;

            let typed = !text.is_empty();
            let mut bytes_sent = text.len();
            if paste {
                client.request(Request::Paste { pane, text })?;
            } else if typed {
                client.request(Request::Input {
                    pane,
                    data: text.into_bytes(),
                })?;
            }
            if enter {
                if typed {
                    std::thread::sleep(crate::SEND_ENTER_DELAY);
                }
                client.request(Request::Input {
                    pane,
                    data: b"\r".to_vec(),
                })?;
                bytes_sent += 1;
            }
            Ok(json!({
                "pane": pane,
                "bytes_sent": bytes_sent,
            }))
        }
        (None, Some(keys)) => {
            if enter.is_some() || paste.is_some() {
                return Err(ToolCallError::InvalidParams(
                    "'enter' and 'paste' are only valid with 'text'".into(),
                ));
            }
            let mut data = Vec::new();
            for k in &keys {
                let bytes = crate::key_bytes(k)
                    .ok_or_else(|| ToolCallError::InvalidParams(format!("unknown key {k:?}")))?;
                data.extend(bytes);
                if data.len() > MAX_SEND_TEXT_BYTES {
                    return Err(ToolCallError::InvalidParams(format!(
                        "encoded key bytes exceed {MAX_SEND_TEXT_BYTES} bytes"
                    )));
                }
            }
            scope.authorize_pane(client, pane)?;
            let bytes_sent = data.len();
            client.request(Request::Input { pane, data })?;
            Ok(json!({
                "pane": pane,
                "bytes_sent": bytes_sent,
            }))
        }
    }
}

fn handle_pane_wait(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(
        args,
        &["pane", "condition", "idle_ms", "match_regex", "timeout_secs"],
    )?;
    let pane = scope.resolve_target_pane(opt_u64(args, "pane", 0, u64::MAX)?)?;
    let condition = opt_string(args, "condition", 32)?;
    let condition_str = condition.as_deref().unwrap_or("idle");
    let idle_ms = opt_u64(args, "idle_ms", MIN_WAIT_IDLE_MS, MAX_WAIT_IDLE_MS)?;
    let match_regex = opt_string(args, "match_regex", MAX_WAIT_REGEX_BYTES)?;
    let timeout_secs =
        opt_f64(args, "timeout_secs", MIN_WAIT_TIMEOUT_SECS, MAX_WAIT_TIMEOUT_SECS)?
            .unwrap_or(30.0);

    if condition_str == "match" && match_regex.is_none() {
        return Err(ToolCallError::InvalidParams(
            "'match_regex' is required when condition == \"match\"".into(),
        ));
    }
    if condition_str != "match" && match_regex.is_some() {
        return Err(ToolCallError::InvalidParams(
            "'match_regex' is only valid when condition == \"match\"".into(),
        ));
    }

    let until = match condition_str {
        "idle" => WaitCondition::Idle {
            quiet_ms: idle_ms.unwrap_or(1000),
        },
        "prompt" => WaitCondition::Prompt,
        "exit" => WaitCondition::Exit,
        "match" => WaitCondition::Match {
            regex: match_regex.unwrap(),
        },
        "agent_free" => WaitCondition::AgentFree,
        "agent_done" => WaitCondition::AgentStatus(AgentStatus::Done),
        "agent_waiting" => WaitCondition::AgentStatus(AgentStatus::NeedsInput),
        other => {
            return Err(ToolCallError::InvalidParams(format!(
                "invalid 'condition' {other:?}"
            )));
        }
    };

    let timeout_ms = (timeout_secs * 1000.0).round() as u64;
    scope.authorize_pane(client, pane)?;

    let outcome = match client.request(Request::Wait {
        pane,
        until,
        timeout_ms: Some(timeout_ms),
    })? {
        Response::Wait(o) => o,
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected Wait response: {other:?}"),
            ));
        }
    };

    match outcome {
        WaitOutcome::Satisfied => Ok(json!({
            "pane": pane,
            "outcome": "satisfied",
        })),
        WaitOutcome::Timeout => Ok(json!({
            "pane": pane,
            "outcome": "timeout",
        })),
        WaitOutcome::Exited { code } => Ok(json!({
            "pane": pane,
            "outcome": "exited",
            "exit_code": code,
        })),
    }
}

fn handle_pane_capture(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["pane", "lines", "scrollback", "ansi", "max_bytes"])?;
    let pane = scope.resolve_target_pane(opt_u64(args, "pane", 0, u64::MAX)?)?;
    let lines = opt_u64(args, "lines", 1, 50_000)?.map(|v| v as u32);
    let scrollback = opt_bool(args, "scrollback")?.unwrap_or(false);
    let ansi = opt_bool(args, "ansi")?.unwrap_or(false);
    let max_bytes = opt_u64(
        args,
        "max_bytes",
        MIN_CAPTURE_BYTES_LIMIT as u64,
        MAX_CAPTURE_BYTES_LIMIT as u64,
    )?
    .map(|v| v as usize)
    .unwrap_or(MAX_CAPTURE_BYTES_DEFAULT);

    scope.authorize_pane(client, pane)?;

    let raw = match client.request(Request::Capture {
        pane,
        opts: CaptureOpts {
            lines,
            scrollback,
            ansi,
        },
    })? {
        Response::Text(t) => t,
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected Capture response: {other:?}"),
            ));
        }
    };

    let sanitized = if ansi {
        strip_sgr8_concealed(&raw)
    } else {
        raw
    };
    let (text, truncated, total_bytes) = truncate_utf8(&sanitized, max_bytes);

    Ok(json!({
        "pane": pane,
        "text": text,
        "truncated": truncated,
        "total_bytes": total_bytes,
    }))
}

fn handle_todo_lists(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &[])?;
    require_capability(client, CAP_TODO, "todo")?;

    let mut lists = match client.request(Request::TodoListAll)? {
        Response::TodoLists(l) => l,
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected TodoListAll response: {other:?}"),
            ));
        }
    };

    if !matches!(scope.mode, ScopeMode::AllWorkspaces) {
        let live_panes = fetch_live_panes(client)?;
        let layout = fetch_layout(client)?;
        lists.retain(|l| scope.is_todo_key_allowed(&l.list, &live_panes, layout.as_ref()));
    }

    Ok(json!({ "lists": lists }))
}

fn handle_todo_get(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["pane", "list"])?;
    let pane = opt_u64(args, "pane", 0, u64::MAX)?;
    let list = opt_string(args, "list", TODO_MAX_NAME_BYTES)?;
    let key = scope.resolve_todo_key(pane, list.as_deref())?;

    require_capability(client, CAP_TODO, "todo")?;
    scope.authorize_todo_key(client, &key)?;

    let list_val = match client.request(Request::TodoGet { list: key })? {
        Response::TodoList(l) => l,
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected TodoGet response: {other:?}"),
            ));
        }
    };

    Ok(json!({ "list": list_val }))
}

fn handle_todo_set(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["pane", "list", "markdown", "groups"])?;
    let pane = opt_u64(args, "pane", 0, u64::MAX)?;
    let list = opt_string(args, "list", TODO_MAX_NAME_BYTES)?;
    let markdown = opt_string(args, "markdown", MAX_TODO_MARKDOWN_BYTES)?;
    let groups_val = args.get("groups");
    let key = scope.resolve_todo_key(pane, list.as_deref())?;

    let (groups, next_id): (Vec<TodoGroup>, Option<u64>) = match (markdown, groups_val) {
        (Some(_), Some(_)) => {
            return Err(ToolCallError::InvalidParams(
                "'markdown' and 'groups' are mutually exclusive".into(),
            ));
        }
        (None, None) => {
            return Err(ToolCallError::InvalidParams(
                "one of 'markdown' or 'groups' is required".into(),
            ));
        }
        (Some(md), None) => {
            let parsed = thurm_proto::todo::parse_markdown(&md)
                .map_err(ToolCallError::InvalidParams)?;
            (parsed, None)
        }
        (None, Some(raw_groups)) => {
            validate_todo_groups_json(raw_groups)?;
            let wrapped = json!({ "groups": raw_groups }).to_string();
            crate::todo::parse_json_set(&wrapped).map_err(ToolCallError::InvalidParams)?
        }
    };

    require_capability(client, CAP_TODO, "todo")?;
    scope.authorize_todo_key(client, &key)?;

    let updated = match client.request(Request::TodoSet {
        list: key,
        groups,
        next_id,
    })? {
        Response::TodoList(l) => l,
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected TodoSet response: {other:?}"),
            ));
        }
    };

    Ok(json!({ "list": updated }))
}

fn validate_todo_groups_json(raw: &Value) -> Result<(), ToolCallError> {
    let arr = raw
        .as_array()
        .ok_or_else(|| ToolCallError::InvalidParams("'groups' must be an array".into()))?;
    if arr.len() > thurm_proto::TODO_MAX_GROUPS {
        return Err(ToolCallError::InvalidParams(format!(
            "'groups' exceeds maximum of {} groups",
            thurm_proto::TODO_MAX_GROUPS
        )));
    }
    let mut total_items = 0usize;
    for g in arr {
        let obj = g.as_object().ok_or_else(|| {
            ToolCallError::InvalidParams("each element of 'groups' must be an object".into())
        })?;
        reject_unknown_keys(obj, &["title", "progress", "items"])?;
        let _ = opt_string(obj, "title", TODO_MAX_TITLE_BYTES)?;
        if let Some(p_val) = obj.get("progress")
            && !p_val.is_null()
        {
            let p = p_val.as_f64().ok_or_else(|| {
                ToolCallError::InvalidParams(
                    "'progress' must be a number in 0.0..=1.0 or null".into(),
                )
            })?;
            if !p.is_finite() || !(0.0..=1.0).contains(&p) {
                return Err(ToolCallError::InvalidParams(
                    "'progress' must be finite and within 0.0..=1.0".into(),
                ));
            }
        }
        if let Some(items_val) = obj.get("items") {
            let items = items_val.as_array().ok_or_else(|| {
                ToolCallError::InvalidParams("'items' must be an array".into())
            })?;
            total_items = total_items.saturating_add(items.len());
            if total_items > TODO_MAX_ITEMS {
                return Err(ToolCallError::InvalidParams(format!(
                    "total todo items exceed maximum of {TODO_MAX_ITEMS}"
                )));
            }
            for it in items {
                let it_obj = it.as_object().ok_or_else(|| {
                    ToolCallError::InvalidParams("each todo item must be an object".into())
                })?;
                reject_unknown_keys(it_obj, &["id", "text", "status"])?;
                let _ = opt_u64(it_obj, "id", 0, u64::MAX)?;
                let text = req_string(it_obj, "text", TODO_MAX_TEXT_BYTES)?;
                if text.trim().is_empty() {
                    return Err(ToolCallError::InvalidParams(
                        "todo item 'text' cannot be empty".into(),
                    ));
                }
                if let Some(status) = opt_string(it_obj, "status", 32)? {
                    parse_strict_todo_status(&status)?;
                }
            }
        }
    }
    Ok(())
}

fn handle_todo_mutate(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(
        args,
        &[
            "pane", "list", "op", "title", "group", "text", "id", "ids", "status", "progress",
        ],
    )?;
    let pane = opt_u64(args, "pane", 0, u64::MAX)?;
    let list = opt_string(args, "list", TODO_MAX_NAME_BYTES)?;
    let op_name = req_string(args, "op", 32)?;
    let key = scope.resolve_todo_key(pane, list.as_deref())?;

    let op = match op_name.as_str() {
        "add_group" => {
            ensure_only_op_keys(args, &["title"])?;
            let title = req_string(args, "title", TODO_MAX_TITLE_BYTES)?;
            TodoOp::AddGroup { title }
        }
        "add_item" => {
            ensure_only_op_keys(args, &["group", "text"])?;
            let group = opt_string(args, "group", TODO_MAX_TITLE_BYTES)?;
            let text = req_string(args, "text", TODO_MAX_TEXT_BYTES)?;
            if text.trim().is_empty() {
                return Err(ToolCallError::InvalidParams(
                    "todo item 'text' cannot be empty".into(),
                ));
            }
            TodoOp::AddItem { group, text }
        }
        "set_status" => {
            ensure_only_op_keys(args, &["ids", "status"])?;
            let status_raw = req_string(args, "status", 32)?;
            let status = parse_strict_todo_status(&status_raw)?;
            let ids = opt_u64_array(args, "ids", TODO_MAX_ITEMS)?.unwrap_or_default();
            if ids.contains(&0) {
                return Err(ToolCallError::InvalidParams(
                    "'ids' entries must be >= 1".into(),
                ));
            }
            if ids.is_empty() && status != TodoStatus::Done {
                return Err(ToolCallError::InvalidParams(
                    "'ids' is required unless status == \"done\"".into(),
                ));
            }
            TodoOp::SetStatus { ids, status }
        }
        "toggle_item" => {
            ensure_only_op_keys(args, &["id"])?;
            let id = req_u64(args, "id", 1, u64::MAX)?;
            TodoOp::ToggleItem { id }
        }
        "next" => {
            ensure_only_op_keys(args, &[])?;
            TodoOp::Next
        }
        "edit_item" => {
            ensure_only_op_keys(args, &["id", "text"])?;
            let id = req_u64(args, "id", 1, u64::MAX)?;
            let text = req_string(args, "text", TODO_MAX_TEXT_BYTES)?;
            if text.trim().is_empty() {
                return Err(ToolCallError::InvalidParams(
                    "todo item 'text' cannot be empty".into(),
                ));
            }
            TodoOp::EditItem { id, text }
        }
        "remove_items" => {
            ensure_only_op_keys(args, &["ids"])?;
            let ids = opt_u64_array(args, "ids", TODO_MAX_ITEMS)?.ok_or_else(|| {
                ToolCallError::InvalidParams("'ids' is required for remove_items".into())
            })?;
            if ids.is_empty() {
                return Err(ToolCallError::InvalidParams(
                    "'ids' cannot be empty for remove_items".into(),
                ));
            }
            if ids.contains(&0) {
                return Err(ToolCallError::InvalidParams(
                    "'ids' entries must be >= 1".into(),
                ));
            }
            TodoOp::RemoveItems { ids }
        }
        "set_group_progress" => {
            ensure_only_op_keys(args, &["group", "progress"])?;
            let group = req_string(args, "group", TODO_MAX_TITLE_BYTES)?;
            if group.trim().is_empty() {
                return Err(ToolCallError::InvalidParams(
                    "'group' cannot be empty".into(),
                ));
            }
            let progress = parse_nullable_progress(args.get("progress"))?;
            TodoOp::SetGroupProgress { group, progress }
        }
        "rename_group" => {
            ensure_only_op_keys(args, &["group", "title"])?;
            let group = req_string(args, "group", TODO_MAX_TITLE_BYTES)?;
            if group.trim().is_empty() {
                return Err(ToolCallError::InvalidParams(
                    "'group' cannot be empty".into(),
                ));
            }
            let title = req_string(args, "title", TODO_MAX_TITLE_BYTES)?;
            TodoOp::RenameGroup { group, title }
        }
        "remove_group" => {
            ensure_only_op_keys(args, &["group"])?;
            let group = req_string(args, "group", TODO_MAX_TITLE_BYTES)?;
            if group.trim().is_empty() {
                return Err(ToolCallError::InvalidParams(
                    "'group' cannot be empty".into(),
                ));
            }
            TodoOp::RemoveGroup { group }
        }
        other => {
            return Err(ToolCallError::InvalidParams(format!(
                "invalid todo op {other:?}"
            )));
        }
    };

    require_capability(client, CAP_TODO, "todo")?;
    scope.authorize_todo_key(client, &key)?;

    let (list_val, added_id) = match client.request(Request::TodoMutate { list: key, op })? {
        Response::TodoMutated { list, added_id } => (list, added_id),
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected TodoMutate response: {other:?}"),
            ));
        }
    };

    let mut out = json!({ "list": list_val });
    if let Some(id) = added_id {
        out["added_id"] = json!(id);
    }
    Ok(out)
}

fn ensure_only_op_keys(
    args: &Map<String, Value>,
    allowed_op_keys: &[&str],
) -> Result<(), ToolCallError> {
    for k in args.keys() {
        if matches!(k.as_str(), "pane" | "list" | "op") {
            continue;
        }
        if !allowed_op_keys.contains(&k.as_str()) {
            return Err(ToolCallError::InvalidParams(format!(
                "parameter {k:?} is not valid for this 'op'"
            )));
        }
    }
    Ok(())
}

fn parse_strict_todo_status(raw: &str) -> Result<TodoStatus, ToolCallError> {
    match raw {
        "pending" => Ok(TodoStatus::Pending),
        "active" => Ok(TodoStatus::Active),
        "done" => Ok(TodoStatus::Done),
        other => Err(ToolCallError::InvalidParams(format!(
            "invalid status {other:?}; expected pending, active, or done"
        ))),
    }
}

fn parse_nullable_progress(val: Option<&Value>) -> Result<Option<f32>, ToolCallError> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let p = v.as_f64().ok_or_else(|| {
                ToolCallError::InvalidParams(
                    "'progress' must be a number in 0.0..=1.0 or null".into(),
                )
            })?;
            if !p.is_finite() || !(0.0..=1.0).contains(&p) {
                return Err(ToolCallError::InvalidParams(
                    "'progress' must be finite and within 0.0..=1.0".into(),
                ));
            }
            Ok(Some(p as f32))
        }
    }
}

fn handle_todo_clear(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["pane", "list"])?;
    let pane = opt_u64(args, "pane", 0, u64::MAX)?;
    let list = opt_string(args, "list", TODO_MAX_NAME_BYTES)?;
    let key = scope.resolve_todo_key(pane, list.as_deref())?;

    require_capability(client, CAP_TODO, "todo")?;
    scope.authorize_todo_key(client, &key)?;

    match client.request(Request::TodoClear { list: key })? {
        Response::Ok => Ok(json!({ "cleared": true })),
        other => Err(ToolCallError::runtime(
            "DAEMON_ERROR",
            format!("unexpected TodoClear response: {other:?}"),
        )),
    }
}

fn handle_diff_get(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["pane", "scope", "rev", "stat_only"])?;
    let pane = scope.resolve_target_pane(opt_u64(args, "pane", 0, u64::MAX)?)?;
    let scope_opt = opt_string(args, "scope", 32)?;
    let scope_str = scope_opt.as_deref().unwrap_or("working");
    let rev = opt_string(args, "rev", thurm_proto::MAX_COMMIT_REF_BYTES)?;
    let stat_only = opt_bool(args, "stat_only")?.unwrap_or(false);

    if scope_str != "commit" && rev.is_some() {
        return Err(ToolCallError::InvalidParams(
            "'rev' is only valid when scope == \"commit\"".into(),
        ));
    }

    let diff_scope = match scope_str {
        "working" => GitDiffScope::Working,
        "staged" => GitDiffScope::Staged,
        "unstaged" => GitDiffScope::Unstaged,
        "commit" => {
            let validated = match rev {
                Some(r) => thurm_proto::validate_commit_ref(&r)
                    .map_err(|e| ToolCallError::InvalidParams(e.to_owned()))?,
                None => None,
            };
            GitDiffScope::Commit { rev: validated }
        }
        other => {
            return Err(ToolCallError::InvalidParams(format!(
                "invalid 'scope' {other:?}; expected working, staged, unstaged, or commit"
            )));
        }
    };

    let req = crate::diff::build_diff_request(
        pane,
        diff_scope,
        client.has_capability(CAP_GIT_DIFF),
        client.has_capability(CAP_GIT_DIFF_SCOPES),
    )
    .map_err(|msg| ToolCallError::runtime("CAPABILITY_UNSUPPORTED", msg))?;

    scope.authorize_pane(client, pane)?;

    let mut diff = match client.request(req)? {
        Response::GitDiff(d) => d,
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected GitDiff response: {other:?}"),
            ));
        }
    };

    if stat_only {
        for f in &mut diff.files {
            f.patch.clear();
        }
    }

    serde_json::to_value(&diff)
        .map_err(|e| ToolCallError::runtime("INTERNAL_ERROR", e.to_string()))
}

fn handle_diff_commits(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["pane", "limit"])?;
    let pane = scope.resolve_target_pane(opt_u64(args, "pane", 0, u64::MAX)?)?;
    let limit = opt_u64(args, "limit", 1, u64::from(MAX_DIFF_COMMITS_LIMIT))?
        .map(|v| v as u32)
        .unwrap_or(20);

    let req = crate::diff::build_commits_request(
        pane,
        limit,
        client.has_capability(CAP_GIT_DIFF_SCOPES),
    )
    .map_err(|msg| ToolCallError::runtime("CAPABILITY_UNSUPPORTED", msg))?;

    scope.authorize_pane(client, pane)?;

    let commits = match client.request(req)? {
        Response::GitCommits(c) => c,
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected GitCommits response: {other:?}"),
            ));
        }
    };

    Ok(json!({
        "pane": pane,
        "commits": commits,
    }))
}

fn handle_ports_list(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["pane"])?;
    let pane = opt_u64(args, "pane", 0, u64::MAX)?;

    require_capability(client, CAP_PORTS, "ports")?;

    if let Some(p) = pane {
        scope.authorize_pane(client, p)?;
    }

    let mut ports = match client.request(Request::Ports { pane })? {
        Response::Ports(p) => p,
        other => {
            return Err(ToolCallError::runtime(
                "DAEMON_ERROR",
                format!("unexpected Ports response: {other:?}"),
            ));
        }
    };

    if pane.is_none() && !matches!(scope.mode, ScopeMode::AllWorkspaces) {
        let live_panes = fetch_live_panes(client)?;
        let layout = fetch_layout(client)?;
        ports.retain(|entry| scope.is_pane_allowed(entry.pane, &live_panes, layout.as_ref()));
    }

    Ok(json!({ "panes": ports }))
}

fn handle_browser_open(
    client: &Client,
    scope: &AuthorizedScope,
    args: &Map<String, Value>,
) -> Result<Value, ToolCallError> {
    reject_unknown_keys(args, &["pane", "url", "leaf"])?;
    let pane = scope.resolve_target_pane(opt_u64(args, "pane", 0, u64::MAX)?)?;
    let url = req_string(args, "url", MAX_BROWSER_URL_BYTES)?;
    validate_browser_url(&url).map_err(ToolCallError::InvalidParams)?;
    let leaf = opt_bool(args, "leaf")?.unwrap_or(false);

    require_capability(client, CAP_EXT, "ext")?;
    scope.authorize_pane(client, pane)?;

    let resp = crate::ext::call(
        client,
        method::UI_OPEN,
        json!({
            "target": url,
            "pane": pane,
            "leaf": leaf,
        }),
    )
    .map_err(|e| ToolCallError::runtime("DAEMON_ERROR", e.to_string()))?;

    let opened = resp
        .get("opened")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| resp.as_bool().unwrap_or(false));

    Ok(json!({
        "pane": pane,
        "url": url,
        "opened": opened,
    }))
}

fn require_capability(client: &Client, cap: &str, label: &str) -> Result<(), ToolCallError> {
    if client.has_capability(cap) {
        Ok(())
    } else {
        Err(ToolCallError::runtime(
            "CAPABILITY_UNSUPPORTED",
            format!("daemon does not support {label} (missing {cap:?} capability)"),
        ))
    }
}

// -----------------------------------------------------------------------------
// SGR 8 concealed text sanitizer & UTF-8 safe truncation
// -----------------------------------------------------------------------------

/// Sanitizes ANSI-captured terminal output by blanking SGR 8 (`A_HIDDEN`) concealed
/// text and stripping SGR `8` (and `28`) from emitted CSI SGR sequences.
///
/// Handles `\x1b[m` resets, multi-part extended color sequences (`38;5;N`, `38;2;R;G;B`,
/// `48;...`, `58;...`) and colon-separated subparameters (`38:2:8:0:0`) atomically, and
/// skips non-CSI VT strings (OSC, DCS, APC, PM, SOS) without corrupting SGR state.
pub(crate) fn strip_sgr8_concealed(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut concealed = false;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 >= bytes.len() {
                out.push('\x1b');
                i += 1;
                continue;
            }
            match bytes[i + 1] {
                // CSI: ESC [
                b'[' => {
                    if let Some((end, params, intermediates, final_byte)) = parse_csi(bytes, i) {
                        if final_byte == b'm'
                            && intermediates.is_empty()
                            && params
                                .iter()
                                .all(|&b| b.is_ascii_digit() || matches!(b, b';' | b':'))
                        {
                            let param_str = std::str::from_utf8(params).unwrap_or("");
                            if let Some(filtered) = filter_sgr_params(param_str, &mut concealed) {
                                out.push_str("\x1b[");
                                out.push_str(&filtered);
                                out.push('m');
                            }
                        } else {
                            out.push_str(&input[i..end]);
                        }
                        i = end;
                    } else {
                        out.push('\x1b');
                        i += 1;
                    }
                }
                // OSC: ESC ] ... (BEL or ST)
                b']' => {
                    let end = scan_osc_end(bytes, i + 2);
                    out.push_str(&input[i..end]);
                    i = end;
                }
                // DCS (ESC P), SOS (ESC X), PM (ESC ^), APC (ESC _) ... ST (ESC \)
                b'P' | b'X' | b'^' | b'_' => {
                    let end = scan_st_end(bytes, i + 2);
                    out.push_str(&input[i..end]);
                    i = end;
                }
                // RIS (ESC c) resets all terminal state including SGR 8.
                b'c' => {
                    concealed = false;
                    out.push_str("\x1bc");
                    i += 2;
                }
                // 2+ byte ESC sequence with optional intermediates (0x20..=0x2F) + final (0x30..=0x7E)
                _ => {
                    let mut j = i + 1;
                    while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                        j += 1;
                    }
                    if j < bytes.len() && (0x30..=0x7e).contains(&bytes[j]) {
                        let end = j + 1;
                        out.push_str(&input[i..end]);
                        i = end;
                    } else {
                        out.push('\x1b');
                        i += 1;
                    }
                }
            }
            continue;
        }

        // Ordinary UTF-8 scalar
        let ch = input[i..].chars().next().unwrap();
        let next = i + ch.len_utf8();
        if concealed {
            if matches!(ch, '\r' | '\n' | '\t' | ' ') || ch.is_control() {
                out.push(ch);
            } else {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
        i = next;
    }

    out
}

fn parse_csi(bytes: &[u8], start: usize) -> Option<(usize, &[u8], &[u8], u8)> {
    // `start` points at ESC, `start + 1` is '['.
    let mut j = start + 2;
    let params_start = j;
    while j < bytes.len() && (0x30..=0x3f).contains(&bytes[j]) {
        j += 1;
    }
    let params_end = j;
    let inter_start = j;
    while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
        j += 1;
    }
    let inter_end = j;
    if j < bytes.len() && (0x40..=0x7e).contains(&bytes[j]) {
        Some((
            j + 1,
            &bytes[params_start..params_end],
            &bytes[inter_start..inter_end],
            bytes[j],
        ))
    } else {
        None
    }
}

fn scan_osc_end(bytes: &[u8], mut j: usize) -> usize {
    while j < bytes.len() {
        if bytes[j] == 0x07 {
            return j + 1;
        }
        if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
            return j + 2;
        }
        j += 1;
    }
    bytes.len()
}

fn scan_st_end(bytes: &[u8], mut j: usize) -> usize {
    while j < bytes.len() {
        if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
            return j + 2;
        }
        j += 1;
    }
    bytes.len()
}

/// Processes a CSI `m` parameter string, updating `concealed` and returning `Some(joined_params)`
/// if any non-SGR-8/28 parameters remain to emit (note `""` means `\x1b[m`).
fn filter_sgr_params(param_str: &str, concealed: &mut bool) -> Option<String> {
    if param_str.is_empty() {
        *concealed = false;
        return Some(String::new());
    }

    let parts: Vec<&str> = param_str.split(';').collect();
    let mut kept: Vec<&str> = Vec::with_capacity(parts.len());
    let mut idx = 0usize;

    while idx < parts.len() {
        let item = parts[idx];
        if item.contains(':') {
            // Colon-separated subparameters (e.g. `38:2:8:0:0` or `4:3`) are self-contained.
            let primary = item.split(':').next().unwrap_or("");
            let code = if primary.is_empty() {
                Some(0u32)
            } else {
                primary.parse::<u32>().ok()
            };
            match code {
                Some(0) => {
                    *concealed = false;
                    kept.push(item);
                }
                Some(8) => *concealed = true,
                Some(28) => *concealed = false,
                _ => kept.push(item),
            }
            idx += 1;
            continue;
        }

        let code = if item.is_empty() {
            Some(0u32)
        } else {
            item.parse::<u32>().ok()
        };

        match code {
            Some(0) => {
                *concealed = false;
                kept.push(item);
                idx += 1;
            }
            Some(8) => {
                *concealed = true;
                idx += 1;
            }
            Some(28) => {
                *concealed = false;
                idx += 1;
            }
            Some(38 | 48 | 58) => {
                // Extended color: consume `38;5;N` or `38;2;R;G;B` atomically so color
                // components equal to 8 or 28 are never interpreted as SGR 8/28.
                let consume = match parts.get(idx + 1).and_then(|s| s.parse::<u32>().ok()) {
                    Some(5) => (idx + 3).min(parts.len()) - idx,
                    Some(2) => (idx + 5).min(parts.len()) - idx,
                    _ => 1,
                };
                kept.extend_from_slice(&parts[idx..idx + consume]);
                idx += consume;
            }
            _ => {
                kept.push(item);
                idx += 1;
            }
        }
    }

    if kept.is_empty() {
        None
    } else {
        Some(kept.join(";"))
    }
}

pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> (&str, bool, usize) {
    let total_bytes = s.len();
    if total_bytes <= max_bytes {
        return (s, false, total_bytes);
    }
    let mut cut = max_bytes;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    (&s[..cut], true, total_bytes)
}

// -----------------------------------------------------------------------------
// Strict JSON argument extraction helpers
// -----------------------------------------------------------------------------

fn expect_object(val: Value) -> Result<Map<String, Value>, ToolCallError> {
    match val {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(Map::new()),
        _ => Err(ToolCallError::InvalidParams(
            "tool arguments must be a JSON object".into(),
        )),
    }
}

fn reject_unknown_keys(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), ToolCallError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ToolCallError::InvalidParams(format!(
                "unknown argument {key:?}"
            )));
        }
    }
    Ok(())
}

fn opt_bool(map: &Map<String, Value>, key: &str) -> Result<Option<bool>, ToolCallError> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(ToolCallError::InvalidParams(format!(
            "'{key}' must be a boolean"
        ))),
    }
}

fn opt_u64(
    map: &Map<String, Value>,
    key: &str,
    min: u64,
    max: u64,
) -> Result<Option<u64>, ToolCallError> {
    match map.get(key) {
        None => Ok(None),
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                ToolCallError::InvalidParams(format!(
                    "'{key}' must be an integer in {min}..={max}"
                ))
            })?;
            if n < min || n > max {
                return Err(ToolCallError::InvalidParams(format!(
                    "'{key}' ({n}) must be in {min}..={max}"
                )));
            }
            Ok(Some(n))
        }
    }
}

fn req_u64(map: &Map<String, Value>, key: &str, min: u64, max: u64) -> Result<u64, ToolCallError> {
    opt_u64(map, key, min, max)?
        .ok_or_else(|| ToolCallError::InvalidParams(format!("'{key}' is required")))
}

fn opt_f64(
    map: &Map<String, Value>,
    key: &str,
    min: f64,
    max: f64,
) -> Result<Option<f64>, ToolCallError> {
    match map.get(key) {
        None => Ok(None),
        Some(v) => {
            let n = v.as_f64().ok_or_else(|| {
                ToolCallError::InvalidParams(format!("'{key}' must be a number in {min}..={max}"))
            })?;
            if !n.is_finite() || n < min || n > max {
                return Err(ToolCallError::InvalidParams(format!(
                    "'{key}' ({n}) must be finite and in {min}..={max}"
                )));
            }
            Ok(Some(n))
        }
    }
}

fn opt_string(
    map: &Map<String, Value>,
    key: &str,
    max_bytes: usize,
) -> Result<Option<String>, ToolCallError> {
    match map.get(key) {
        None => Ok(None),
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ToolCallError::InvalidParams(format!("'{key}' must be a string"))
            })?;
            if s.len() > max_bytes {
                return Err(ToolCallError::InvalidParams(format!(
                    "'{key}' exceeds maximum length of {max_bytes} bytes"
                )));
            }
            Ok(Some(s.to_owned()))
        }
    }
}

fn req_string(
    map: &Map<String, Value>,
    key: &str,
    max_bytes: usize,
) -> Result<String, ToolCallError> {
    opt_string(map, key, max_bytes)?
        .ok_or_else(|| ToolCallError::InvalidParams(format!("'{key}' is required")))
}

fn opt_string_array(
    map: &Map<String, Value>,
    key: &str,
    min_len: usize,
    max_len: usize,
) -> Result<Option<Vec<String>>, ToolCallError> {
    match map.get(key) {
        None => Ok(None),
        Some(v) => {
            let arr = v.as_array().ok_or_else(|| {
                ToolCallError::InvalidParams(format!("'{key}' must be an array of strings"))
            })?;
            if arr.len() < min_len || arr.len() > max_len {
                return Err(ToolCallError::InvalidParams(format!(
                    "'{key}' length ({}) must be in {min_len}..={max_len}",
                    arr.len()
                )));
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    ToolCallError::InvalidParams(format!("'{key}' entries must be strings"))
                })?;
                out.push(s.to_owned());
            }
            Ok(Some(out))
        }
    }
}

fn opt_u64_array(
    map: &Map<String, Value>,
    key: &str,
    max_len: usize,
) -> Result<Option<Vec<u64>>, ToolCallError> {
    match map.get(key) {
        None => Ok(None),
        Some(v) => {
            let arr = v.as_array().ok_or_else(|| {
                ToolCallError::InvalidParams(format!("'{key}' must be an array of integers"))
            })?;
            if arr.len() > max_len {
                return Err(ToolCallError::InvalidParams(format!(
                    "'{key}' length ({}) exceeds {max_len}",
                    arr.len()
                )));
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let n = item.as_u64().ok_or_else(|| {
                    ToolCallError::InvalidParams(format!("'{key}' entries must be integers"))
                })?;
                out.push(n);
            }
            Ok(Some(out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};
    use thurm_proto::layout::Workspace;
    use thurm_proto::{
        Envelope, GitCommitInfo, GitDiff, GitDiffFile, GitFileStatus, Layout, LayoutNode, PaneInfo,
        PanePorts, PaneSize, PortEntry, ServerMessage, TabLayout, TodoList, TodoListKey,
        WindowLayout, codec,
    };

    #[derive(Clone)]
    struct FakeDaemonConfig {
        capabilities: Vec<String>,
        panes: Vec<PaneInfo>,
        layout: Option<Layout>,
        ui_open_err: Option<String>,
        ui_split_err: Option<String>,
        next_pane_id: PaneId,
    }

    impl Default for FakeDaemonConfig {
        fn default() -> Self {
            Self {
                capabilities: thurm_proto::CAPABILITIES
                    .iter()
                    .map(|c| (*c).to_owned())
                    .collect(),
                panes: vec![
                    PaneInfo {
                        id: 1,
                        title: "shell".into(),
                        alive: true,
                        size: PaneSize::default(),
                        ..Default::default()
                    },
                    PaneInfo {
                        id: 2,
                        title: "agent".into(),
                        alive: true,
                        size: PaneSize::default(),
                        ..Default::default()
                    },
                    PaneInfo {
                        id: 3,
                        title: "other-ws".into(),
                        alive: true,
                        size: PaneSize::default(),
                        ..Default::default()
                    },
                ],
                layout: Some(Layout {
                    windows: vec![WindowLayout {
                        tabs: vec![TabLayout {
                            title: None,
                            root: LayoutNode::Split {
                                dir: SplitDir::Right,
                                ratio: 0.5,
                                first: Box::new(LayoutNode::local(1)),
                                second: Box::new(LayoutNode::local(2)),
                            },
                            focused: 1,
                            zoomed: None,
                            handoff: None,
                            wall: None,
                            floating: Vec::new(),
                            floating_hidden: false,
                            pinned: false,
                            muted: false,
                            unread: false,
                            floating_browsers: Vec::new(),
                            focused_browser: None,
                            zoomed_browser: None,
                            floating_plugin_blocks: Vec::new(),
                            focused_plugin_block: None,
                            zoomed_plugin_block: None,
                            floating_order: Vec::new(),
                            focused_plugin_block_host: None,
                            zoomed_plugin_block_host: None,
                        }],
                        workspace: 1,
                        ..Default::default()
                    }],
                    workspaces: vec![
                        Workspace {
                            id: 1,
                            name: "alpha".into(),
                            ..Default::default()
                        },
                        Workspace {
                            id: 2,
                            name: "beta".into(),
                            tabs: vec![TabLayout {
                                title: None,
                                root: LayoutNode::local(3),
                                focused: 3,
                                zoomed: None,
                                handoff: None,
                                wall: None,
                                floating: Vec::new(),
                                floating_hidden: false,
                                pinned: false,
                                muted: false,
                                unread: false,
                                floating_browsers: Vec::new(),
                                focused_browser: None,
                                zoomed_browser: None,
                                floating_plugin_blocks: Vec::new(),
                                focused_plugin_block: None,
                                zoomed_plugin_block: None,
                                floating_order: Vec::new(),
                                focused_plugin_block_host: None,
                                zoomed_plugin_block_host: None,
                            }],
                            ..Default::default()
                        },
                    ],
                    quick: None,
                }),
                ui_open_err: None,
                ui_split_err: None,
                next_pane_id: 10,
            }
        }
    }

    fn spawn_fake_daemon(
        cfg: FakeDaemonConfig,
    ) -> (
        Arc<Client>,
        Arc<Mutex<Vec<Request>>>,
        std::thread::JoinHandle<()>,
    ) {
        let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_srv = Arc::clone(&recorded);
        let mut next_id = cfg.next_pane_id;
        let mut panes = cfg.panes.clone();
        let layout_json = cfg.layout.map(|l| serde_json::to_string(&l).unwrap());
        let mut todos: std::collections::HashMap<TodoListKey, TodoList> =
            std::collections::HashMap::new();

        let handle = std::thread::spawn(move || {
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut server_sock) {
                if !matches!(env.request, Request::Hello { .. }) {
                    recorded_srv.lock().unwrap().push(env.request.clone());
                }
                let result = match env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: std::process::id(),
                        restored: false,
                        build: thurm_proto::BUILD.into(),
                        capabilities: cfg.capabilities.clone(),
                    }),
                    Request::ListPanes => Ok(Response::Panes(panes.clone())),
                    Request::PaneInfo { pane } => panes
                        .iter()
                        .find(|p| p.id == pane)
                        .cloned()
                        .map(Response::PaneInfo)
                        .ok_or_else(|| format!("no pane {pane}")),
                    Request::PaneModes { .. } => Ok(Response::PaneModes(Default::default())),
                    Request::FocusHistory => Ok(Response::FocusHistory(Vec::new())),
                    Request::GetLayout => Ok(Response::Layout(layout_json.clone())),
                    Request::CreatePane(_) => {
                        let id = next_id;
                        next_id += 1;
                        panes.push(PaneInfo {
                            id,
                            title: format!("pane-{id}"),
                            alive: true,
                            size: PaneSize::default(),
                            ..Default::default()
                        });
                        Ok(Response::PaneCreated { pane: id })
                    }
                    Request::ClosePane { pane } | Request::ClosePaneUndoable { pane, .. } => {
                        panes.retain(|p| p.id != pane);
                        Ok(Response::Ok)
                    }
                    Request::Ui(UiCommand::Open { .. }) => match &cfg.ui_open_err {
                        Some(err) => Err(err.clone()),
                        None => Ok(Response::Ok),
                    },
                    Request::Ui(UiCommand::Split { .. }) => match &cfg.ui_split_err {
                        Some(err) => Err(err.clone()),
                        None => Ok(Response::Ok),
                    },
                    Request::Input { .. } | Request::Paste { .. } => Ok(Response::Ok),
                    Request::Wait { .. } => Ok(Response::Wait(WaitOutcome::Satisfied)),
                    Request::Capture { opts, .. } => {
                        if opts.ansi {
                            Ok(Response::Text(
                                "ok \x1b[8mSECRET\x1b[28m \x1b[38;2;8;0;0mdark\x1b[0m".into(),
                            ))
                        } else {
                            Ok(Response::Text("ok        dark".into()))
                        }
                    }
                    Request::TodoListAll => Ok(Response::TodoLists(vec![
                        TodoList::new(TodoListKey::Pane(1)),
                        TodoList::new(TodoListKey::Pane(3)),
                        TodoList::new(TodoListKey::Named("secret".into())),
                        TodoList::new(TodoListKey::Named("sprint".into())),
                    ])),
                    Request::TodoGet { list } => {
                        Ok(Response::TodoList(todos.get(&list).cloned()))
                    }
                    Request::TodoSet { list, groups, .. } => {
                        let mut l = TodoList::new(list.clone());
                        l.groups = groups;
                        let _ = l.normalize_and_validate();
                        todos.insert(list, l.clone());
                        Ok(Response::TodoList(Some(l)))
                    }
                    Request::TodoMutate { list, op } => {
                        let entry = todos
                            .entry(list.clone())
                            .or_insert_with(|| TodoList::new(list));
                        entry.apply_op(op).map(|added_id| Response::TodoMutated {
                            list: entry.clone(),
                            added_id,
                        })
                    }
                    Request::TodoClear { list } => {
                        todos.remove(&list);
                        Ok(Response::Ok)
                    }
                    Request::GitDiff { .. } | Request::GitDiffScoped { .. } => {
                        Ok(Response::GitDiff(GitDiff {
                            root: "/repo".into(),
                            branch: "main".into(),
                            files: vec![GitDiffFile {
                                path: "a.rs".into(),
                                old_path: None,
                                status: GitFileStatus::Modified,
                                added: 1,
                                removed: 0,
                                patch: "+hello\n".into(),
                                binary: false,
                                truncated: false,
                            }],
                            truncated: false,
                        }))
                    }
                    Request::GitCommits { .. } => Ok(Response::GitCommits(vec![GitCommitInfo {
                        oid: "abc1234".into(),
                        short_oid: "abc1234".into(),
                        summary: "init".into(),
                        author: "dev".into(),
                        timestamp: 100,
                    }])),
                    Request::Ports { pane } => Ok(Response::Ports(match pane {
                        Some(p) => vec![PanePorts {
                            pane: p,
                            ports: vec![PortEntry {
                                port: 8080,
                                address: "127.0.0.1".into(),
                                pid: 100,
                                command: "srv".into(),
                            }],
                            complete: true,
                        }],
                        None => vec![
                            PanePorts {
                                pane: 1,
                                ports: vec![],
                                complete: true,
                            },
                            PanePorts {
                                pane: 3,
                                ports: vec![],
                                complete: true,
                            },
                        ],
                    })),
                    Request::Ext { method, .. } if method == method::UI_OPEN => {
                        Ok(Response::Text(r#"{"opened":true}"#.into()))
                    }
                    other => Err(format!("unexpected request: {other:?}")),
                };
                if codec::write_message(
                    &mut server_sock,
                    &ServerMessage::Response { id: env.id, result },
                )
                .is_err()
                {
                    break;
                }
            }
        });

        let client =
            Client::from_stream(client_sock, "test-mcp-tools", false, &[], |_| {}, || {}).unwrap();
        (client, recorded, handle)
    }

    fn workspace_scope(
        cfg: &FakeDaemonConfig,
        anchor: Option<PaneId>,
        todo_lists: &[&str],
    ) -> AuthorizedScope {
        let allowed = AuthorizedScope::validate_todo_lists(
            &todo_lists.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        )
        .unwrap();
        AuthorizedScope::resolve_from_parts(
            if anchor.is_some() { None } else { Some("alpha") },
            None,
            false,
            false,
            anchor,
            allowed,
            cfg.layout.as_ref(),
            true,
        )
        .unwrap()
    }

    #[test]
    fn strip_sgr8_concealed_handles_all_escape_edge_cases() {
        // Basic SGR 8 / 28 and empty reset \x1b[m
        assert_eq!(
            strip_sgr8_concealed("a \x1b[8mSECRET\x1b[28m b"),
            "a        b"
        );
        assert_eq!(
            strip_sgr8_concealed("a \x1b[8mSECRET\x1b[m b"),
            "a       \x1b[m b"
        );

        // Keeps whitespace (\r, \n, \t, spaces) and blanks multi-byte UTF-8 chars
        assert_eq!(
            strip_sgr8_concealed("\x1b[8mhi\r\n\t 秘\x1b[0m"),
            "  \r\n\t  \x1b[0m"
        );

        // Extended color index 28 or RGB component 8 MUST NOT cancel/trigger SGR 8!
        assert_eq!(
            strip_sgr8_concealed("\x1b[8;38;5;28mSECRET\x1b[0m"),
            "\x1b[38;5;28m      \x1b[0m"
        );
        assert_eq!(
            strip_sgr8_concealed("\x1b[38;2;8;0;0mok\x1b[0m"),
            "\x1b[38;2;8;0;0mok\x1b[0m"
        );
        assert_eq!(
            strip_sgr8_concealed("\x1b[48;5;8mvis\x1b[0m"),
            "\x1b[48;5;8mvis\x1b[0m"
        );
        assert_eq!(
            strip_sgr8_concealed("\x1b[58;2;8;8;28mvis\x1b[0m"),
            "\x1b[58;2;8;8;28mvis\x1b[0m"
        );
        // Colon-separated subparameters
        assert_eq!(
            strip_sgr8_concealed("\x1b[38:2:8:0:0mok\x1b[0m"),
            "\x1b[38:2:8:0:0mok\x1b[0m"
        );
        assert_eq!(
            strip_sgr8_concealed("\x1b[8;38:5:28mSECRET\x1b[0m"),
            "\x1b[38:5:28m      \x1b[0m"
        );

        // OSC 8 hyperlinks (BEL and ST) and DCS/APC/PM/SOS do not corrupt CSI/SGR state
        let osc8_bel = "\x1b]8;;https://example.com\x07link\x1b]8;;\x07";
        assert_eq!(strip_sgr8_concealed(osc8_bel), osc8_bel);
        let osc8_st = "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\";
        assert_eq!(strip_sgr8_concealed(osc8_st), osc8_st);
        assert_eq!(
            strip_sgr8_concealed("\x1b[8m\x1b]8;;https://ex.com\x07secret\x1b]8;;\x07\x1b[28m"),
            "\x1b]8;;https://ex.com\x07      \x1b]8;;\x07"
        );
        let dcs_apc = "\x1bP1$qm\x1b\\\x1b_apc;8\x1b\\\x1b^pm\x1b\\\x1bXsos\x1b\\ok";
        assert_eq!(strip_sgr8_concealed(dcs_apc), dcs_apc);
    }

    #[test]
    fn truncate_utf8_is_char_boundary_safe() {
        let s = "abécd"; // 'é' is bytes 2..4
        let (t, trunc, total) = truncate_utf8(s, 3);
        assert_eq!(t, "ab");
        assert!(trunc);
        assert_eq!(total, s.len());
    }

    #[test]
    fn tool_definitions_have_16_strict_schemas() {
        let defs = tool_definitions();
        assert_eq!(defs.len(), 16);
        let mut names = HashSet::new();
        for def in &defs {
            let name = def["name"].as_str().unwrap();
            assert!(names.insert(name), "duplicate tool {name}");
            let schema = &def["inputSchema"];
            assert_eq!(schema["type"], "object", "tool {name}");
            assert_eq!(schema["additionalProperties"], false, "tool {name}");
        }
    }

    #[test]
    fn strict_param_validation_and_anchor_fail_closed() {
        let cfg = FakeDaemonConfig::default();
        let (client, recorded, server) = spawn_fake_daemon(cfg.clone());
        let no_anchor_scope = workspace_scope(&cfg, None, &["sprint"]);

        // Omitted pane/list when anchor_pane == None fails -32602 without calling daemon.
        for (tool, args) in [
            ("pane_info", json!({})),
            ("pane_split", json!({})),
            ("pane_send", json!({"text": "hi"})),
            ("pane_wait", json!({})),
            ("pane_capture", json!({})),
            ("todo_get", json!({})),
            ("todo_set", json!({"markdown": "- [ ] x"})),
            ("todo_mutate", json!({"op": "next"})),
            ("todo_clear", json!({})),
            ("diff_get", json!({})),
            ("diff_commits", json!({})),
            ("browser_open", json!({"url": "https://example.com"})),
        ] {
            assert!(
                matches!(
                    call_tool(&client, &no_anchor_scope, tool, args),
                    Err(ToolCallError::InvalidParams(_))
                ),
                "expected -32602 for {tool} when anchor_pane is None"
            );
        }

        // Unknown fields, out-of-range bounds, and schema violations fail -32602.
        let cases = [
            ("unknown_tool", json!({})),
            ("panes_list", json!({"bogus": 1})),
            ("pane_split", json!({"pane": 1, "command": []})),
            ("pane_split", json!({"pane": 1, "command": [""]})),
            ("pane_split", json!({"pane": 1, "command": ["a\0b"]})),
            ("pane_split", json!({"pane": 1, "cwd": "bad\ncwd"})),
            ("pane_split", json!({"pane": 1, "size_percent": 0})),
            ("pane_split", json!({"pane": 1, "size_percent": 100})),
            ("pane_close", json!({})),
            ("pane_close", json!({"pane": 1, "undoable_secs": 0})),
            ("pane_close", json!({"pane": 1, "undoable_secs": 601})),
            ("pane_send", json!({"pane": 1})),
            (
                "pane_send",
                json!({"pane": 1, "text": "a", "keys": ["Enter"]}),
            ),
            ("pane_wait", json!({"pane": 1, "condition": "match"})),
            (
                "pane_wait",
                json!({"pane": 1, "condition": "idle", "match_regex": "ok"}),
            ),
            ("pane_wait", json!({"pane": 1, "timeout_secs": 0.05})),
            ("pane_wait", json!({"pane": 1, "timeout_secs": 1801.0})),
            ("pane_wait", json!({"pane": 1, "idle_ms": 10})),
            ("pane_capture", json!({"pane": 1, "max_bytes": 512})),
            (
                "diff_get",
                json!({"pane": 1, "scope": "working", "rev": "HEAD"}),
            ),
            (
                "diff_get",
                json!({"pane": 1, "scope": "commit", "rev": "--evil"}),
            ),
            ("diff_commits", json!({"pane": 1, "limit": 0})),
            ("diff_commits", json!({"pane": 1, "limit": 51})),
            (
                "todo_mutate",
                json!({"pane": 1, "op": "set_group_progress", "group": "1", "progress": 1.5}),
            ),
            (
                "todo_mutate",
                json!({"pane": 1, "op": "set_group_progress", "group": "1", "progress": 1e40}),
            ),
            (
                "browser_open",
                json!({"pane": 1, "url": "file:///etc/passwd"}),
            ),
            ("browser_open", json!({"pane": 1, "url": "https://"})),
        ];
        for (tool, args) in cases {
            assert!(
                matches!(
                    call_tool(&client, &no_anchor_scope, tool, args.clone()),
                    Err(ToolCallError::InvalidParams(_))
                ),
                "expected InvalidParams for {tool} with {args}"
            );
        }

        assert!(recorded.lock().unwrap().is_empty());
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn capability_checks_fail_closed_with_capability_unsupported() {
        let cfg = FakeDaemonConfig {
            capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.to_owned()],
            ..Default::default()
        };
        let (client, recorded, server) = spawn_fake_daemon(cfg.clone());
        let scope = workspace_scope(&cfg, Some(1), &[]);

        for (tool, args) in [
            ("todo_lists", json!({})),
            ("todo_get", json!({"pane": 1})),
            ("todo_set", json!({"pane": 1, "markdown": "- [ ] x"})),
            ("todo_mutate", json!({"pane": 1, "op": "next"})),
            ("todo_clear", json!({"pane": 1})),
            ("diff_get", json!({"pane": 1})),
            ("diff_commits", json!({"pane": 1})),
            ("ports_list", json!({})),
            ("pane_close", json!({"pane": 1, "undoable_secs": 30})),
            (
                "browser_open",
                json!({"pane": 1, "url": "https://example.com"}),
            ),
        ] {
            let err = call_tool(&client, &scope, tool, args).unwrap_err();
            assert!(
                matches!(
                    err,
                    ToolCallError::Runtime {
                        code: "CAPABILITY_UNSUPPORTED",
                        ..
                    }
                ),
                "expected CAPABILITY_UNSUPPORTED for {tool}, got {err:?}"
            );
        }

        assert!(recorded.lock().unwrap().is_empty());
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn pane_split_handles_layout_no_window_fallback_and_cleanup() {
        // 1. LAYOUT_NO_WINDOW returns shown: false + warning without closing new_pane.
        let cfg = FakeDaemonConfig {
            ui_open_err: Some(LAYOUT_NO_WINDOW.into()),
            ..Default::default()
        };
        let (client, recorded, server) = spawn_fake_daemon(cfg.clone());
        let scope = workspace_scope(&cfg, Some(1), &[]);

        let res = call_tool(&client, &scope, "pane_split", json!({})).unwrap();
        assert_eq!(res["pane"], 10);
        assert_eq!(res["shown"], false);
        assert_eq!(res["warning"], LAYOUT_NO_WINDOW);
        assert!(scope.session_panes_snapshot().contains(&10));
        assert!(
            !recorded
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, Request::ClosePane { pane: 10 }))
        );
        drop(client);
        server.join().unwrap();

        // 2. UI_TOO_OLD falls back once to UiCommand::Split.
        let cfg = FakeDaemonConfig {
            ui_open_err: Some(UI_TOO_OLD.into()),
            ..Default::default()
        };
        let (client, recorded, server) = spawn_fake_daemon(cfg.clone());
        let scope = workspace_scope(&cfg, Some(1), &[]);

        let res = call_tool(&client, &scope, "pane_split", json!({})).unwrap();
        assert_eq!(res["pane"], 10);
        assert_eq!(res["shown"], true);
        assert!(
            recorded
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, Request::Ui(UiCommand::Split { pane: 10, .. })))
        );
        drop(client);
        server.join().unwrap();

        // 3. Other UI placement error closes new_pane and evicts from session_panes.
        let cfg = FakeDaemonConfig {
            ui_open_err: Some("target tab vanished".into()),
            ..Default::default()
        };
        let (client, recorded, server) = spawn_fake_daemon(cfg.clone());
        let scope = workspace_scope(&cfg, Some(1), &[]);

        let err = call_tool(&client, &scope, "pane_split", json!({})).unwrap_err();
        assert!(matches!(
            err,
            ToolCallError::Runtime {
                code: "DAEMON_ERROR",
                ..
            }
        ));
        assert!(!scope.session_panes_snapshot().contains(&10));
        assert!(
            recorded
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, Request::ClosePane { pane: 10 }))
        );
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn scope_isolation_and_happy_paths_across_tools() {
        let cfg = FakeDaemonConfig::default();
        let (client, recorded, server) = spawn_fake_daemon(cfg.clone());
        let scope = workspace_scope(&cfg, Some(1), &["sprint"]);

        // panes_list omits pane 3 from beta workspace.
        let listed = call_tool(&client, &scope, "panes_list", json!({})).unwrap();
        let ids: Vec<u64> = listed["panes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![1, 2]);

        // Cross-workspace pane 3 denied before forwarding sensitive request.
        recorded.lock().unwrap().clear();
        for (tool, args) in [
            ("pane_info", json!({"pane": 3})),
            ("pane_capture", json!({"pane": 3})),
            ("pane_send", json!({"pane": 3, "text": "x"})),
            ("pane_wait", json!({"pane": 3})),
            ("pane_split", json!({"pane": 3})),
            ("pane_close", json!({"pane": 3})),
            ("diff_get", json!({"pane": 3})),
            ("diff_commits", json!({"pane": 3})),
            ("ports_list", json!({"pane": 3})),
            (
                "browser_open",
                json!({"pane": 3, "url": "https://example.com"}),
            ),
            ("todo_get", json!({"pane": 3})),
            ("todo_get", json!({"list": "secret"})),
        ] {
            let err = call_tool(&client, &scope, tool, args).unwrap_err();
            assert!(
                matches!(
                    err,
                    ToolCallError::Runtime {
                        code: "FORBIDDEN_WORKSPACE",
                        ..
                    }
                ),
                "expected FORBIDDEN_WORKSPACE for {tool}, got {err:?}"
            );
        }
        assert!(
            !recorded.lock().unwrap().iter().any(|r| matches!(
                r,
                Request::Capture { .. }
                    | Request::Input { .. }
                    | Request::Paste { .. }
                    | Request::Wait { .. }
                    | Request::CreatePane(_)
                    | Request::ClosePane { .. }
                    | Request::GitDiff { .. }
                    | Request::GitDiffScoped { .. }
                    | Request::GitCommits { .. }
                    | Request::Ports { .. }
                    | Request::Ext { .. }
                    | Request::TodoGet { .. }
            )),
            "denied calls must not forward underlying daemon requests"
        );

        // pane_capture ansi: true strips SGR 8 before truncation.
        let cap = call_tool(&client, &scope, "pane_capture", json!({"ansi": true})).unwrap();
        let cap_text = cap["text"].as_str().unwrap();
        assert!(!cap_text.contains("SECRET"));
        assert!(!cap_text.contains("\x1b[8m"));
        assert!(cap_text.contains("\x1b[38;2;8;0;0mdark\x1b[0m"));

        // todo_lists filters out pane 3 and unallowed "secret".
        let todo_lists = call_tool(&client, &scope, "todo_lists", json!({})).unwrap();
        let keys: Vec<_> = todo_lists["lists"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["list"].clone())
            .collect();
        assert_eq!(keys, vec![json!({"pane": 1}), json!({"named": "sprint"})]);

        // todo_mutate set_group_progress validates 0.0..=1.0 and null.
        call_tool(
            &client,
            &scope,
            "todo_mutate",
            json!({"op": "add_group", "title": "G"}),
        )
        .unwrap();
        call_tool(
            &client,
            &scope,
            "todo_mutate",
            json!({"op": "set_group_progress", "group": "1", "progress": 0.5}),
        )
        .unwrap();
        call_tool(
            &client,
            &scope,
            "todo_mutate",
            json!({"op": "set_group_progress", "group": "1", "progress": null}),
        )
        .unwrap();

        // diff_get stat_only clears patch.
        let diff = call_tool(&client, &scope, "diff_get", json!({"stat_only": true})).unwrap();
        assert_eq!(diff["files"][0]["patch"], "");

        // ports_list without pane filters out pane 3.
        let ports = call_tool(&client, &scope, "ports_list", json!({})).unwrap();
        let port_panes: Vec<u64> = ports["panes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["pane"].as_u64().unwrap())
            .collect();
        assert_eq!(port_panes, vec![1]);

        // browser_open sends explicit authorized pane in ui.open.
        let opened = call_tool(
            &client,
            &scope,
            "browser_open",
            json!({"url": "http://localhost:5173", "leaf": true}),
        )
        .unwrap();
        assert_eq!(opened["opened"], true);
        assert!(recorded.lock().unwrap().iter().any(|r| match r {
            Request::Ext { method, params } if method == method::UI_OPEN => {
                let v: Value = serde_json::from_str(params).unwrap();
                v["pane"] == 1 && v["target"] == "http://localhost:5173" && v["leaf"] == true
            }
            _ => false,
        }));

        // pane_send text+enter, paste, and keys.
        let sent_text = call_tool(
            &client,
            &scope,
            "pane_send",
            json!({"text": "echo hi", "enter": true}),
        )
        .unwrap();
        assert_eq!(sent_text["bytes_sent"], 8);
        let sent_keys = call_tool(
            &client,
            &scope,
            "pane_send",
            json!({"keys": ["C-c", "Enter"]}),
        )
        .unwrap();
        assert_eq!(sent_keys["bytes_sent"], 2);
        assert!(matches!(
            call_tool(&client, &scope, "pane_send", json!({"keys": ["C-ab"]})),
            Err(ToolCallError::InvalidParams(_))
        ));

        // pane_wait conditions.
        let waited = call_tool(
            &client,
            &scope,
            "pane_wait",
            json!({"condition": "match", "match_regex": "ready", "timeout_secs": 1.0}),
        )
        .unwrap();
        assert_eq!(waited["outcome"], "satisfied");

        // todo_set (markdown & structured groups) + todo_clear.
        let set_md = call_tool(
            &client,
            &scope,
            "todo_set",
            json!({"list": "sprint", "markdown": "# Work\n- [~] Task A"}),
        )
        .unwrap();
        assert_eq!(set_md["list"]["groups"][0]["items"][0]["text"], "Task A");
        let set_grp = call_tool(
            &client,
            &scope,
            "todo_set",
            json!({
                "list": "sprint",
                "groups": [{"title": "G", "progress": 0.25, "items": [{"text": "B", "status": "done"}]}]
            }),
        )
        .unwrap();
        assert_eq!(set_grp["list"]["groups"][0]["items"][0]["status"], "done");
        let cleared = call_tool(&client, &scope, "todo_clear", json!({"list": "sprint"})).unwrap();
        assert_eq!(cleared["cleared"], true);

        // diff_get commit scope & diff_commits.
        let commit_diff = call_tool(
            &client,
            &scope,
            "diff_get",
            json!({"scope": "commit", "rev": "HEAD~1"}),
        )
        .unwrap();
        assert_eq!(commit_diff["files"][0]["patch"], "+hello\n");
        let commits = call_tool(&client, &scope, "diff_commits", json!({"limit": 5})).unwrap();
        assert_eq!(commits["commits"][0]["short_oid"], "abc1234");

        // pane_split -> pane_close evicts session_panes.
        let split = call_tool(&client, &scope, "pane_split", json!({"command": ["sh"]})).unwrap();
        let new_id = split["pane"].as_u64().unwrap();
        assert!(scope.session_panes_snapshot().contains(&new_id));
        let closed = call_tool(
            &client,
            &scope,
            "pane_close",
            json!({"pane": new_id, "undoable_secs": 60}),
        )
        .unwrap();
        assert_eq!(closed["closed"], true);
        assert_eq!(closed["undoable_secs"], 60);
        assert!(!scope.session_panes_snapshot().contains(&new_id));

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn oversized_ansi_capture_sanitizes_sgr8_before_utf8_truncation() {
        let cfg = FakeDaemonConfig {
            layout: None,
            ..Default::default()
        };
        let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
        // Send >1024 bytes of concealed text + multi-byte UTF-8 after it.
        let payload = format!(
            "\x1b[8m{}\x1b[0m{}",
            "SECRET".repeat(250),
            "é".repeat(200)
        );
        let layout_json: Option<String> = None;
        let panes = cfg.panes.clone();
        let server = std::thread::spawn(move || {
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut server_sock) {
                let result = match env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: std::process::id(),
                        restored: false,
                        build: thurm_proto::BUILD.into(),
                        capabilities: cfg.capabilities.clone(),
                    }),
                    Request::ListPanes => Ok(Response::Panes(panes.clone())),
                    Request::PaneInfo { pane } => panes
                        .iter()
                        .find(|p| p.id == pane)
                        .cloned()
                        .map(Response::PaneInfo)
                        .ok_or_else(|| format!("no pane {pane}")),
                    Request::GetLayout => Ok(Response::Layout(layout_json.clone())),
                    Request::Capture { .. } => Ok(Response::Text(payload.clone())),
                    other => Err(format!("unexpected: {other:?}")),
                };
                if codec::write_message(
                    &mut server_sock,
                    &ServerMessage::Response { id: env.id, result },
                )
                .is_err()
                {
                    break;
                }
            }
        });
        let client =
            Client::from_stream(client_sock, "test-capture", false, &[], |_| {}, || {}).unwrap();
        let scope = AuthorizedScope::resolve_from_parts(
            None,
            Some(1),
            false,
            false,
            None,
            HashSet::new(),
            None,
            true,
        )
        .unwrap();

        let cap = call_tool(
            &client,
            &scope,
            "pane_capture",
            json!({"ansi": true, "max_bytes": 1024}),
        )
        .unwrap();
        assert_eq!(cap["truncated"], true);
        let text = cap["text"].as_str().unwrap();
        assert!(text.len() <= 1024);
        assert!(!text.contains("SECRET"));
        assert!(!text.contains("\x1b[8m"));
        assert!(cap["total_bytes"].as_u64().unwrap() > 1024);

        drop(client);
        server.join().unwrap();
    }
}
