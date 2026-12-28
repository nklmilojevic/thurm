//! `thurm hooks`: install the agent hooks that report status to Thurm (`thurm agent-hook`).
//!
//! Claude Code (`settings.json`) and Codex (`~/.codex/hooks.json`) share one hook-map format;
//! Pi loads a standalone extension (`~/.pi/agent/extensions/thurm.js`); OpenCode loads a
//! standalone plugin (`~/.config/opencode/plugins/thurm.js`); Antigravity CLI uses named hooks
//! in `~/.gemini/config/hooks.json`. Each runs `thurm agent-hook <agent> <event>` and is a
//! no-op outside Thurm panes, so the same config works in any terminal.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

pub use crate::agy::{
    agy_app_dir, agy_app_dir_with_home, is_agy_subagent, is_agy_subagent_with_home,
    safe_agy_session_id,
};

/// How an agent stores Thurm's hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookFormat {
    /// JSON hook map (`settings.json` / `hooks.json`).
    JsonMap,
    /// Standalone Pi extension (`~/.pi/agent/extensions/thurm.js`).
    PiExtension,
    /// Standalone OpenCode plugin (`~/.config/opencode/plugins/thurm.js`).
    OpenCodePlugin,
    /// Named hooks map (`~/.gemini/config/hooks.json`, with flat entries for non-tool events).
    AntigravityHooks,
}

/// The Pi extension file installed into `~/.pi/agent/extensions/thurm.js`.
pub const PI_EXTENSION: &str = include_str!("pi_extension.js");
const PI_MARKER: &str = "// thurm-pi-extension:";

/// The OpenCode plugin file installed into `~/.config/opencode/plugins/thurm.js`.
pub const OPENCODE_PLUGIN: &str = include_str!("opencode_plugin.js");
const OPENCODE_MARKER: &str = "// thurm-opencode-plugin:";

/// An agent whose hooks we manage.
pub struct HookAgent {
    /// Agent kind as the daemon knows it ("claude").
    pub kind: &'static str,
    pub name: &'static str,
    /// How hooks are persisted in [`Self::settings_path`].
    pub format: HookFormat,
    /// Hook events it supports → our event names.
    pub events: &'static [(&'static str, &'static str)],
    /// Resolves the file that holds this agent's hooks.
    pub settings: fn() -> PathBuf,
    /// Recognizes a permission prompt among a notification's payload fields.
    pub permission: fn(&Value) -> bool,
    /// Whether the SessionStart hook injects its context as JSON (`additionalContext`)
    /// instead of plain text.
    pub context_json: bool,
    /// Whether the agent automatically generates session titles on its own (so Thurm does not
    /// need to ask the agent to name the session at SessionStart).
    pub native_titles: bool,
}

pub const AGENTS: &[HookAgent] = &[
    HookAgent {
        kind: "claude",
        name: "Claude Code",
        format: HookFormat::JsonMap,
        events: CLAUDE_EVENTS,
        settings: claude_settings,
        permission: claude_permission,
        context_json: false,
        native_titles: true,
    },
    HookAgent {
        kind: "codex",
        name: "Codex",
        format: HookFormat::JsonMap,
        events: CODEX_EVENTS,
        settings: codex_settings,
        permission: no_permission,
        context_json: false,
        native_titles: false,
    },
    HookAgent {
        kind: "pi",
        name: "Pi",
        format: HookFormat::PiExtension,
        events: PI_EVENTS,
        settings: pi_settings,
        permission: no_permission,
        context_json: false,
        native_titles: false,
    },
    HookAgent {
        kind: "agy",
        name: "Antigravity",
        format: HookFormat::AntigravityHooks,
        events: AGY_EVENTS,
        settings: agy_settings,
        permission: no_permission,
        context_json: false,
        native_titles: true,
    },
    HookAgent {
        kind: "opencode",
        name: "OpenCode",
        format: HookFormat::OpenCodePlugin,
        events: OPENCODE_EVENTS,
        settings: opencode_settings,
        permission: no_permission,
        context_json: false,
        native_titles: true,
    },
];

/// OpenCode plugin event → our event name.
pub const OPENCODE_EVENTS: &[(&str, &str)] = &[
    ("session.created", "session-start"),
    ("chat.message", "prompt-submit"),
    ("permission.asked", "permission-prompt"),
    ("permission.replied", "tool-complete"),
    ("session.idle", "stop"),
    ("session.error", "notification"),
];

/// Antigravity CLI hook event → our event name (all non-tool events, flat entry shape).
pub const AGY_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("PreInvocation", "prompt-submit"),
    ("Stop", "stop"),
];

/// Pi extension event → our event name.
pub const PI_EVENTS: &[(&str, &str)] = &[
    ("session_start", "session-start"),
    ("session_info_changed", "session-info"),
    ("before_agent_start", "prompt-submit"),
    ("ui_prompt_start", "notification"),
    ("ui_prompt_end", "tool-complete"),
    ("agent_settled", "stop"),
    ("session_shutdown", "session-end"),
];

/// Codex only has these (no notification / tool events).
pub const CODEX_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("Stop", "stop"),
];

/// Claude Code hook event → our event name.
pub const CLAUDE_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-prompt"),
    ("Notification", "notification"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

impl HookAgent {
    /// Our event name for this agent's native event (either spelling is accepted).
    pub fn normalize(&self, e: &str) -> String {
        self.events
            .iter()
            .find(|(native, ours)| native.eq_ignore_ascii_case(e) || ours.eq_ignore_ascii_case(e))
            .map(|(_, ours)| (*ours).to_owned())
            .unwrap_or_else(|| e.to_ascii_lowercase())
    }

    /// Our event name for a native event and its payload: a notification that names a
    /// permission prompt is `permission-prompt`.
    pub fn hook_event(&self, event: &str, payload: &Value) -> String {
        let event = self.normalize(event);
        if event == "notification" && (self.permission)(payload) {
            "permission-prompt".into()
        } else {
            event
        }
    }

    /// The file holding this agent's hooks.
    pub fn settings_path(&self) -> PathBuf {
        (self.settings)()
    }

    /// Whether this agent's configuration directory exists on this machine.
    pub fn is_present(&self) -> bool {
        match self.format {
            HookFormat::JsonMap => self.settings_path().parent().is_some_and(Path::is_dir),
            HookFormat::PiExtension => {
                pi_agent_dir().is_dir()
                    || (std::env::var_os("PI_CODING_AGENT_DIR")
                        .filter(|d| !d.is_empty())
                        .is_none()
                        && dirs_home().join(".pi").is_dir())
            }
            HookFormat::OpenCodePlugin => opencode_config_dir().is_dir(),
            HookFormat::AntigravityHooks => {
                dirs_home().join(".gemini/antigravity-cli").is_dir()
                    || dirs_home().join(".gemini/antigravity").is_dir()
            }
        }
    }

    /// What the SessionStart hook prints for the agent to add `context` to the session.
    pub fn session_output(&self, context: &str) -> String {
        if self.format == HookFormat::AntigravityHooks {
            json!({
                "injectSteps": [{ "systemMessage": { "systemMessage": context } }]
            })
            .to_string()
        } else if self.context_json {
            json!({ "hookSpecificOutput": { "additionalContext": context } }).to_string()
        } else {
            context.to_owned()
        }
    }

    /// Whether its hooks see a turn start (`prompt-submit`), and so can be trusted for the
    /// whole status. Without one, the screen still tells when it works or asks.
    pub fn reports_turns(&self) -> bool {
        self.events.iter().any(|(_, ours)| *ours == "prompt-submit")
    }
}

/// Whether the hooks of agent `kind` report its whole status (see [`HookAgent::reports_turns`]).
/// Agents without managed hooks report through hooks of their own making: trusted.
pub fn reports_turns(kind: &str) -> bool {
    AGENTS
        .iter()
        .find(|a| a.kind == kind)
        .is_none_or(HookAgent::reports_turns)
}

/// A config directory under an optional env-var override, else `~/<dir>`.
fn config_dir(env: &str, dir: &str) -> PathBuf {
    std::env::var_os(env)
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs_home().join(dir))
}

fn claude_settings() -> PathBuf {
    config_dir("CLAUDE_CONFIG_DIR", ".claude").join("settings.json")
}

fn codex_settings() -> PathBuf {
    config_dir("CODEX_HOME", ".codex").join("hooks.json")
}

fn pi_agent_dir() -> PathBuf {
    config_dir("PI_CODING_AGENT_DIR", ".pi/agent")
}

fn pi_settings() -> PathBuf {
    pi_agent_dir().join("extensions").join("thurm.js")
}

fn agy_settings() -> PathBuf {
    dirs_home().join(".gemini/config/hooks.json")
}

fn opencode_config_dir_from(
    opencode_env: Option<&std::ffi::OsStr>,
    xdg_config: Option<&std::ffi::OsStr>,
    home: &Path,
) -> PathBuf {
    if let Some(dir) = opencode_env.filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    xdg_config
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))
        .join("opencode")
}

fn opencode_config_dir() -> PathBuf {
    opencode_config_dir_from(
        std::env::var_os("OPENCODE_CONFIG_DIR").as_deref(),
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        &dirs_home(),
    )
}

fn opencode_settings() -> PathBuf {
    opencode_config_dir().join("plugins").join("thurm.js")
}

/// Claude Code signals a permission prompt as a notification with this type.
fn claude_permission(payload: &Value) -> bool {
    payload.get("notification_type").and_then(Value::as_str) == Some("permission_prompt")
}

/// Maximum serialized size (bytes) of a verbatim permission request built from a Claude Code
/// `PermissionRequest` payload. Oversized requests fail closed (`None`) rather than truncating.
pub const MAX_CLAUDE_PERMISSION_REQUEST_BYTES: usize = 64 * 1024;

fn is_valid_claude_tool_name(tool: &str) -> bool {
    !tool.is_empty()
        && tool.len() <= 64
        && tool.starts_with(|c: char| c.is_ascii_alphabetic())
        && tool
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Whether `payload` came from Claude Code's synchronous `PermissionRequest` hook (which carries
/// `tool_name` / `tool_input` and accepts a structured stdout decision) rather than the delayed
/// `Notification(permission_prompt)` hook.
pub fn is_claude_permission_request(payload: &Value) -> bool {
    if let Some(name) = payload.get("hook_event_name").and_then(Value::as_str) {
        return name == "PermissionRequest";
    }
    payload.get("tool_name").and_then(Value::as_str).is_some()
        && payload.get("notification_type").is_none()
}

/// Non-verbatim fallback notification text for a `PermissionRequest` payload whose arguments failed
/// closed in [`format_claude_permission_request`]. Because valid tool names never contain `:` or
/// `(`, `verbatim_permission_request` rejects this text as generic, keeping policy and Lock Screen
/// Allow fail-closed while still naming the tool immediately.
pub fn claude_permission_fallback_message(payload: &Value) -> Option<String> {
    let tool = payload.get("tool_name").and_then(Value::as_str)?.trim();
    if !is_valid_claude_tool_name(tool) {
        return None;
    }
    Some(format!("Claude needs your permission to use {tool}"))
}

fn bounded_permission_request(formatted: String) -> Option<String> {
    (formatted.len() <= MAX_CLAUDE_PERMISSION_REQUEST_BYTES).then_some(formatted)
}

fn compact_json_permission_request(tool_name: &str, tool_input: &Value) -> Option<String> {
    let json = serde_json::to_string(tool_input).ok()?;
    if json.chars().any(char::is_control) {
        return None;
    }
    bounded_permission_request(format!("{tool_name}: {json}"))
}

fn single_line_permission_path(val: Option<&Value>) -> Option<&str> {
    let raw = val?.as_str()?;
    // Reject surrounding whitespace instead of normalizing it away, because downstream policy
    // matching trims and would otherwise evaluate a different filename than the tool executes.
    if raw.is_empty() || raw.trim() != raw || raw.starts_with('{') || raw.chars().any(char::is_control)
    {
        return None;
    }
    Some(raw)
}

fn single_line_permission_scalar(val: Option<&Value>) -> Option<&str> {
    let raw = val?.as_str()?;
    if raw.chars().any(char::is_control) {
        return None;
    }
    let s = raw.trim();
    if s.is_empty() || s.starts_with('{') {
        return None;
    }
    Some(s)
}

/// Formats a Claude Code `PermissionRequest` hook payload (`{"tool_name": ..., "tool_input": ...}`)
/// into an exact, un-truncated verbatim `<Tool>: <Detail>` string for policy evaluation,
/// notifications, and Lock Screen / mobile approval.
///
/// Fails closed (`None`) on invalid tool names, missing/malformed inputs, or requests larger than
/// [`MAX_CLAUDE_PERMISSION_REQUEST_BYTES`]. Never truncates.
pub fn format_claude_permission_request(payload: &Value) -> Option<String> {
    let tool_name = payload.get("tool_name").and_then(Value::as_str)?.trim();
    if !is_valid_claude_tool_name(tool_name) {
        return None;
    }
    let tool_input = payload.get("tool_input")?;
    let obj = tool_input.as_object()?;

    match tool_name.to_ascii_lowercase().as_str() {
        "bash" => {
            let raw_cmd = obj.get("command").and_then(Value::as_str)?;
            // Reject control characters other than LF before trimming so terminal control bytes
            // (e.g. ESC, CR, NUL) are never stored or echoed as verbatim review text.
            if raw_cmd.chars().any(|c| c.is_control() && c != '\n') {
                return None;
            }
            let cmd = raw_cmd.trim();
            if cmd.is_empty() {
                return None;
            }
            let only_benign_keys = obj.iter().all(|(k, v)| match k.as_str() {
                "command" => true,
                "description" => v.is_string() || v.is_null(),
                "timeout" => v.is_number() || v.is_null(),
                "dangerouslyDisableSandbox" | "run_in_background" => {
                    matches!(v, Value::Bool(false) | Value::Null)
                }
                _ => false,
            });
            if only_benign_keys && !cmd.starts_with('{') {
                bounded_permission_request(format!("{tool_name}: {cmd}"))
            } else {
                compact_json_permission_request(tool_name, tool_input)
            }
        }
        "read" | "edit" | "write" => {
            let path = single_line_permission_path(obj.get("file_path"))?;
            bounded_permission_request(format!("{tool_name}: {path}"))
        }
        "notebookedit" => {
            let path = single_line_permission_path(
                obj.get("notebook_path").or_else(|| obj.get("file_path")),
            )?;
            bounded_permission_request(format!("{tool_name}: {path}"))
        }
        "webfetch" => {
            let url = single_line_permission_scalar(obj.get("url"))?;
            bounded_permission_request(format!("{tool_name}: {url}"))
        }
        "websearch" => {
            let query = single_line_permission_scalar(obj.get("query"))?;
            let only_query = obj.iter().all(|(k, v)| k == "query" || v.is_null());
            if only_query {
                bounded_permission_request(format!("{tool_name}: {query}"))
            } else {
                compact_json_permission_request(tool_name, tool_input)
            }
        }
        _ => compact_json_permission_request(tool_name, tool_input),
    }
}

/// Claude Code `PermissionRequest` stdout JSON for a native policy allow/deny decision.
pub fn claude_permission_decision_output(allow: bool, deny_message: Option<&str>) -> String {
    let decision = if allow {
        json!({ "behavior": "allow" })
    } else if let Some(msg) = deny_message.map(str::trim).filter(|m| !m.is_empty()) {
        json!({ "behavior": "deny", "message": msg })
    } else {
        json!({ "behavior": "deny" })
    };
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": decision,
        }
    })
    .to_string()
}

/// Default: a notification is never a permission prompt.
fn no_permission(_: &Value) -> bool {
    false
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Agents can invoke a login shell such as fish. Keep the POSIX parameter
/// expansion inside sh. Only static agent/event names enter the script;
/// the helper path and pane ID stay in the environment.
fn command(kind: &str, event: &str) -> String {
    format!("/bin/sh -c '{}'", posix_command(kind, event))
}

fn posix_command(kind: &str, event: &str) -> String {
    format!(
        r#"[ -n "$THURM_PANE_ID" ] && "${{THURM_BIN_DIR:+$THURM_BIN_DIR/}}thurm" agent-hook {kind} {event}; true"#
    )
}

/// Match the exact commands generated by Thurm. User scripts can mention
/// agent-hook without being managed hooks.
fn is_ours(hook: &Value, kind: &str, event: &str) -> bool {
    let Some(script) = hook.get("command").and_then(Value::as_str) else {
        return false;
    };
    hook["type"] == "command"
        && (script == command(kind, event)
            || script == posix_command(kind, event)
            || script
                == format!(r#"[ -n "$THURM_PANE_ID" ] && thurm agent-hook {kind} {event}; true"#))
}

fn unfiltered(agent: &HookAgent, native: &str, group: &Value) -> bool {
    // Both CLIs ignore the matcher on these events. Keep managed hooks
    // alongside their siblings when an explicit install upgrades them.
    if matches!(agent.kind, "codex" | "claude") && matches!(native, "Stop" | "UserPromptSubmit") {
        return true;
    }
    let matcher = &group["matcher"];
    matcher.is_null() || matches!(matcher.as_str(), Some("" | "*"))
}

fn managed_in(group: &Value, kind: &str, event: &str) -> bool {
    group["hooks"]
        .as_array()
        .is_some_and(|list| list.iter().any(|hook| is_ours(hook, kind, event)))
}

/// Upgrade the managed command in place, preserving its position and options.
fn update_commands(list: &mut Vec<Value>, kind: &str, event: &str, needed: &mut bool) {
    list.retain_mut(|hook| {
        if !is_ours(hook, kind, event) {
            return true;
        }
        if !std::mem::take(needed) {
            return false;
        }
        hook["command"] = Value::String(command(kind, event));
        true
    });
}

fn script_spec(format: HookFormat) -> Option<(&'static str, &'static str)> {
    match format {
        HookFormat::PiExtension => Some((PI_MARKER, PI_EXTENSION)),
        HookFormat::OpenCodePlugin => Some((OPENCODE_MARKER, OPENCODE_PLUGIN)),
        HookFormat::JsonMap | HookFormat::AntigravityHooks => None,
    }
}

fn apply_antigravity(agent: &HookAgent, settings: &str, install: bool) -> Result<String, String> {
    let mut root: Value = if settings.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(settings).map_err(|e| format!("hooks.json: {e}"))?
    };
    let obj = root.as_object_mut().ok_or("hooks.json is not an object")?;
    if install {
        let group = obj
            .entry("thurm")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .ok_or("\"thurm\" in hooks.json is not an object")?;
        for (native, ours) in agent.events {
            let list = group
                .entry(*native)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or_else(|| format!("thurm.{native} is not an array"))?;
            let mut needed = true;
            update_commands(list, agent.kind, ours, &mut needed);
            if !needed {
                continue;
            }
            list.push(json!({
                "type": "command",
                "command": command(agent.kind, ours),
                "timeout": 5
            }));
        }
    } else if let Some(group) = obj.get_mut("thurm").and_then(Value::as_object_mut) {
        for (native, ours) in agent.events {
            if let Some(list) = group.get_mut(*native).and_then(Value::as_array_mut) {
                list.retain(|h| !is_ours(h, agent.kind, ours));
                if list.is_empty() {
                    group.remove(*native);
                }
            }
        }
        if group.is_empty() {
            obj.remove("thurm");
        }
    }
    let mut out = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    out.push('\n');
    Ok(out)
}

/// `settings` (the file's text, empty if missing) with our hooks added (`install`) or
/// removed. Other settings and other hooks are left alone.
pub fn apply(agent: &HookAgent, settings: &str, install: bool) -> Result<String, String> {
    if let Some((marker, payload)) = script_spec(agent.format) {
        if !settings.is_empty() && !settings.contains(marker) {
            let verb = if install { "replacing" } else { "removing" };
            return Err(format!("thurm.js exists and isn't Thurm's; not {verb} it"));
        }
        return Ok(if install {
            payload.to_owned()
        } else {
            String::new()
        });
    }
    if agent.format == HookFormat::AntigravityHooks {
        return apply_antigravity(agent, settings, install);
    }
    apply_json_map(
        agent,
        settings,
        if install {
            HookUpdate::Install
        } else {
            HookUpdate::Remove
        },
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HookUpdate {
    Ensure,
    Install,
    Remove,
}

fn apply_json_map(agent: &HookAgent, settings: &str, update: HookUpdate) -> Result<String, String> {
    let mut root: Value = if settings.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(settings).map_err(|e| format!("settings.json: {e}"))?
    };
    let obj = root
        .as_object_mut()
        .ok_or("settings.json is not an object")?;
    let hooks = obj
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or("\"hooks\" is not an object")?;
    let mut added = false;
    for (native, event) in agent.events {
        let list = hooks
            .entry(*native)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| format!("hooks.{native} is not an array"))?;
        // Automatic repair must not invalidate an existing trust decision,
        // change a user-selected matcher or duplicate the hook on matching events.
        if update == HookUpdate::Ensure && list.iter().any(|g| managed_in(g, agent.kind, event)) {
            continue;
        }
        let mut needed = update != HookUpdate::Remove;
        let mut filtered = None;
        list.retain_mut(|group| {
            let default = unfiltered(agent, native, group);
            let Some(commands) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            if commands.is_empty() {
                return true;
            }
            if default {
                update_commands(commands, agent.kind, event, &mut needed);
            } else {
                commands.retain(|hook| {
                    if !is_ours(hook, agent.kind, event) {
                        return true;
                    }
                    if needed && filtered.is_none() {
                        filtered = Some(hook.clone());
                    }
                    false
                });
            }
            !commands.is_empty()
        });
        if needed {
            // An explicit install can move a filtered command into its own
            // unfiltered group. Keep its options and leave sibling hooks alone.
            let mut hook = filtered.unwrap_or_else(|| json!({"type":"command","timeout":5}));
            hook["command"] = Value::String(command(agent.kind, event));
            list.push(json!({"hooks":[hook]}));
            added = true;
        }
        if list.is_empty() {
            hooks.remove(*native);
        }
    }
    if update == HookUpdate::Ensure && !added {
        return Ok(settings.to_owned());
    }
    if hooks.is_empty() {
        obj.remove("hooks");
    }
    let mut out = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    out.push('\n');
    Ok(out)
}

/// How many of our current hook events `settings` has.
pub fn installed(agent: &HookAgent, settings: &str) -> usize {
    if let Some((_, payload)) = script_spec(agent.format) {
        return if settings == payload {
            agent.events.len()
        } else {
            0
        };
    }
    let Ok(root) = serde_json::from_str::<Value>(settings) else {
        return 0;
    };
    agent
        .events
        .iter()
        .filter(|(native, event)| {
            // Codex trusts commands by content. Don't invalidate a complete
            // installation at startup. Explicit installs update legacy commands.
            let current = |h: &Value| is_ours(h, agent.kind, event);
            if agent.format == HookFormat::AntigravityHooks {
                root["thurm"][native]
                    .as_array()
                    .is_some_and(|hooks| hooks.iter().any(current))
            } else {
                root["hooks"][native].as_array().is_some_and(|groups| {
                    groups
                        .iter()
                        .any(|g| unfiltered(agent, native, g) && managed_in(g, agent.kind, event))
                })
            }
        })
        .count()
}

/// What [`write`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Written {
    Unchanged,
    Changed,
}

fn write_script_extension(
    agent: &HookAgent,
    path: &Path,
    install: bool,
    marker: &str,
) -> Result<Written, String> {
    let io = |e: std::io::Error| format!("{}: {e}", path.display());
    let existed = path.exists() || std::fs::symlink_metadata(path).is_ok();
    let current = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io(e)),
    };
    if existed && !current.contains(marker) {
        let verb = if install { "replacing" } else { "removing" };
        return Err(format!(
            "{} exists and isn't Thurm's; not {verb} it",
            path.display()
        ));
    }
    if !install {
        if !existed {
            return Ok(Written::Unchanged);
        }
        std::fs::remove_file(path).map_err(io)?;
        return Ok(Written::Changed);
    }
    let updated = apply(agent, &current, true).map_err(|e| format!("{}: {e}", path.display()))?;
    if updated == current {
        return Ok(Written::Unchanged);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    crate::replace_file(path, updated.as_bytes()).map_err(io)?;
    Ok(Written::Changed)
}

/// Adds (`install`) or removes our hooks in `agent`'s file at `path`, keeping a one-time backup
/// of what was there (`*.json.thurm-backup`) and replacing the file atomically.
pub fn write_at(agent: &HookAgent, path: &Path, install: bool) -> Result<Written, String> {
    if let Some((marker, _)) = script_spec(agent.format) {
        return write_script_extension(agent, path, install, marker);
    }
    write_json_at(path, |current| apply(agent, current, install))
}

fn write_json_at(
    path: &Path,
    update: impl FnOnce(&str) -> Result<String, String>,
) -> Result<Written, String> {
    let io = |e: std::io::Error| format!("{}: {e}", path.display());
    let current = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io(e)),
    };
    let updated = update(&current)?;
    if updated == current {
        return Ok(Written::Unchanged);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    if !current.is_empty() {
        let backup = path.with_extension("json.thurm-backup");
        if !backup.exists() {
            // The settings may hold tokens: the backup is private.
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options
                .open(&backup)
                .and_then(|mut f| f.write_all(current.as_bytes()))
                .map_err(io)?;
        }
    }
    // A symlinked settings file stays a link, and the file keeps its permissions.
    crate::replace_file(path, updated.as_bytes()).map_err(io)?;
    Ok(Written::Changed)
}

/// The hook agent a command line starts (`claude …`, `/path/to/codex …`), if any.
pub fn agent_for_command(command: &[String]) -> Option<&'static HookAgent> {
    let program = Path::new(command.first()?).file_name()?.to_str()?;
    AGENTS.iter().find(|a| a.kind == program)
}

/// Installs `agent`'s hooks unless they all are there already. `Ok(true)`: the file changed.
pub fn ensure_at(agent: &HookAgent, path: &Path) -> Result<bool, String> {
    if agent.format == HookFormat::JsonMap {
        return write_json_at(path, |current| {
            apply_json_map(agent, current, HookUpdate::Ensure)
        })
        .map(|w| w == Written::Changed);
    }
    let current = std::fs::read_to_string(path).unwrap_or_default();
    if installed(agent, &current) == agent.events.len() {
        return Ok(false);
    }
    write_at(agent, path, true).map(|w| w == Written::Changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_is_idempotent_and_keeps_other_settings() {
        let existing = r#"{
  "model": "opus",
  "hooks": {
    "Stop": [{ "hooks": [{ "type": "command", "command": "say done" }] }]
  },
  "permissions": { "allow": ["Bash(ls)"] }
}"#;
        let once = apply(&AGENTS[0], existing, true).unwrap();
        let twice = apply(&AGENTS[0], &once, true).unwrap();
        assert_eq!(once, twice);
        assert_eq!(installed(&AGENTS[0], &once), CLAUDE_EVENTS.len());
        let v: Value = serde_json::from_str(&once).unwrap();
        assert_eq!(v["model"], "opus");
        assert_eq!(v["permissions"]["allow"][0], "Bash(ls)");
        // The user's own Stop hook survives, ours is added next to it.
        let stop = v["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "say done");
        // Key order is preserved.
        assert!(once.find("\"model\"").unwrap() < once.find("\"permissions\"").unwrap());

        let removed = apply(&AGENTS[0], &once, false).unwrap();
        assert_eq!(installed(&AGENTS[0], &removed), 0);
        let v: Value = serde_json::from_str(&removed).unwrap();
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert!(v["hooks"].get("SessionStart").is_none());
    }

    #[test]
    fn fresh_file_and_full_removal() {
        let out = apply(&AGENTS[0], "", true).unwrap();
        assert!(out.contains("agent-hook claude stop"));
        assert_eq!(apply(&AGENTS[0], &out, false).unwrap().trim(), "{}");
        assert!(apply(&AGENTS[0], "[1]", true).is_err());
    }

    #[test]
    fn codex_and_claude_entries_are_independent() {
        let codex = &AGENTS[1];
        let both = apply(codex, &apply(&AGENTS[0], "", true).unwrap(), true).unwrap();
        assert_eq!(installed(codex, &both), CODEX_EVENTS.len());
        assert_eq!(installed(&AGENTS[0], &both), CLAUDE_EVENTS.len());
        // Removing Codex leaves Claude's entries alone.
        let claude_only = apply(codex, &both, false).unwrap();
        assert_eq!(installed(codex, &claude_only), 0);
        assert_eq!(installed(&AGENTS[0], &claude_only), CLAUDE_EVENTS.len());
        assert!(both.contains("agent-hook codex stop"));
    }

    #[test]
    fn claude_install_includes_permission_request_and_upgrades_existing() {
        // Legacy settings with the original 6 Claude events (before PermissionRequest).
        let legacy = r#"{
  "hooks": {
    "SessionStart": [{ "hooks": [{ "type": "command", "command": "[ -n \"$THURM_PANE_ID\" ] && thurm agent-hook claude session-start; true" }] }],
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "[ -n \"$THURM_PANE_ID\" ] && thurm agent-hook claude prompt-submit; true" }] }],
    "Notification": [{ "hooks": [{ "type": "command", "command": "[ -n \"$THURM_PANE_ID\" ] && thurm agent-hook claude notification; true" }] }],
    "PostToolUse": [{ "hooks": [{ "type": "command", "command": "[ -n \"$THURM_PANE_ID\" ] && thurm agent-hook claude tool-complete; true" }] }],
    "Stop": [{ "hooks": [{ "type": "command", "command": "[ -n \"$THURM_PANE_ID\" ] && thurm agent-hook claude stop; true" }] }],
    "SessionEnd": [{ "hooks": [{ "type": "command", "command": "[ -n \"$THURM_PANE_ID\" ] && thurm agent-hook claude session-end; true" }] }]
  }
}"#;
        let claude = &AGENTS[0];
        assert_eq!(installed(claude, legacy), CLAUDE_EVENTS.len() - 1);
        let upgraded = apply(claude, legacy, true).unwrap();
        assert_eq!(installed(claude, &upgraded), CLAUDE_EVENTS.len());
        let v: Value = serde_json::from_str(&upgraded).unwrap();
        let cmd = v["hooks"]["PermissionRequest"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(cmd.contains("agent-hook claude permission-prompt"));
        assert_eq!(claude.normalize("PermissionRequest"), "permission-prompt");
    }

    #[test]
    fn format_claude_permission_request_handles_tools_and_fails_closed() {
        // Simple Bash with benign metadata formats cleanly as `Bash: <command>`.
        let bash = json!({
            "hook_event_name": "PermissionRequest",
            "tool_name": "Bash",
            "tool_input": {
                "command": "cargo test --workspace",
                "description": "Run test suite",
                "timeout": 120000
            }
        });
        assert!(is_claude_permission_request(&bash));
        assert_eq!(
            format_claude_permission_request(&bash).as_deref(),
            Some("Bash: cargo test --workspace")
        );

        // Multiline Bash command is preserved verbatim.
        let multiline_bash = json!({
            "hook_event_name": "PermissionRequest",
            "tool_name": "Bash",
            "tool_input": { "command": "set -e\ncargo test" }
        });
        assert_eq!(
            format_claude_permission_request(&multiline_bash).as_deref(),
            Some("Bash: set -e\ncargo test")
        );

        // Security-relevant flag (`dangerouslyDisableSandbox: true`) is never hidden.
        let unsandboxed = json!({
            "hook_event_name": "PermissionRequest",
            "tool_name": "Bash",
            "tool_input": {
                "command": "cargo test",
                "dangerouslyDisableSandbox": true
            }
        });
        let formatted_unsandboxed = format_claude_permission_request(&unsandboxed).unwrap();
        assert!(formatted_unsandboxed.starts_with("Bash: {"));
        assert!(formatted_unsandboxed.contains("\"dangerouslyDisableSandbox\":true"));

        // `dangerouslyDisableSandbox: false` is benign default -> plain form.
        let sandboxed = json!({
            "hook_event_name": "PermissionRequest",
            "tool_name": "Bash",
            "tool_input": {
                "command": "git status",
                "dangerouslyDisableSandbox": false,
                "run_in_background": false
            }
        });
        assert_eq!(
            format_claude_permission_request(&sandboxed).as_deref(),
            Some("Bash: git status")
        );

        // Bash missing or empty command fails closed.
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "Bash",
                "tool_input": {}
            })),
            None
        );
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "Bash",
                "tool_input": { "command": "   " }
            })),
            None
        );
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "Bash",
                "tool_input": { "command": "echo hi\0bad" }
            })),
            None
        );
        // Terminal control bytes (ESC, CR, BEL) in Bash commands fail closed.
        for bad_cmd in ["echo \x1b[31mred", "echo hi\rls", "\x1b]0;title\x07ls"] {
            assert_eq!(
                format_claude_permission_request(&json!({
                    "tool_name": "Bash",
                    "tool_input": { "command": bad_cmd }
                })),
                None,
                "control-byte Bash command must fail closed: {bad_cmd:?}"
            );
        }

        // File tools format cleanly as `<Tool>: <path>` and reject control chars or surrounding whitespace.
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "Edit",
                "tool_input": { "file_path": "/repo/src/lib.rs", "old_string": "a", "new_string": "b" }
            }))
            .as_deref(),
            Some("Edit: /repo/src/lib.rs")
        );
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "Write",
                "tool_input": { "file_path": "/repo/new.txt", "content": "hello" }
            }))
            .as_deref(),
            Some("Write: /repo/new.txt")
        );
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "Read",
                "tool_input": { "file_path": "/repo/Cargo.toml" }
            }))
            .as_deref(),
            Some("Read: /repo/Cargo.toml")
        );
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "NotebookEdit",
                "tool_input": { "notebook_path": "/repo/analysis.ipynb", "new_source": "x = 1" }
            }))
            .as_deref(),
            Some("NotebookEdit: /repo/analysis.ipynb")
        );
        for bad_path in ["/repo/a\nb.rs", "/repo/src/lib.rs ", " /repo/src/lib.rs"] {
            assert_eq!(
                format_claude_permission_request(&json!({
                    "tool_name": "Edit",
                    "tool_input": { "file_path": bad_path }
                })),
                None,
                "whitespace/control file_path must fail closed: {bad_path:?}"
            );
        }
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "NotebookEdit",
                "tool_input": { "notebook_path": "/repo/nb.ipynb " }
            })),
            None
        );

        // WebFetch and WebSearch.
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "WebFetch",
                "tool_input": { "url": "https://example.com/docs", "prompt": "summarize" }
            }))
            .as_deref(),
            Some("WebFetch: https://example.com/docs")
        );
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "WebSearch",
                "tool_input": { "query": "rust postcard enum encoding" }
            }))
            .as_deref(),
            Some("WebSearch: rust postcard enum encoding")
        );
        let scoped_search = format_claude_permission_request(&json!({
            "tool_name": "WebSearch",
            "tool_input": { "query": "rust", "allowed_domains": ["docs.rs"] }
        }))
        .unwrap();
        assert!(scoped_search.starts_with("WebSearch: {"));

        // MCP and other tools preserve compact JSON, but reject non-object tool_input.
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "mcp__github__create_issue",
                "tool_input": { "title": "bug" }
            }))
            .as_deref(),
            Some("mcp__github__create_issue: {\"title\":\"bug\"}")
        );
        for non_obj in [json!(["a", "b"]), json!("scalar"), json!(42), json!(true)] {
            assert_eq!(
                format_claude_permission_request(&json!({
                    "tool_name": "Glob",
                    "tool_input": non_obj
                })),
                None
            );
        }

        // Invalid tool names and oversized inputs fail closed (never truncated).
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "Bash: injected",
                "tool_input": { "command": "ls" }
            })),
            None
        );
        let huge = "a".repeat(MAX_CLAUDE_PERMISSION_REQUEST_BYTES + 1);
        assert_eq!(
            format_claude_permission_request(&json!({
                "tool_name": "Bash",
                "tool_input": { "command": huge }
            })),
            None
        );
        assert_eq!(
            claude_permission_fallback_message(&json!({
                "tool_name": "Bash",
                "tool_input": {}
            }))
            .as_deref(),
            Some("Claude needs your permission to use Bash")
        );

        // Notification payloads are not treated as PermissionRequest.
        assert!(!is_claude_permission_request(&json!({
            "hook_event_name": "Notification",
            "notification_type": "permission_prompt",
            "message": "Claude needs your permission to use Bash"
        })));
    }

    #[test]
    fn claude_permission_decision_output_matches_schema() {
        let allow: Value =
            serde_json::from_str(&claude_permission_decision_output(true, None)).unwrap();
        assert_eq!(
            allow,
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "PermissionRequest",
                    "decision": { "behavior": "allow" }
                }
            })
        );

        let deny: Value = serde_json::from_str(&claude_permission_decision_output(
            false,
            Some("Denied by Thurm policy rule 'no-push'"),
        ))
        .unwrap();
        assert_eq!(
            deny,
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "PermissionRequest",
                    "decision": {
                        "behavior": "deny",
                        "message": "Denied by Thurm policy rule 'no-push'"
                    }
                }
            })
        );

        let deny_no_msg: Value =
            serde_json::from_str(&claude_permission_decision_output(false, Some("  "))).unwrap();
        assert_eq!(
            deny_no_msg,
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "PermissionRequest",
                    "decision": { "behavior": "deny" }
                }
            })
        );
    }

    #[test]
    fn ensure_installs_once_and_backs_up() {
        let dir = std::env::temp_dir().join(format!("thurm-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(".claude/settings.json");
        // No directory yet (the agent never ran): created.
        assert!(ensure_at(&AGENTS[0], &path).unwrap());
        assert!(!ensure_at(&AGENTS[0], &path).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(installed(&AGENTS[0], &text), CLAUDE_EVENTS.len());
        assert!(!path.with_extension("json.thurm-backup").exists());

        // An existing file is kept as the backup.
        std::fs::write(&path, "{\"model\": \"opus\"}").unwrap();
        assert!(ensure_at(&AGENTS[0], &path).unwrap());
        let backup = std::fs::read_to_string(path.with_extension("json.thurm-backup")).unwrap();
        assert!(backup.contains("opus"));
        assert_eq!(
            write_at(&AGENTS[0], &path, false).unwrap(),
            Written::Changed
        );
        assert_eq!(
            write_at(&AGENTS[0], &path, false).unwrap(),
            Written::Unchanged
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewrites_keep_links_and_private_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("thurm-hooks-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dotfiles")).unwrap();
        // A private settings file, linked from where the agent reads it.
        let real = dir.join("dotfiles/settings.json");
        std::fs::write(&real, r#"{"apiKeyHelper": "secret"}"#).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("settings.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(write_at(&AGENTS[0], &link, true).unwrap(), Written::Changed);
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            installed(&AGENTS[0], &std::fs::read_to_string(&real).unwrap()),
            CLAUDE_EVENTS.len()
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&real), 0o600);
        assert_eq!(mode(&link.with_extension("json.thurm-backup")), 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn agents_from_command_lines() {
        let cmd = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            agent_for_command(&cmd(&["claude", "--resume"])).map(|a| a.kind),
            Some("claude")
        );
        assert_eq!(
            agent_for_command(&cmd(&["/opt/bin/codex"])).map(|a| a.kind),
            Some("codex")
        );
        assert_eq!(
            agent_for_command(&cmd(&["pi", "--continue"])).map(|a| a.kind),
            Some("pi")
        );
        assert_eq!(
            agent_for_command(&cmd(&["agy", "--continue"])).map(|a| a.kind),
            Some("agy")
        );
        assert_eq!(
            agent_for_command(&cmd(&["opencode", "--continue"])).map(|a| a.kind),
            Some("opencode")
        );
        assert!(agent_for_command(&cmd(&["bash"])).is_none());
        assert!(agent_for_command(&[]).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn command_hooks_survive_the_agent_shell_and_quoted_helper_directory() {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        use std::process::{Command, Stdio};

        let dir =
            std::env::temp_dir().join(format!("thurm hook '$ $(false) {}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let fallback = dir.join("bin");
        std::fs::create_dir(&fallback).unwrap();
        for (parent, marker) in [(&dir, "configured"), (&fallback, "path")] {
            let mut helper = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o700)
                .open(parent.join("thurm"))
                .unwrap();
            writeln!(helper, "#!/bin/sh\nprintf '{marker} %s\\n' \"$*\"\ncat").unwrap();
        }
        let payload = dir.join("input");
        std::fs::write(&payload, r#"{"prompt":"$(false)"}"#).unwrap();
        let mut paths = vec![fallback];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path = std::env::join_paths(paths).unwrap();
        for (shell, flags) in [
            ("/bin/sh", &[][..]),
            ("fish", &["--no-config"]),
            ("zsh", &["-f"]),
            ("bash", &["--noprofile", "--norc"]),
        ] {
            for (kind, event) in [
                ("codex", "prompt-submit"),
                ("claude", "stop"),
                ("agy", "session-start"),
            ] {
                for (pane, bin_dir) in [(true, true), (true, false), (false, true)] {
                    let mut cmd = Command::new(shell);
                    cmd.args(flags)
                        .arg("-c")
                        .arg(command(kind, event))
                        .stdin(Stdio::from(std::fs::File::open(&payload).unwrap()))
                        .env_clear()
                        .env("PATH", &path)
                        .env("HOME", &dir);
                    if pane {
                        cmd.env("THURM_PANE_ID", "7");
                    }
                    if bin_dir {
                        cmd.env("THURM_BIN_DIR", &dir);
                    }
                    let out = match cmd.output() {
                        Ok(out) => out,
                        Err(e)
                            if shell != "/bin/sh"
                                && !(shell == "fish"
                                    && std::env::var_os("THURM_TEST_REQUIRE_FISH").is_some())
                                && e.kind() == std::io::ErrorKind::NotFound =>
                        {
                            break;
                        }
                        Err(e) => panic!("cannot start {shell}: {e}"),
                    };
                    assert!(
                        out.status.success(),
                        "{shell}: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    let expected = if pane {
                        let marker = if bin_dir { "configured" } else { "path" };
                        format!("{marker} agent-hook {kind} {event}\n{{\"prompt\":\"$(false)\"}}")
                    } else {
                        String::new()
                    };
                    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected, "{shell}");
                }
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn automatic_install_fills_only_missing_codex_events() {
        let codex = &AGENTS[1];
        let path = std::env::temp_dir().join(format!("thurm-partial-hooks-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let settings = path.join("hooks.json");
        let trusted = json!({
            "type":"command", "command":posix_command("codex", "stop"), "timeout":17
        });
        let original = json!({"hooks":{"Stop":[{"hooks":[trusted.clone()]}]}});
        std::fs::write(&settings, original.to_string()).unwrap();
        assert!(ensure_at(codex, &settings).unwrap());
        let updated = std::fs::read_to_string(&settings).unwrap();
        assert_eq!(installed(codex, &updated), codex.events.len());
        let value: Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(value["hooks"]["Stop"], original["hooks"]["Stop"]);
        assert!(!ensure_at(codex, &settings).unwrap());
        assert_eq!(write_at(codex, &settings, true).unwrap(), Written::Changed);
        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        let stop = &value["hooks"]["Stop"][0]["hooks"][0];
        assert_eq!(stop["command"], command("codex", "stop"));
        assert_eq!(stop["timeout"], 17);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn ignored_hook_matchers_count_and_upgrade_in_place() {
        for agent in [&AGENTS[1], &AGENTS[0]] {
            for (native, event) in [("Stop", "stop"), ("UserPromptSubmit", "prompt-submit")] {
                let mut root: Value =
                    serde_json::from_str(&apply(agent, "", true).unwrap()).unwrap();
                let group = &mut root["hooks"][native][0];
                group["matcher"] = json!("has-no-effect");
                group["hooks"][0]["command"] = json!(posix_command(agent.kind, event));
                group["hooks"][0]["timeout"] = json!(17);
                let user = json!({"type":"command", "command":"echo hello"});
                group["hooks"].as_array_mut().unwrap().push(user);
                let original = root.to_string();
                assert_eq!(installed(agent, &original), agent.events.len(), "{native}");
                assert_eq!(
                    apply_json_map(agent, &original, HookUpdate::Ensure).unwrap(),
                    original
                );
                let upgraded = apply(agent, &original, true).unwrap();
                root["hooks"][native][0]["hooks"][0]["command"] = json!(command(agent.kind, event));
                assert_eq!(serde_json::from_str::<Value>(&upgraded).unwrap(), root);
                assert_eq!(apply(agent, &upgraded, true).unwrap(), upgraded);
            }
        }
    }

    #[test]
    fn filtered_groups_cannot_satisfy_default_hook_installation() {
        for agent in [&AGENTS[0], &AGENTS[1]] {
            let mut root: Value = serde_json::from_str(&apply(agent, "", true).unwrap()).unwrap();
            let start = &mut root["hooks"]["SessionStart"][0];
            start["matcher"] = json!("resume");
            let user = json!({"type":"command", "command":"echo hello"});
            start["hooks"][0]["timeout"] = json!(11);
            start["hooks"][0]["command"] = json!(posix_command(agent.kind, "session-start"));
            start["hooks"].as_array_mut().unwrap().push(user.clone());
            let filtered = root.to_string();
            assert_eq!(installed(agent, &filtered), agent.events.len() - 1);
            // Automatic repair leaves intentional filters and their trust untouched.
            assert_eq!(
                apply_json_map(agent, &filtered, HookUpdate::Ensure).unwrap(),
                filtered
            );
            let installed_text = apply(agent, &filtered, true).unwrap();
            let updated: Value = serde_json::from_str(&installed_text).unwrap();
            let groups = updated["hooks"]["SessionStart"].as_array().unwrap();
            assert_eq!(groups.len(), 2);
            assert_eq!(groups[0], json!({"matcher":"resume", "hooks":[user]}));
            assert!(groups[1].get("matcher").is_none());
            assert_eq!(groups[1]["hooks"][0]["timeout"], 11);
            assert_eq!(
                groups[1]["hooks"][0]["command"],
                command(agent.kind, "session-start")
            );
            assert_eq!(installed(agent, &installed_text), agent.events.len());
            assert_eq!(apply(agent, &installed_text, true).unwrap(), installed_text);
        }
    }

    #[test]
    fn existing_posix_hooks_are_upgraded_without_duplicating_or_removing_user_commands() {
        let codex = &AGENTS[1];
        let mut root = json!({"hooks":{}});
        for (native, event) in codex.events {
            let old = format!(
                r#"[ -n "$THURM_PANE_ID" ] && "${{THURM_BIN_DIR:+$THURM_BIN_DIR/}}thurm" agent-hook codex {event}; true"#
            );
            root["hooks"][native] =
                json!([{"hooks":[{"type":"command","command":old,"timeout":5}]}]);
        }
        let unrelated = json!({"type":"command","command":"echo 'thurm agent-hook codex stop'"});
        root["hooks"]["Stop"][0]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(unrelated.clone());
        let path = std::env::temp_dir().join(format!("thurm-migrate-hooks-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let settings = path.join("hooks.json");
        std::fs::write(&settings, root.to_string()).unwrap();
        assert!(!ensure_at(codex, &settings).unwrap());
        assert_eq!(
            std::fs::read_to_string(&settings).unwrap(),
            root.to_string()
        );
        assert_eq!(write_at(codex, &settings, true).unwrap(), Written::Changed);
        assert!(!ensure_at(codex, &settings).unwrap());
        let migrated = std::fs::read_to_string(&settings).unwrap();
        assert_eq!(installed(codex, &migrated), codex.events.len());
        let value: Value = serde_json::from_str(&migrated).unwrap();
        for (native, event) in codex.events {
            let hooks: Vec<&Value> = value["hooks"][native]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|v| v["hooks"].as_array().unwrap())
                .collect();
            assert_eq!(hooks.len(), 1 + usize::from(*native == "Stop"));
            assert!(
                hooks
                    .iter()
                    .any(|hook| hook["command"] == command(codex.kind, event))
            );
        }
        let removed = apply(codex, &migrated, false).unwrap();
        let after: Value = serde_json::from_str(&removed).unwrap();
        assert_eq!(after["hooks"]["Stop"][0]["hooks"], json!([unrelated]));
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn command_is_guarded() {
        let c = command("claude", "stop");
        assert!(c.starts_with(r#"/bin/sh -c '[ -n "$THURM_PANE_ID" ]"#));
        assert!(c.ends_with("; true'"));
        assert_eq!(AGENTS[0].normalize("UserPromptSubmit"), "prompt-submit");
        assert_eq!(AGENTS[0].normalize("stop"), "stop");
    }

    #[test]
    fn permission_prompts_are_told_apart() {
        let claude = &AGENTS[0];
        let payload = |t: &str| json!({ "notification_type": t, "message": "…" });
        assert_eq!(
            claude.hook_event("Notification", &payload("permission_prompt")),
            "permission-prompt"
        );
        assert_eq!(
            claude.hook_event("notification", &payload("idle_prompt")),
            "notification"
        );
        assert_eq!(
            claude.hook_event("Notification", &json!({})),
            "notification"
        );
        // Only notifications are reclassified.
        assert_eq!(
            claude.hook_event("Stop", &payload("permission_prompt")),
            "stop"
        );
    }

    #[test]
    fn an_agent_brings_its_own_settings_and_classifier() {
        fn settings() -> PathBuf {
            PathBuf::from("/tmp/example/hooks.json")
        }
        fn permission(payload: &Value) -> bool {
            payload.get("kind") == Some(&json!("ask"))
        }
        const EVENTS: &[(&str, &str)] =
            &[("SessionStart", "session-start"), ("Ask", "notification")];
        let agent = HookAgent {
            kind: "example",
            name: "Example",
            format: HookFormat::JsonMap,
            events: EVENTS,
            settings,
            permission,
            context_json: false,
            native_titles: false,
        };
        assert_eq!(
            agent.settings_path(),
            PathBuf::from("/tmp/example/hooks.json")
        );
        assert_eq!(agent.normalize("session-start"), "session-start");
        assert_eq!(agent.normalize("Ask"), "notification");
        assert_eq!(
            agent.hook_event("Ask", &json!({ "kind": "ask" })),
            "permission-prompt"
        );
        assert_eq!(
            agent.hook_event("Ask", &json!({ "kind": "note" })),
            "notification"
        );
        assert!(!agent.reports_turns());
        assert_eq!(agent.session_output("in pane 7"), "in pane 7");
        let agent = HookAgent {
            context_json: true,
            ..agent
        };
        let out: Value = serde_json::from_str(&agent.session_output("in \"pane\" 7")).unwrap();
        assert_eq!(
            out.pointer("/hookSpecificOutput/additionalContext"),
            Some(&json!("in \"pane\" 7"))
        );
        assert!(reports_turns("claude"));
        assert!(reports_turns("codex"));
        assert!(reports_turns("pi"));
        assert!(reports_turns("agy"));
        assert!(reports_turns("opencode"));
    }

    #[test]
    fn antigravity_hooks_use_flat_named_entries_and_inject_steps() {
        let agy = AGENTS.iter().find(|a| a.kind == "agy").unwrap();
        let existing = r#"{
  "my-linter": {
    "PostToolUse": [
      { "matcher": "run_command", "hooks": [{ "type": "command", "command": "./lint.sh" }] }
    ]
  }
}"#;
        let once = apply(agy, existing, true).unwrap();
        let twice = apply(agy, &once, true).unwrap();
        assert_eq!(once, twice);
        assert_eq!(installed(agy, &once), AGY_EVENTS.len());
        let v: Value = serde_json::from_str(&once).unwrap();
        // Existing user hook stays untouched.
        assert_eq!(
            v["my-linter"]["PostToolUse"][0]["matcher"],
            json!("run_command")
        );
        // Non-tool events use flat command objects directly (not nested under `hooks`).
        let pre = &v["thurm"]["PreInvocation"][0];
        assert_eq!(pre["type"], json!("command"));
        assert!(
            pre["command"]
                .as_str()
                .unwrap()
                .contains("agent-hook agy prompt-submit")
        );
        assert!(pre.get("hooks").is_none());

        // SessionStart output uses Antigravity's injectSteps contract.
        let out: Value = serde_json::from_str(&agy.session_output("in pane 3")).unwrap();
        assert_eq!(
            out.pointer("/injectSteps/0/systemMessage/systemMessage"),
            Some(&json!("in pane 3"))
        );

        // Uninstall removes only our "thurm" hook group.
        let removed = apply(agy, &once, false).unwrap();
        assert_eq!(installed(agy, &removed), 0);
        let v: Value = serde_json::from_str(&removed).unwrap();
        assert!(v.get("thurm").is_none());
        assert!(v.get("my-linter").is_some());
    }

    #[test]
    fn pi_extension_install_upgrade_remove_and_protect_other() {
        let pi = AGENTS.iter().find(|a| a.kind == "pi").unwrap();
        let dir = std::env::temp_dir().join(format!("thurm-pi-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("extensions/thurm.js");

        // Fresh install creates directories and writes the extension.
        assert_eq!(installed(pi, ""), 0);
        assert!(ensure_at(pi, &path).unwrap());
        assert!(!ensure_at(pi, &path).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(installed(pi, &text), PI_EVENTS.len());
        assert!(text.contains(PI_MARKER));

        // Outdated version of our extension is replaced.
        std::fs::write(
            &path,
            "// thurm-pi-extension: 0\nexport default () => {};\n",
        )
        .unwrap();
        assert_eq!(installed(pi, &std::fs::read_to_string(&path).unwrap()), 0);
        assert!(ensure_at(pi, &path).unwrap());
        assert_eq!(
            installed(pi, &std::fs::read_to_string(&path).unwrap()),
            PI_EVENTS.len()
        );

        // Uninstall removes the file completely and is idempotent.
        assert_eq!(write_at(pi, &path, false).unwrap(), Written::Changed);
        assert!(!path.exists());
        assert_eq!(write_at(pi, &path, false).unwrap(), Written::Unchanged);

        // A user's own thurm.js without our marker is left untouched (including zero-byte files).
        std::fs::write(&path, "export default function () {}\n").unwrap();
        assert!(write_at(pi, &path, true).is_err());
        assert!(write_at(pi, &path, false).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "export default function () {}\n"
        );
        std::fs::write(&path, "").unwrap();
        assert!(write_at(pi, &path, true).is_err());
        assert!(write_at(pi, &path, false).is_err());
        assert!(path.exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_plugin_install_upgrade_remove_and_protect_other() {
        let opencode = AGENTS.iter().find(|a| a.kind == "opencode").unwrap();
        assert!(opencode.native_titles);
        assert!(opencode.reports_turns());

        let dir = std::env::temp_dir().join(format!("thurm-opencode-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("plugins/thurm.js");

        // XDG config path resolution.
        assert_eq!(
            opencode_config_dir_from(None, None, Path::new("/home/u")),
            PathBuf::from("/home/u/.config/opencode")
        );
        assert_eq!(
            opencode_config_dir_from(
                None,
                Some(std::ffi::OsStr::new("/xdg")),
                Path::new("/home/u")
            ),
            PathBuf::from("/xdg/opencode")
        );
        assert_eq!(
            opencode_config_dir_from(
                Some(std::ffi::OsStr::new("/custom/oc")),
                Some(std::ffi::OsStr::new("/xdg")),
                Path::new("/home/u")
            ),
            PathBuf::from("/custom/oc")
        );

        // Fresh install creates directories and writes the plugin.
        assert_eq!(installed(opencode, ""), 0);
        assert!(ensure_at(opencode, &path).unwrap());
        assert!(!ensure_at(opencode, &path).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(installed(opencode, &text), OPENCODE_EVENTS.len());
        assert!(text.contains(OPENCODE_MARKER));
        assert!(text.contains("export const ThurmPlugin"));
        assert!(text.contains("export default ThurmPlugin"));

        // Outdated version of our plugin is replaced.
        std::fs::write(
            &path,
            "// thurm-opencode-plugin: 0\nexport default async () => ({});\n",
        )
        .unwrap();
        assert_eq!(
            installed(opencode, &std::fs::read_to_string(&path).unwrap()),
            0
        );
        assert!(ensure_at(opencode, &path).unwrap());
        assert_eq!(
            installed(opencode, &std::fs::read_to_string(&path).unwrap()),
            OPENCODE_EVENTS.len()
        );

        // Uninstall removes the file completely and is idempotent.
        assert_eq!(write_at(opencode, &path, false).unwrap(), Written::Changed);
        assert!(!path.exists());
        assert_eq!(
            write_at(opencode, &path, false).unwrap(),
            Written::Unchanged
        );

        // A user's own thurm.js without our marker is left untouched (including zero-byte files).
        std::fs::write(&path, "export default async () => ({});\n").unwrap();
        assert!(write_at(opencode, &path, true).is_err());
        assert!(write_at(opencode, &path, false).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "export default async () => ({});\n"
        );
        std::fs::write(&path, "").unwrap();
        assert!(write_at(opencode, &path, true).is_err());
        assert!(write_at(opencode, &path, false).is_err());
        assert!(path.exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn opencode_plugin_js_behavior_and_regressions() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let runtimes: Vec<&str> = ["node", "bun"]
            .into_iter()
            .filter(|rt| {
                Command::new(rt)
                    .arg("--version")
                    .output()
                    .is_ok_and(|o| o.status.success())
            })
            .collect();
        if runtimes.is_empty() {
            eprintln!("no node or bun runtime here; skipped");
            return;
        }

        let dir = std::env::temp_dir().join(format!("thurm-opencode-js-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let _cleanup = Cleanup(dir.clone());

        let plugin_path = dir.join("thurm.mjs");
        std::fs::write(&plugin_path, OPENCODE_PLUGIN).unwrap();

        let mock_cli_path = dir.join("mock-cli.mjs");
        std::fs::write(
            &mock_cli_path,
            r##"import fs from "node:fs";
const args = process.argv.slice(2);
const chunks = [];
for await (const chunk of process.stdin) chunks.push(chunk);
const raw = Buffer.concat(chunks).toString("utf8").trim();
const payload = raw ? JSON.parse(raw) : {};
const delay = Number(process.env.MOCK_DELAY_MS || "0");
if (delay > 0) {
  await new Promise((r) => setTimeout(r, delay));
}
fs.appendFileSync(process.env.MOCK_LOG, JSON.stringify({ args, payload }) + "\n");
if (args[0] === "agent-hook" && args[1] === "opencode" && args[2] === "session-start") {
  process.stdout.write("# thurm session context\n");
}
"##,
        )
        .unwrap();

        let mock_bin = dir.join("bin/thurm");
        std::fs::write(
            &mock_bin,
            "#!/bin/sh\nexec \"$MOCK_RUNTIME\" \"$MOCK_CLI\" \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let test_path = dir.join("test.mjs");
        std::fs::write(
            &test_path,
            r##"import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const baseDir = process.argv[2];
const pluginUrl = pathToFileURL(path.join(baseDir, "thurm.mjs")).href;
const { ThurmPlugin, default: DefaultPlugin } = await import(pluginUrl);
assert.equal(ThurmPlugin, DefaultPlugin);

function resetCase(name) {
  const caseDir = path.join(baseDir, name);
  fs.rmSync(caseDir, { recursive: true, force: true });
  fs.mkdirSync(caseDir, { recursive: true });
  const stateDir = path.join(caseDir, "state");
  const logFile = path.join(caseDir, "calls.log");
  fs.mkdirSync(stateDir, { recursive: true });
  fs.writeFileSync(logFile, "");
  process.env.XDG_STATE_HOME = stateDir;
  process.env.MOCK_LOG = logFile;
  process.env.MOCK_DELAY_MS = "0";
  return { caseDir, stateDir, logFile };
}

function readCalls(logFile) {
  const raw = fs.readFileSync(logFile, "utf8").trim();
  if (!raw) return [];
  return raw.split("\n").map((line) => JSON.parse(line));
}

function readJsonl(stateDir, sid) {
  const p = path.join(stateDir, "thurm", "opencode", `${sid}.jsonl`);
  if (!fs.existsSync(p)) return [];
  return fs
    .readFileSync(p, "utf8")
    .trim()
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

// 1. No-op outside Thurm panes
delete process.env.THURM_PANE_ID;
assert.deepEqual(await ThurmPlugin({}), {});

process.env.THURM_PANE_ID = "42";
process.env.THURM_BIN_DIR = path.join(baseDir, "bin");

// 2. Bug 1: AssistantMessage.parentID and chat.message parentID must NOT blackhole root session
{
  const { stateDir, logFile } = resetCase("bug1_assistant_parent_id");
  const plugin = await ThurmPlugin({});
  await plugin.event({
    event: { type: "session.created", properties: { info: { id: "ses_real" } } },
  });
  await plugin["chat.message"](
    { sessionID: "ses_real" },
    {
      message: { id: "msg_user_1", sessionID: "ses_real", role: "user", parentID: "msg_prev" },
      parts: [{ type: "text", text: "Fix the bug" }],
    },
  );
  await plugin.event({
    event: {
      type: "message.updated",
      properties: {
        info: {
          id: "msg_asst_1",
          sessionID: "ses_real",
          role: "assistant",
          parentID: "msg_user_1",
        },
      },
    },
  });
  await plugin.event({
    event: {
      type: "message.part.updated",
      properties: {
        part: {
          id: "prt_1",
          sessionID: "ses_real",
          messageID: "msg_asst_1",
          type: "text",
          text: "Root reply intact",
          time: { start: 10, end: 20 },
        },
      },
    },
  });
  await plugin.event({
    event: {
      type: "message.part.updated",
      properties: {
        part: {
          id: "prt_tool_1",
          sessionID: "ses_real",
          messageID: "msg_asst_1",
          type: "tool",
          callID: "call_1",
          tool: "bash",
          state: { status: "running", input: { command: "echo hi" }, time: { start: 30 } },
        },
      },
    },
  });
  await plugin.event({
    event: {
      type: "message.part.updated",
      properties: {
        part: {
          id: "prt_tool_1",
          sessionID: "ses_real",
          messageID: "msg_asst_1",
          type: "tool",
          callID: "call_1",
          tool: "bash",
          state: { status: "completed", title: "Ran echo", output: "hi\n", time: { start: 30, end: 40 } },
        },
      },
    },
  });
  await plugin.event({
    event: {
      type: "session.updated",
      properties: { info: { id: "ses_real", title: "Fix auth bug" } },
    },
  });
  // Duplicate title should be suppressed
  await plugin.event({
    event: {
      type: "session.updated",
      properties: { info: { id: "ses_real", title: "Fix auth bug" } },
    },
  });
  await plugin.event({
    event: {
      type: "session.status",
      properties: { sessionID: "ses_real", status: { type: "idle" } },
    },
  });
  await plugin.event({
    event: { type: "session.idle", properties: { sessionID: "ses_real" } },
  });
  // Wait for queued fire-and-forget hooks (prompt-submit, session-title, stop) to finish
  const deadline = Date.now() + 2000;
  while (readCalls(logFile).length < 4 && Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 10));
  }

  const recs = readJsonl(stateDir, "ses_real");
  assert.deepEqual(
    recs.map((r) => r.type),
    ["opencode.part", "opencode.tool_call", "opencode.tool_result", "ai-title"],
  );
  assert.equal(recs[0].role, "assistant");
  assert.equal(recs[0].text, "Root reply intact");
  assert.equal(recs[3].aiTitle, "Fix auth bug");

  const events = readCalls(logFile).map((c) => c.args[2]);
  assert.deepEqual(events, ["session-start", "prompt-submit", "session-title", "stop"]);
}

// 3. Bug 2: empty part.text === "" with props.delta AND message.part.delta
{
  const { stateDir } = resetCase("bug2_empty_part_text_and_part_delta");
  const plugin = await ThurmPlugin({});
  await plugin.event({
    event: { type: "session.created", properties: { info: { id: "ses_delta" } } },
  });
  await plugin.event({
    event: {
      type: "message.updated",
      properties: {
        info: { id: "msg_a1", sessionID: "ses_delta", role: "assistant", parentID: "msg_u1" },
      },
    },
  });
  // Empty part.text with props.delta
  await plugin.event({
    event: {
      type: "message.part.updated",
      properties: {
        part: { id: "prt_d1", sessionID: "ses_delta", messageID: "msg_a1", type: "text", text: "" },
        delta: "Hello ",
      },
    },
  });
  await plugin.event({
    event: {
      type: "message.part.updated",
      properties: {
        part: {
          id: "prt_d1",
          sessionID: "ses_delta",
          messageID: "msg_a1",
          type: "text",
          text: "",
          time: { end: 100 },
        },
        delta: "world",
      },
    },
  });
  // OpenCode v1.2+ message.part.delta on a reasoning part initialized with empty text
  await plugin.event({
    event: {
      type: "message.part.updated",
      properties: {
        part: {
          id: "prt_d2",
          sessionID: "ses_delta",
          messageID: "msg_a1",
          type: "reasoning",
          text: "",
        },
      },
    },
  });
  await plugin.event({
    event: {
      type: "message.part.delta",
      properties: {
        sessionID: "ses_delta",
        messageID: "msg_a1",
        partID: "prt_d2",
        field: "text",
        delta: "Think ",
      },
    },
  });
  await plugin.event({
    event: {
      type: "message.part.delta",
      properties: {
        sessionID: "ses_delta",
        messageID: "msg_a1",
        partID: "prt_d2",
        field: "other",
        delta: "IGNORED",
      },
    },
  });
  await plugin.event({
    event: {
      type: "message.part.delta",
      properties: {
        sessionID: "ses_delta",
        messageID: "msg_a1",
        partID: "prt_d2",
        field: "text",
        delta: "deep",
      },
    },
  });
  // Final empty part.text without delta must preserve accumulated delta text
  await plugin.event({
    event: {
      type: "message.part.updated",
      properties: {
        part: {
          id: "prt_d2",
          sessionID: "ses_delta",
          messageID: "msg_a1",
          type: "reasoning",
          text: "",
          time: { end: 200 },
        },
      },
    },
  });
  // Standalone message.part.delta flushed on session.idle
  await plugin.event({
    event: {
      type: "message.part.delta",
      properties: {
        sessionID: "ses_delta",
        messageID: "msg_a1",
        partID: "prt_d3",
        field: "text",
        delta: "Standalone delta",
      },
    },
  });
  await plugin.event({
    event: { type: "session.idle", properties: { sessionID: "ses_delta" } },
  });

  const recs = readJsonl(stateDir, "ses_delta");
  assert.equal(recs.length, 3);
  assert.deepEqual(
    recs.map((r) => [r.partID, r.partType, r.text]),
    [
      ["prt_d1", "text", "Hello world"],
      ["prt_d2", "reasoning", "Think deep"],
      ["prt_d3", "text", "Standalone delta"],
    ],
  );
}

// 4. Bug 3: concurrent session.created + system.transform race and reverse ordering
{
  const { logFile } = resetCase("bug3_concurrent_race");
  process.env.MOCK_DELAY_MS = "80";
  const plugin = await ThurmPlugin({});
  const sysOut = { system: ["base"] };
  await Promise.all([
    plugin.event({
      event: { type: "session.created", properties: { info: { id: "ses_race" } } },
    }),
    plugin["experimental.chat.system.transform"]({ sessionID: "ses_race" }, sysOut),
  ]);
  assert.deepEqual(sysOut.system, ["base", "# thurm session context"]);
  assert.deepEqual(
    readCalls(logFile).map((c) => c.args[2]),
    ["session-start"],
  );
}
{
  const { logFile } = resetCase("bug3_reverse_order");
  const plugin = await ThurmPlugin({});
  const sysOut = { system: ["base"] };
  await plugin["experimental.chat.system.transform"]({}, sysOut);
  await plugin.event({
    event: { type: "session.created", properties: { info: { id: "ses_rev" } } },
  });
  assert.deepEqual(sysOut.system, ["base", "# thurm session context"]);
  assert.deepEqual(
    readCalls(logFile).map((c) => c.args[2]),
    ["session-start"],
  );
  // Switching to a second root session DOES start a new session
  await plugin.event({
    event: { type: "session.created", properties: { info: { id: "ses_rev_2" } } },
  });
  assert.deepEqual(
    readCalls(logFile).map((c) => [c.args[2], c.payload.session_id]),
    [
      ["session-start", null ?? undefined],
      ["session-start", "ses_rev_2"],
    ].map(([ev, sid]) => (sid === undefined ? [ev, undefined] : [ev, sid])),
  );
}

// 5. Child sessions & defensive event(null) & symlink protection
{
  const { stateDir, logFile, caseDir } = resetCase("child_and_defensive");
  const victim = path.join(caseDir, "victim.txt");
  fs.writeFileSync(victim, "UNTOUCHED\n");
  const openCodeState = path.join(stateDir, "thurm", "opencode");
  fs.mkdirSync(openCodeState, { recursive: true });
  fs.symlinkSync(victim, path.join(openCodeState, "ses_sym.jsonl"));

  const plugin = await ThurmPlugin({});
  await plugin.event(null);
  await plugin.event(undefined);
  await plugin.event({});
  await plugin.event({ event: null });
  await plugin.event({ event: { type: "message.updated", properties: null } });

  await plugin.event({
    event: { type: "session.created", properties: { info: { id: "ses_root" } } },
  });
  await plugin.event({
    event: {
      type: "session.created",
      properties: { info: { id: "ses_child", parentID: "ses_root" } },
    },
  });
  await plugin.event({
    event: {
      type: "message.part.updated",
      properties: {
        part: {
          id: "prt_c1",
          sessionID: "ses_child",
          messageID: "msg_c1",
          type: "text",
          text: "Child secret",
          time: { end: 10 },
        },
      },
    },
  });
  await plugin.event({
    event: { type: "session.idle", properties: { sessionID: "ses_child" } },
  });
  await plugin.event({
    event: {
      type: "session.updated",
      properties: { info: { id: "ses_child_2", parentID: "ses_root", title: "Subagent" } },
    },
  });
  await plugin.event({
    event: {
      type: "permission.asked",
      properties: { sessionID: "ses_child_2", title: "bash" },
    },
  });
  await plugin.event({
    event: {
      type: "message.part.delta",
      properties: {
        sessionID: "ses_child_2",
        messageID: "msg_c2",
        partID: "prt_c2",
        field: "text",
        delta: "Child delta",
      },
    },
  });

  // Fresh plugin whose root session is "ses_sym": appendRecord must refuse symlink via O_NOFOLLOW
  const symPlugin = await ThurmPlugin({});
  await symPlugin.event({
    event: { type: "session.created", properties: { info: { id: "ses_sym" } } },
  });
  await symPlugin.event({
    event: {
      type: "message.part.updated",
      properties: {
        part: {
          id: "prt_sym",
          sessionID: "ses_sym",
          messageID: "msg_s1",
          type: "text",
          text: "Should not overwrite",
          time: { end: 10 },
        },
      },
    },
  });

  assert.equal(fs.readFileSync(victim, "utf8"), "UNTOUCHED\n");
  assert.deepEqual(readJsonl(stateDir, "ses_root"), []);
  assert.deepEqual(
    readCalls(logFile).map((c) => c.args[2]),
    ["session-start", "session-start"],
  );
}

// 6. Bound oversized tool input/output/error and prune stale *.jsonl transcripts on session.created
{
  const { stateDir, caseDir } = resetCase("clip_and_prune");
  const openCodeState = path.join(stateDir, "thurm", "opencode");
  fs.mkdirSync(openCodeState, { recursive: true });

  // Stale (>7 days old) file should be pruned on session.created
  const stalePath = path.join(openCodeState, "ses_stale_age.jsonl");
  fs.writeFileSync(stalePath, "{}\n");
  const eightDaysAgo = new Date(Date.now() - 8 * 24 * 60 * 60 * 1000);
  fs.utimesSync(stalePath, eightDaysAgo, eightDaysAgo);

  // Active session's existing file must NOT be pruned even if older than 7 days
  const activePath = path.join(openCodeState, "ses_clipped.jsonl");
  fs.writeFileSync(activePath, "");
  fs.utimesSync(activePath, eightDaysAgo, eightDaysAgo);

  // Create 70 recent files; only 63 newest other files + active should remain (64 total)
  const nowSec = Date.now() / 1000;
  for (let i = 0; i < 70; i++) {
    const p = path.join(openCodeState, `ses_recent_${String(i).padStart(2, "0")}.jsonl`);
    fs.writeFileSync(p, "{}\n");
    const ts = nowSec - (70 - i) * 10;
    fs.utimesSync(p, ts, ts);
  }

  // Symlink inside state dir must never be unlinked or followed by pruning
  const target = path.join(caseDir, "symlink_target.txt");
  fs.writeFileSync(target, "KEEP\n");
  const symPath = path.join(openCodeState, "ses_link.jsonl");
  fs.symlinkSync(target, symPath);
  // Non-jsonl file should also be left untouched
  const notePath = path.join(openCodeState, "notes.txt");
  fs.writeFileSync(notePath, "keep\n");

  const plugin = await ThurmPlugin({});
  await plugin.event({
    event: { type: "session.created", properties: { info: { id: "ses_clipped" } } },
  });

  assert.equal(fs.existsSync(stalePath), false, "age-expired transcript should be pruned");
  assert.equal(fs.existsSync(activePath), true, "active session transcript must stay");
  assert.equal(fs.existsSync(notePath), true, "non-jsonl file must stay");
  assert.equal(fs.lstatSync(symPath).isSymbolicLink(), true, "symlink must not be unlinked");
  assert.equal(fs.readFileSync(target, "utf8"), "KEEP\n");
  for (let i = 0; i < 7; i++) {
    const p = path.join(openCodeState, `ses_recent_${String(i).padStart(2, "0")}.jsonl`);
    assert.equal(fs.existsSync(p), false, `oldest excess transcript ${i} should be pruned`);
  }
  for (let i = 7; i < 70; i++) {
    const p = path.join(openCodeState, `ses_recent_${String(i).padStart(2, "0")}.jsonl`);
    assert.equal(fs.existsSync(p), true, `newest transcript ${i} should stay`);
  }

  const bigInput = { content: "A".repeat(20000) };
  const bigOutput = "B".repeat(25000);
  const bigError = "E".repeat(18000);
  await plugin.event({
    event: {
      type: "message.part.updated",
      properties: {
        part: {
          id: "prt_big_1",
          sessionID: "ses_clipped",
          messageID: "msg_big_1",
          type: "tool",
          callID: "call_big_1",
          tool: "read",
          state: { status: "running", input: bigInput, time: { start: 100 } },
        },
      },
    },
  });
  await plugin.event({
    event: {
      type: "message.part.updated",
      properties: {
        part: {
          id: "prt_big_1",
          sessionID: "ses_clipped",
          messageID: "msg_big_1",
          type: "tool",
          callID: "call_big_1",
          tool: "read",
          state: { status: "error", output: bigOutput, error: bigError, time: { start: 100, end: 200 } },
        },
      },
    },
  });

  const recs = readJsonl(stateDir, "ses_clipped");
  assert.equal(recs.length, 2);
  assert.equal(typeof recs[0].input, "string");
  assert.ok(recs[0].input.endsWith("\n...[truncated]"));
  assert.ok(recs[0].input.length <= 16384 + "\n...[truncated]".length);
  assert.equal(typeof recs[1].output, "string");
  assert.ok(recs[1].output.endsWith("\n...[truncated]"));
  assert.ok(recs[1].output.length <= 16384 + "\n...[truncated]".length);
  assert.equal(typeof recs[1].error, "string");
  assert.ok(recs[1].error.endsWith("\n...[truncated]"));
  assert.ok(recs[1].error.length <= 16384 + "\n...[truncated]".length);
}
"##,
        )
        .unwrap();

        for rt in runtimes {
            let output = Command::new(rt)
                .arg(&test_path)
                .arg(&dir)
                .env("MOCK_RUNTIME", rt)
                .env("MOCK_CLI", &mock_cli_path)
                .output()
                .unwrap_or_else(|e| panic!("failed to run {rt}: {e}"));
            assert!(
                output.status.success(),
                "{rt} probe failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
