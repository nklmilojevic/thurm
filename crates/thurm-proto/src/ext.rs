//! The extension API: how plugins, scripts and apps add actions, hear events and ask the user
//! things.
//!
//! It is one set of JSON methods, the same over every transport:
//!
//! - a Lua plugin calls them in the daemon's process (`thurm.api(method, params)`),
//! - a process plugin over JSON-RPC on its standard input and output,
//! - a socket client with [`crate::Request::Ext`], answered with [`crate::Response::Text`]
//!   holding the result as JSON; what the daemon has to say on its own comes as
//!   [`crate::Event::Ext`].
//!
//! Who may use it: the daemon's socket is its own user's alone (mode 0600, in a private
//! directory), so a client there is that user, as the `thurm` CLI is, and may run
//! actions and programs like the CLI may run panes. Its plugins are that user's code. A tailnet
//! caller may only read `actions.list` and `plugins.list`; plugins' questions go only to the
//! app this daemon belongs to.
//!
//! JSON rather than postcard: a method or a field can be added without touching the wire
//! format, so an app and a daemon of different versions keep working (an unknown method is an
//! error, an unknown field is ignored, a missing one takes its default).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Methods a caller asks the daemon for.
pub mod method {
    /// `{request}`: any [`crate::Request`] as JSON (`"ListPanes"`, `{"ClosePane":{"pane":1}}`);
    /// the result is its [`crate::Response`] as JSON. Requests about the connection itself
    /// (`Hello`, `Subscribe`...) are refused for plugins.
    pub const REQUEST: &str = "request";
    /// Every action and key binding: [`super::Actions`].
    pub const ACTIONS_LIST: &str = "actions.list";
    /// `{actions: [ActionInfo]}`: the caller provides these actions from now on, and is asked
    /// to carry them out with [`super::notice::ACTION_INVOKE`]. Registering a name again
    /// replaces it; a name another plugin provides is refused.
    pub const ACTIONS_REGISTER: &str = "actions.register";
    /// `{names}`: the caller no longer provides these.
    pub const ACTIONS_UNREGISTER: &str = "actions.unregister";
    /// [`super::RunAction`]; the result is what the action returned.
    pub const ACTIONS_RUN: &str = "actions.run";
    /// [`super::Reply`] to an [`super::notice::ACTION_INVOKE`], from a socket client.
    pub const ACTIONS_RESULT: &str = "actions.result";
    /// [`super::Binding`]: `key` runs `action`. The caller's earlier binding of the key goes.
    pub const KEYS_BIND: &str = "keys.bind";
    /// `{key}`: drops the caller's binding of the key.
    pub const KEYS_UNBIND: &str = "keys.unbind";
    /// [`super::ModeInfo`]: defines or updates a named modal keymap.
    pub const MODES_DEFINE: &str = "modes.define";
    /// `{name}`: removes a modal keymap defined by the caller.
    pub const MODES_REMOVE: &str = "modes.remove";
    /// `{name}`: asks the app to enter the named modal keymap.
    pub const MODES_ENTER: &str = "modes.enter";
    /// `{}`: asks the app to leave any active modal keymap.
    pub const MODES_EXIT: &str = "modes.exit";
    /// `{names}`: the caller hears these events ([`super::notice::EVENT`]); `"*"` is all.
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    /// `{names}`: stops them; no names stops all.
    pub const EVENTS_UNSUBSCRIBE: &str = "events.unsubscribe";
    /// `{name, payload}`: an event of the caller's own, heard by whoever subscribed to it. The
    /// name has a dot (`git.branch_changed`), which the daemon's own never have.
    pub const EVENTS_EMIT: &str = "events.emit";
    /// [`super::OpenPane`]: a new pane, shown where asked. The result is `{pane}`.
    pub const PANES_OPEN: &str = "panes.open";
    /// `{text, pane?}`: a short message over a pane (the focused one).
    pub const UI_TOAST: &str = "ui.toast";
    /// [`super::Pick`]: the user picks from a list. The result is `{index, id}` (`index` from
    /// 0), `{text}` when `allow_other` is set and the user submitted typed text, or null when
    /// the user cancels.
    pub const UI_PICK: &str = "ui.pick";
    /// [`super::Input`]: the user types a line. The result is the text or null.
    pub const UI_INPUT: &str = "ui.input";
    /// [`super::Confirm`]: the result is true or false.
    pub const UI_CONFIRM: &str = "ui.confirm";
    /// [`super::Open`]: open a URL or host file path in the calling Thurm app. The result is
    /// `{opened: true|false}`.
    pub const UI_OPEN: &str = "ui.open";
    /// [`super::Reply`] to a [`super::notice::UI_REQUEST`], from the app that showed it.
    pub const UI_REPLY: &str = "ui.reply";
    /// [`super::Exec`]: runs a program to its end. The result is [`super::ExecResult`].
    pub const EXEC: &str = "exec";
    /// `{level, message}`: a line for the caller's log.
    pub const LOG: &str = "log";
    /// Every plugin found: `[PluginInfo]`.
    pub const PLUGINS_LIST: &str = "plugins.list";
    /// `{name?}`: stops and starts one plugin again, or looks for plugins anew and restarts all.
    pub const PLUGINS_RELOAD: &str = "plugins.reload";
    /// `{name}`: takes the plugin off `plugins.disabled` in the config and starts it.
    pub const PLUGINS_ENABLE: &str = "plugins.enable";
    /// `{name}`: stops the plugin and adds it to `plugins.disabled`.
    pub const PLUGINS_DISABLE: &str = "plugins.disable";
    /// `{name, lines?}`: the end of the plugin's log, as `{lines}`.
    pub const PLUGINS_LOGS: &str = "plugins.logs";
    /// [`super::RunScript`]: runs a Lua script to its end. Its log lines come as
    /// [`super::notice::SCRIPT_LOG`] to a socket caller.
    pub const SCRIPT_RUN: &str = "script.run";
    /// `{pane?}`: the TCP ports the programs in this daemon's panes (or in `pane`) listen on,
    /// as `[PanePorts]` ([`crate::PanePorts`]).
    pub const PORTS_LIST: &str = "ports.list";
    /// `{host, pane, ports, complete, initial?}`: a remote host's pane listed these ports
    /// ([`crate::Event::PortsChanged`] from that host's daemon); `initial` when that daemon
    /// marked it so (sent as the app joined its watch), or the app sends it again to this daemon
    /// on connecting. The result is `{heard}`: whether plugins heard it (only the lists of the
    /// app that holds plugins' forwards are passed on). `{host, gone: true}`: the app's
    /// connection to the host is gone (answered `{heard}` the same way). The daemon keeps each pane's latest list for new
    /// subscribers and for an app taking over. Only from the app
    /// ([`crate::CAP_EXT_FORWARDS`]), which hears them; subscribers hear `ports_changed` with
    /// `host`.
    pub const PORTS_REPORT: &str = "ports.report";
    /// [`super::ForwardsReport`]: the app's forwards now, and what changed. Only from the app
    /// ([`crate::CAP_EXT_FORWARDS`]); subscribers hear `forward_opened` and `forward_closed`.
    pub const FORWARDS_REPORT: &str = "forwards.report";
    /// The forwards of the app that holds plugins' forwards (the one that connected first; ids
    /// are that app's own): `[ForwardInfo]`, each with the `connections` it carries when the app
    /// counts them. Fails when no app that forwards is connected.
    pub const FORWARDS_LIST: &str = "forwards.list";
    /// [`super::ForwardOpen`]: the app opens a remote host's port on this Mac (or finds the
    /// forward that has it). The result is a [`super::ForwardInfo`] with one more field, `new`:
    /// true when the forward was opened now.
    pub const FORWARDS_OPEN: &str = "forwards.open";
    /// `{id}`: the app closes that forward. The result is its [`super::ForwardInfo`].
    pub const FORWARDS_CLOSE: &str = "forwards.close";
    /// `{key}`: returns `{value}` for a configuration setting (local-only).
    pub const SETTINGS_GET: &str = "settings.get";
    /// [`super::BrowserOpen`]: open or focus a native `WKWebView` browser preview surface.
    pub const BROWSER_OPEN: &str = "browser.open";
    /// [`super::BrowserNavigate`]: navigate a browser preview surface to a new `http`/`https` URL.
    pub const BROWSER_NAVIGATE: &str = "browser.navigate";
    /// [`super::BrowserReload`]: reload a browser preview surface.
    pub const BROWSER_RELOAD: &str = "browser.reload";
    /// [`super::BrowserTarget`]: close a browser preview surface.
    pub const BROWSER_CLOSE: &str = "browser.close";
    /// List open browser preview surfaces.
    pub const BROWSER_LIST: &str = "browser.list";
    /// [`super::BrowserScreenshot`]: capture a PNG screenshot of a browser preview surface.
    pub const BROWSER_SCREENSHOT: &str = "browser.screenshot";
    /// [`super::BrowserConsole`]: read/clear captured console entries from a browser surface.
    pub const BROWSER_CONSOLE: &str = "browser.console";
    /// [`super::BrowserNetwork`]: read/clear captured network entries from a browser surface.
    pub const BROWSER_NETWORK: &str = "browser.network";
    /// [`super::BrowserEval`]: evaluate JavaScript inside a browser preview surface.
    pub const BROWSER_EVAL: &str = "browser.eval";
    /// [`super::BrowserClick`]: click a DOM element matching a CSS selector in a browser surface.
    pub const BROWSER_CLICK: &str = "browser.click";
    /// [`super::BrowserWait`]: wait for a selector/text/load/URL condition in a browser surface.
    pub const BROWSER_WAIT: &str = "browser.wait";
    /// [`super::BadgeSpec`]: register or update a declarative plugin badge.
    pub const UI_BADGE_SET: &str = "ui.badge.set";
    /// `{id?, pane?, all?}`: clear matching plugin badges owned by the caller.
    pub const UI_BADGE_CLEAR: &str = "ui.badge.clear";
    /// [`super::PanelSpec`]: register or update a declarative plugin inspector panel.
    pub const UI_PANEL_SET: &str = "ui.panel.set";
    /// `{id?, pane?, all?}`: clear matching plugin panels owned by the caller.
    pub const UI_PANEL_CLEAR: &str = "ui.panel.clear";
    /// `{pane?}`: snapshot of active plugin badges and inspector panels.
    pub const UI_WIDGETS_LIST: &str = "ui.widgets.list";
    /// [`super::PanelActionInvoke`]: invoke a button inside a registered plugin inspector panel.
    pub const UI_PANEL_ACTION: &str = "ui.panel.action";
    /// [`super::BlockTypeDef`]: register or update a full-pane plugin block type owned by the caller.
    pub const BLOCKS_DEFINE: &str = "blocks.define";
    /// `{id}`: unregister a plugin block type owned by the caller.
    pub const BLOCKS_UNDEFINE: &str = "blocks.undefine";
    /// List registered plugin block types: `[BlockTypeInfo]`.
    pub const BLOCKS_TYPES: &str = "blocks.types";
    /// [`super::BlockOpenParams`]: open a live full-pane plugin block instance.
    pub const BLOCKS_OPEN: &str = "blocks.open";
    /// [`super::BlockCloseParams`]: close a live full-pane plugin block instance.
    pub const BLOCKS_CLOSE: &str = "blocks.close";
    /// List live full-pane plugin block instances: `[BlockInfo]`.
    pub const BLOCKS_LIST: &str = "blocks.list";
    /// [`super::BlockRenderParams`]: replace a block's rendered AST nodes, dock, title, or icon.
    pub const BLOCKS_RENDER: &str = "blocks.render";
    /// [`super::BlockEventParams`]: dispatch an interactive UI event to a live plugin block.
    pub const BLOCKS_EVENT: &str = "blocks.event";
    /// [`super::BlockKeyParams`]: dispatch a keyboard event to a live plugin block.
    pub const BLOCKS_KEY: &str = "blocks.key";
    /// [`super::BlockStateSaveParams`]: persist bounded JSON state for a live plugin block.
    pub const BLOCKS_STATE_SAVE: &str = "blocks.state_save";
    /// `{id}`: mark a block instance ready to receive queued and live user interactions.
    pub const BLOCKS_READY: &str = "blocks.ready";
    /// [`super::LensDef`]: register or update a declarative command lens owned by the caller.
    pub const LENSES_DEFINE: &str = "lenses.define";
    /// `{id}`: unregister a command lens owned by the caller.
    pub const LENSES_UNDEFINE: &str = "lenses.undefine";
    /// List registered built-in and plugin command lenses: `[LensInfo]`.
    pub const LENSES_LIST: &str = "lenses.list";
    /// [`super::LensGetParams`]: fetch cached [`super::LensView`]s for a pane (or one block).
    pub const LENSES_GET: &str = "lenses.get";
    /// [`super::LensRenderParams`]: publish a parsed `WidgetNode` tree for a command block.
    pub const LENSES_RENDER: &str = "lenses.render";
    /// `{id, generation?, error?}`: notify the daemon that a block instance's `init` failed terminally.
    pub const BLOCKS_INIT_FAILED: &str = "blocks.init_failed";
    /// `{id, generation?, count?}`: acknowledge consumed block interaction(s) to free queue capacity.
    pub const BLOCKS_INPUT_ACK: &str = "blocks.input_ack";
    /// List detected and configured ACP agents (`[AcpAgentInfo]`). Read-only.
    pub const ACP_AGENTS: &str = "acp.agents";
    /// `{pane, session_id}` returns the matching live [`super::AcpStateNotice`] without subscribing.
    pub const ACP_STATE: &str = "acp.state";
    /// [`super::AcpStartRequest`]: start a live ACP agent session pane (local-only).
    pub const ACP_START: &str = "acp.start";
    /// [`super::AcpSteerRequest`]: submit, steer mid-turn, interrupt, or queue a follow-up prompt.
    pub const ACP_STEER: &str = "acp.steer";
    /// [`super::AcpPermissionRequest`]: answer a structured ACP permission prompt by `option_id`.
    pub const ACP_PERMISSION: &str = "acp.permission";
    /// [`super::AcpRewindRequest`]: rewind an ACP session to a prior message cut (local-only).
    pub const ACP_REWIND: &str = "acp.rewind";
    /// [`super::AcpForkRequest`]: fork an ACP session, optionally at a message cut (local-only).
    pub const ACP_FORK: &str = "acp.fork";
    /// `{pane}`: cancel the currently running ACP turn.
    pub const ACP_CANCEL: &str = "acp.cancel";
    /// `{pane}`: close and terminate an ACP session (local-only).
    pub const ACP_CLOSE: &str = "acp.close";
}

/// What the daemon sends on its own: the `name` of an [`crate::Event::Ext`], or the method of
/// a JSON-RPC message to a process plugin.
pub mod notice {
    /// The actions or key bindings changed: ask for [`super::method::ACTIONS_LIST`] again.
    pub const ACTIONS_CHANGED: &str = "actions.changed";
    /// [`super::Invoke`]: carry out an action the receiver registered. A socket client answers
    /// with [`super::method::ACTIONS_RESULT`], a process plugin with the JSON-RPC result.
    pub const ACTION_INVOKE: &str = "action.invoke";
    /// `{name, ...}`: an event the receiver subscribed to.
    pub const EVENT: &str = "event";
    /// [`super::UiRequest`]: show it and answer with [`super::method::UI_REPLY`].
    pub const UI_REQUEST: &str = "ui.request";
    /// `{id}`: a [`UI_REQUEST`] nobody waits for any more; take it down.
    pub const UI_CANCEL: &str = "ui.cancel";
    /// `{run, level, message}`: a line a script run by the receiver logged.
    pub const SCRIPT_LOG: &str = "script.log";
    /// The plugins changed (started, stopped, failed).
    pub const PLUGINS_CHANGED: &str = "plugins.changed";
    /// `{mode: string | null}`: asks the app to enter or exit a modal keymap.
    pub const MODE_CHANGE: &str = "keys.mode";
    /// [`super::WidgetsChangedNotice`]: active plugin badges or inspector panels changed.
    pub const UI_WIDGETS_CHANGED: &str = "ui.widgets_changed";
    /// [`super::PanelActionNotice`]: an inspector panel button without a named action was clicked.
    pub const UI_PANEL_ACTION: &str = "ui.panel.action";
    /// [`super::BlockInfo`]: a live plugin block was opened or re-rendered.
    pub const BLOCK_UPDATED: &str = "block_updated";
    /// `{id, plugin, kind, seq}`: a live plugin block was closed.
    pub const BLOCK_CLOSED: &str = "block_closed";
    /// `{seq, plugin?}`: registered plugin block types changed.
    pub const BLOCK_TYPES_CHANGED: &str = "block_types_changed";
    /// [`super::BlockInvokeInit`]: initialize or restore a block instance in its owning plugin.
    pub const BLOCK_INVOKE_INIT: &str = "block_invoke_init";
    /// [`super::BlockInvokeEvent`]: deliver an interactive event to a block's owning plugin.
    pub const BLOCK_INVOKE_EVENT: &str = "block_invoke_event";
    /// [`super::BlockInvokeKey`]: deliver a key event to a block's owning plugin.
    pub const BLOCK_INVOKE_KEY: &str = "block_invoke_key";
    /// [`super::BlockInvokeClose`]: notify a block's owning plugin that an instance closed.
    pub const BLOCK_INVOKE_CLOSE: &str = "block_invoke_close";
    /// [`super::LensView`]: a command block's parsed lens view was created or updated.
    pub const LENS_UPDATED: &str = "lens_updated";
    /// [`super::LensClearedNotice`]: cached lens view(s) for a pane or block were cleared.
    pub const LENS_CLEARED: &str = "lens_cleared";
    /// [`super::LensInvokeParse`]: ask the owning plugin to parse a finished command block.
    pub const LENS_INVOKE_PARSE: &str = "lens_invoke_parse";
    /// [`super::AcpStateNotice`]: ACP session capabilities, permissions, queue, or subagents changed.
    pub const ACP_STATE_CHANGED: &str = "acp.state_changed";
}

/// Events of the daemon's own that [`method::EVENTS_SUBSCRIBE`] takes. Each payload has
/// `event` (the name). The agent events, `command_finished`, `pane_exited`, `pane_created`,
/// `pane_changed` and `pane_focused` have the pane's [`crate::PaneInfo`] in `pane`;
/// `pane_closed`, `bell` and `notification` have only its id, in `id`.
///
/// - `ports_changed`: `{id, ports, complete}` ([`crate::PanePorts`]), the whole list of a pane's
///   ports (empty once they went), with `pane` while the pane is there. A remote host's pane
///   (reported by the app) has `host`, and no `pane`, and `initial` for the lists its daemon
///   sent the app as it joined that daemon's watch. Subscribing to it by name starts the
///   daemon's watch of its panes' ports. A new subscriber gets every pane's list first, empty
///   ones too, on its own (the others hear nothing again), and the remote hosts' lists known so
///   far (but panes plugins already heard listen on nothing), all with `initial`. When the app loses a host (or quits), each of its panes heard
///   of gets an empty list, `complete` false, with `gone`.
/// - `files_uploaded`: `{id, paths}`, the files sent to a pane, once their paths were typed
///   there, with `pane` while it is there.
/// - `forward_opened` and `forward_closed`: [`ForwardInfo`] (its `id` is the forward's, not a
///   pane's), as the app that holds plugins'
///   forwards reports them (the one that connected first; when it quits, the next app's are
///   heard as opened);
///   `forward_closed` with `why`: `closed` (by someone), `host` (removed or disabled), `gone`
///   (the port went away), `expired` (a temporary sign-in forward reached its idle TTL), or `app`
///   (the app quit).
pub const EVENTS: &[&str] = &[
    "agent_working",
    "agent_waiting",
    "agent_blocked",
    "agent_finished",
    "agent_failed",
    "agent_idle",
    "command_finished",
    "pane_exited",
    "pane_created",
    "pane_closed",
    "pane_changed",
    "pane_focused",
    "bell",
    "notification",
    "config_reloaded",
    "ports_changed",
    "files_uploaded",
    "forward_opened",
    "forward_closed",
];

/// An action: something with a name that the command palette lists, a key can run, and the
/// CLI and scripts can call.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ActionInfo {
    /// How it is called: `git.sync`. Letters, digits, `.`, `_`, `-` and spaces.
    pub name: String,
    /// Shown in the palette and the menu; the name when empty.
    pub title: String,
    pub description: String,
    /// Groups it in the menu and prefixes it in the palette ("Git").
    pub category: String,
    /// Who provides it: `config`, `plugin:<name>`, `app`.
    pub source: String,
    /// Left out of the palette and the menu (a function bound to a key).
    pub hidden: bool,
    /// Extra search terms for the command palette (not shown in menus).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    /// What it takes, as a JSON Schema object; null when it takes nothing or does not say.
    #[serde(skip_serializing_if = "Value::is_null")]
    pub args: Value,
}

impl ActionInfo {
    pub fn title(&self) -> &str {
        if self.title.is_empty() {
            &self.name
        } else {
            &self.title
        }
    }
}

/// A key that runs an action, written like a `[keybindings]` chord (`cmd+shift+l`) or
/// sequence (`ctrl+a>c`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Binding {
    pub key: String,
    pub action: String,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub args: Value,
    /// Who bound it, as [`ActionInfo::source`].
    pub source: String,
}

fn default_true() -> bool {
    true
}

/// One key binding inside a [`ModeInfo`] modal keymap.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ModeBinding {
    pub key: String,
    pub action: String,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub args: Value,
    /// Optional human-readable label for the Pending-Key HUD.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
}

/// A named modal keymap registered via `thurm.mode` / [`method::MODES_DEFINE`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ModeInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// Stay in mode across matched bindings until Escape or explicit exit (default `true`).
    #[serde(default = "default_true")]
    pub sticky: bool,
    /// Consume unmatched keys instead of forwarding them to the terminal (default `true`).
    #[serde(default = "default_true")]
    pub exclusive: bool,
    /// Optional auto-exit timeout in milliseconds (`None` = stay until Escape or exit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    pub bindings: Vec<ModeBinding>,
    /// Who defined it, as [`ActionInfo::source`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
}

impl Default for ModeInfo {
    fn default() -> Self {
        Self {
            name: String::new(),
            title: String::new(),
            sticky: true,
            exclusive: true,
            timeout_ms: None,
            bindings: Vec::new(),
            source: String::new(),
        }
    }
}

/// The answer to [`method::ACTIONS_LIST`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Actions {
    pub actions: Vec<ActionInfo>,
    pub bindings: Vec<Binding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modes: Vec<ModeInfo>,
}

/// Parameters of [`method::ACTIONS_RUN`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct RunAction {
    pub name: String,
    /// The pane it is for: the focused one, when a person asked.
    pub pane: Option<crate::PaneId>,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub args: Value,
    /// How many actions deep the caller runs: an action that runs another passes its
    /// [`Context::depth`].
    pub depth: u32,
    /// For no pane at all: without `pane`, the daemon otherwise takes the focused one (an app
    /// whose focus is on another host's pane says this).
    pub no_pane: bool,
    /// The [`Invoke::id`] of the action the caller is carrying out, when it runs this one from
    /// it: the depth is that one's. Without it, a provider is taken to be as deep as the
    /// deepest action it has been asked to carry out.
    pub invocation: Option<u64>,
    /// With `no_pane`: the `[[remote]]` host whose pane the person is in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// The text selected in the pane, when an app runs it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection: Option<String>,
    /// The file the mouse pointer is over in the pane, as written there (a `file://` link as
    /// its path), when an app runs it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// What an action's provider gets with [`notice::ACTION_INVOKE`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Invoke {
    /// Echoed in the [`Reply`] of a socket client.
    pub id: u64,
    pub name: String,
    pub args: Value,
    pub ctx: Context,
}

/// Where an action runs.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Context {
    pub pane: Option<crate::PaneId>,
    /// Who asked: a socket client's name (`Thurm.app`, `thurm-cli`), or `plugin:<name>`.
    pub origin: String,
    /// How many actions deep this one runs (an action may run others).
    pub depth: u32,
    /// The `[[remote]]` host whose pane the person is in: `pane` is then none, since this
    /// daemon's ids mean nothing there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// The text selected in the pane, when an app runs it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection: Option<String>,
    /// The file the mouse pointer is over in the pane, as written there (relative to the
    /// pane's directory, unless it is absolute), when an app runs it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// The answer of a socket client to something the daemon asked it ([`notice::ACTION_INVOKE`],
/// [`notice::UI_REQUEST`]).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Reply {
    pub id: u64,
    pub result: Value,
    pub error: Option<String>,
}

/// Parameters of [`method::PANES_OPEN`]: a new pane and where to show it. With none of `split`,
/// `float` and `window` it is a new tab.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct OpenPane {
    /// Program and arguments; the shell when empty.
    pub command: Vec<String>,
    pub cwd: Option<String>,
    pub env: std::collections::BTreeMap<String, String>,
    /// Start this agent preset instead of `command`.
    pub agent: Option<String>,
    /// Split `target` towards `right`, `down`, `left` or `up`.
    pub split: Option<String>,
    /// Float above `target`'s tab.
    pub float: bool,
    /// Float it at `[x, y, width, height]`, fractions of the tab's area from its top left
    /// corner (as [`crate::FloatPlace::Fraction`]). Implies `float`.
    pub frame: Option<[f64; 4]>,
    /// Float it with a terminal of this many cells, placed from `target`'s first cell (as
    /// [`crate::FloatPlace::Cells`] anchored at `target`). Implies `float`.
    pub cells: Option<FloatCells>,
    /// In a new workspace.
    pub window: bool,
    /// The pane to split, float above, or take the working directory from (the focused one).
    pub target: Option<crate::PaneId>,
    /// The new pane's share of a split in percent.
    pub percent: Option<u8>,
    /// Keep the focus where it is.
    pub background: bool,
    /// Keep the pane open after its program exits.
    pub hold: bool,
    /// Do not show it at all: the caller places it later.
    pub detached: bool,
}

/// [`OpenPane::cells`]: a floating pane's terminal `cols` (at least 2) by `rows` cells, its
/// first cell `col` cells right of and `row` cells below the target's first cell. Either may be
/// negative or past the target's edge: the app keeps the card inside the tab.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(default)]
pub struct FloatCells {
    pub col: i32,
    pub row: i32,
    pub cols: u16,
    pub rows: u16,
}

/// What an app shows for a plugin, sent with [`notice::UI_REQUEST`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiRequest {
    Toast {
        id: u64,
        text: String,
        pane: Option<crate::PaneId>,
    },
    Pick {
        id: u64,
        #[serde(flatten)]
        pick: Pick,
    },
    Input {
        id: u64,
        #[serde(flatten)]
        input: Input,
    },
    Confirm {
        id: u64,
        #[serde(flatten)]
        confirm: Confirm,
    },
    /// Open a URL or host file path in the calling app ([`method::UI_OPEN`]).
    Open {
        id: u64,
        #[serde(flatten)]
        open: Open,
    },
    /// Open a forward ([`method::FORWARDS_OPEN`]); answered with its [`ForwardInfo`] and `new`.
    /// Only to an app that said [`crate::CAP_EXT_FORWARDS`], as are the next.
    ForwardOpen {
        id: u64,
        #[serde(flatten)]
        open: ForwardOpen,
    },
    /// Close forward `forward` ([`method::FORWARDS_CLOSE`]); answered with its [`ForwardInfo`].
    ForwardClose { id: u64, forward: u64 },
    /// Open or focus a browser preview surface ([`method::BROWSER_OPEN`]).
    BrowserOpen {
        id: u64,
        params: BrowserOpen,
    },
    /// Navigate a browser preview surface ([`method::BROWSER_NAVIGATE`]).
    BrowserNavigate {
        id: u64,
        params: BrowserNavigate,
    },
    /// Reload a browser preview surface ([`method::BROWSER_RELOAD`]).
    BrowserReload {
        id: u64,
        params: BrowserReload,
    },
    /// Close a browser preview surface ([`method::BROWSER_CLOSE`]).
    BrowserClose {
        id: u64,
        params: BrowserTarget,
    },
    /// List browser preview surfaces ([`method::BROWSER_LIST`]).
    BrowserList { id: u64 },
    /// Capture a screenshot of a browser preview surface ([`method::BROWSER_SCREENSHOT`]).
    BrowserScreenshot {
        id: u64,
        params: BrowserScreenshot,
    },
    /// Read/clear console entries from a browser preview surface ([`method::BROWSER_CONSOLE`]).
    BrowserConsole {
        id: u64,
        params: BrowserConsole,
    },
    /// Read/clear network entries from a browser preview surface ([`method::BROWSER_NETWORK`]).
    BrowserNetwork {
        id: u64,
        params: BrowserNetwork,
    },
    /// Evaluate JavaScript in a browser preview surface ([`method::BROWSER_EVAL`]).
    BrowserEval {
        id: u64,
        params: BrowserEval,
    },
    /// Click a DOM element in a browser preview surface ([`method::BROWSER_CLICK`]).
    BrowserClick {
        id: u64,
        params: BrowserClick,
    },
    /// Wait for a condition in a browser preview surface ([`method::BROWSER_WAIT`]).
    BrowserWait {
        id: u64,
        params: BrowserWait,
    },
}

/// A remote host's TCP port opened on this Mac's loopback by the app.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct ForwardInfo {
    /// The app's id for it, for [`method::FORWARDS_CLOSE`].
    pub id: u64,
    /// The `[[remote]]` host.
    pub host: String,
    pub remote_port: u16,
    /// The port on `127.0.0.1`.
    pub local_port: u16,
    /// Where it opens: the link it was last opened for, on its local port
    /// (`http://localhost:<local_port>/app`), else `http://localhost:<local_port>/`.
    pub url: String,
    /// The connections it carries, as the app last said (it says so within moments of a
    /// change); `None` from an app that does not count them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connections: Option<u32>,
}

/// Parameters of [`method::FORWARDS_OPEN`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ForwardOpen {
    /// The `[[remote]]` host.
    pub host: String,
    pub port: u16,
    /// Open its URL in the browser too.
    pub browse: bool,
}

/// Parameters of [`method::FORWARDS_REPORT`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ForwardsReport {
    /// Every forward open now.
    pub forwards: Vec<ForwardInfo>,
    /// What changed, when one did: `{change: "opened"|"closed", forward, why?}`. Its `why`
    /// goes with the `forward_closed` of that forward.
    pub change: Value,
}

/// Parameters of [`method::UI_PICK`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Pick {
    pub title: String,
    pub placeholder: String,
    pub items: Vec<PickItem>,
    /// Accept arbitrary typed text when the user submits it instead of picking an item.
    /// Returned as `{text}` (and allows an empty `items` list).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_other: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct PickItem {
    /// Returned for the picked item; its place in the list is returned too.
    pub id: Value,
    pub title: String,
    pub detail: String,
    /// Extra searchable text for filtering (not shown in the row).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub search_text: String,
}

/// Parameters of [`method::UI_INPUT`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Input {
    pub title: String,
    pub placeholder: String,
    /// What the field starts with.
    pub value: String,
}

/// Parameters of [`method::UI_CONFIRM`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Confirm {
    pub title: String,
    pub body: String,
    /// The buttons' titles; "OK" and "Cancel" when empty.
    pub ok: String,
    pub cancel: String,
}

/// Parameters of [`method::UI_OPEN`]: open a URL or host file path in the calling Thurm app.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Open {
    /// URL (`https://...`, `http://...`, `file://...`) or a file path on the daemon's host.
    pub target: String,
    /// Pane associated with the open (for resolving relative paths, forwarding remote
    /// `localhost` links, and choosing which app opens it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    /// Prefer Leaf viewer when available on the pane's host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub leaf: bool,
    /// Optional local application to open a host file/directory path in (e.g. `"zed"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

/// Parameters of [`method::BROWSER_OPEN`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct BrowserOpen {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub float: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<[f64; 4]>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub minimized: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub tab: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reuse: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide_address_bar: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// Parameters of [`method::BROWSER_NAVIGATE`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BrowserNavigate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    pub url: String,
}

/// Parameters of [`method::BROWSER_RELOAD`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BrowserReload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hard: bool,
}

/// Parameters of [`method::BROWSER_CLOSE`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BrowserTarget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
}

/// Parameters of [`method::BROWSER_SCREENSHOT`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BrowserScreenshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub full_page: bool,
}

/// Parameters of [`method::BROWSER_CONSOLE`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BrowserConsole {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub clear: bool,
}

/// Parameters of [`method::BROWSER_NETWORK`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BrowserNetwork {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub clear: bool,
}

/// Parameters of [`method::BROWSER_EVAL`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BrowserEval {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    pub script: String,
}

/// Parameters of [`method::BROWSER_CLICK`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BrowserClick {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    pub selector: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Parameters of [`method::BROWSER_WAIT`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BrowserWait {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub visible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub load: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Parameters of [`method::EXEC`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Exec {
    /// Program and arguments, run through the login shell like a pane's command.
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: std::collections::BTreeMap<String, String>,
    /// Written to its standard input.
    pub stdin: Option<String>,
    /// Stopped (SIGTERM, then SIGKILL) when it runs longer.
    pub timeout_ms: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ExecResult {
    /// Exited with 0.
    pub ok: bool,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// A plugin as [`method::PLUGINS_LIST`] reports it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub description: String,
    /// `lua` or `process`.
    pub kind: String,
    /// Its directory, or its file for a plugin that is only one.
    pub path: String,
    /// `running`, `disabled`, `failed` or `stopped`; `broken` for an entry of the plugins
    /// directory that is not a plugin that could run (`error` says why).
    pub state: String,
    /// Why it failed (or its last error while running).
    pub error: Option<String>,
    /// The actions it provides.
    pub actions: Vec<String>,
}

/// Parameters of [`method::SCRIPT_RUN`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct RunScript {
    /// The script's text.
    pub source: String,
    /// What to call it in messages (its file name).
    pub name: String,
    /// `thurm.args` in the script.
    pub args: Vec<String>,
    /// The directory `require` looks in.
    pub dir: Option<String>,
    /// Modules for `require` brought along, by path relative to the script (`lib/util.lua`):
    /// a script run on another host has no directory there.
    pub modules: std::collections::BTreeMap<String, String>,
    /// `thurm.pane` in the script: the pane it was started from.
    pub pane: Option<crate::PaneId>,
}

/// Whether `method` can wait (on a program, another client, the user): a daemon answers it off
/// the connection's reader thread, and a script waits for it without stopping others.
pub fn method_blocks(method: &str) -> bool {
    matches!(
        method,
        method::REQUEST
            | method::PANES_OPEN
            | method::ACTIONS_RUN
            | method::UI_PICK
            | method::UI_INPUT
            | method::UI_CONFIRM
            | method::UI_OPEN
            | method::EXEC
            | method::SCRIPT_RUN
            | method::PLUGINS_RELOAD
            | method::PLUGINS_ENABLE
            | method::PLUGINS_DISABLE
            | method::PORTS_LIST
            | method::FORWARDS_OPEN
            | method::FORWARDS_CLOSE
            | method::BROWSER_OPEN
            | method::BROWSER_NAVIGATE
            | method::BROWSER_RELOAD
            | method::BROWSER_CLOSE
            | method::BROWSER_LIST
            | method::BROWSER_SCREENSHOT
            | method::BROWSER_CONSOLE
            | method::BROWSER_NETWORK
            | method::BROWSER_EVAL
            | method::BROWSER_CLICK
            | method::BROWSER_WAIT
            | method::UI_PANEL_ACTION
            | method::BLOCKS_CLOSE
            | method::BLOCKS_STATE_SAVE
            | method::ACP_START
            | method::ACP_STEER
            | method::ACP_REWIND
            | method::ACP_FORK
            | method::ACP_CLOSE
            | method::ACP_AGENTS
    )
}

/// Whether `name` can name an action: 1 to 64 letters, digits, `.`, `_`, `-`, `:` and spaces,
/// neither starting nor ending with a space.
pub fn valid_action_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 64
        && name.trim() == name
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | ' '))
}

/// Whether `name` can name a plugin (it names files and appears in commands): 1 to 48 ASCII
/// letters, digits, `-` and `_`, starting with a letter or digit.
pub fn valid_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Whether `name` can name a modal keymap: 1 to 48 ASCII letters, digits, `-` and `_`, starting
/// with a letter or digit, and not the reserved `"exit"` keyword (`"mode:exit"`).
pub fn valid_mode_name(name: &str) -> bool {
    !name.eq_ignore_ascii_case("exit") && valid_plugin_name(name)
}

/// Maximum byte length of a widget, panel, or button identifier (`[a-zA-Z0-9._-]`).
pub const WIDGET_MAX_ID_BYTES: usize = 64;
/// Maximum byte length of short widget titles/labels (`badge.text`, `panel.title`, `key_value.key`, `button.label`, `section.title`).
pub const WIDGET_MAX_TITLE_BYTES: usize = 64;
/// Maximum byte length of short single-line widget strings (`tooltip`, `key_value.value`, `progress` labels, `list` fields, single-line `Text`).
pub const WIDGET_MAX_SHORT_TEXT_BYTES: usize = 256;
/// Maximum byte length of `Markdown.text` and multiline `Text`.
pub const WIDGET_MAX_MARKDOWN_BYTES: usize = 2048;
/// Maximum byte length of an icon identifier (`[a-zA-Z0-9._-]`).
pub const WIDGET_MAX_ICON_BYTES: usize = 64;
/// Maximum raw UTF-8 JSON bytes accepted for `ui.panel.set` parameters.
pub const WIDGET_MAX_PANEL_JSON_BYTES: usize = 65_536;
/// Maximum serialized JSON bytes accepted for a button's `args`.
pub const WIDGET_MAX_ACTION_ARGS_BYTES: usize = 4096;
/// Maximum active badges owned by a single client/plugin.
pub const WIDGET_MAX_BADGES_PER_PLUGIN: usize = 32;
/// Maximum active badges displayed on a single `PaneId` across all plugins.
pub const WIDGET_MAX_BADGES_PER_PANE: usize = 4;
/// Maximum active global badges (`pane == None`) across all plugins.
pub const WIDGET_MAX_GLOBAL_BADGES: usize = 8;
/// Maximum active badges across the entire registry.
pub const WIDGET_MAX_BADGES_TOTAL: usize = 128;
/// Maximum active inspector panels owned by a single client/plugin.
pub const WIDGET_MAX_PANELS_PER_PLUGIN: usize = 8;
/// Maximum active inspector panels registered for a single `PaneId` across all plugins.
pub const WIDGET_MAX_PANELS_PER_PANE: usize = 4;
/// Maximum active global inspector panels (`pane == None`) across all plugins.
pub const WIDGET_MAX_GLOBAL_PANELS: usize = 8;
/// Maximum active inspector panels across the entire registry.
pub const WIDGET_MAX_PANELS_TOTAL: usize = 64;
/// Maximum recursive AST nodes in one panel (including list items).
pub const WIDGET_MAX_NODES_PER_PANEL: usize = 128;
/// Maximum tree nesting depth (`Section`/`Row`/`List`).
pub const WIDGET_MAX_DEPTH: usize = 6;
/// Maximum items in a `WidgetNode::List`.
pub const WIDGET_MAX_LIST_ITEMS: usize = 64;
/// Maximum columns in a `WidgetNode::Table`.
pub const WIDGET_MAX_TABLE_COLUMNS: usize = 16;
/// Maximum rows in a `WidgetNode::Table`.
pub const WIDGET_MAX_TABLE_ROWS: usize = 128;
/// Maximum byte length of `WidgetNode::Code.text`.
pub const WIDGET_MAX_CODE_BYTES: usize = 16_384;
/// Maximum byte length of `WidgetNode::Diff.text`.
pub const WIDGET_MAX_DIFF_BYTES: usize = 32_768;
/// Maximum items in a `WidgetNode::Tabs`.
pub const WIDGET_MAX_TABS: usize = 16;
/// Maximum items in a `WidgetNode::Stats`.
pub const WIDGET_MAX_STATS: usize = 16;
/// Maximum byte length of `WidgetNode::Input.value`.
pub const WIDGET_MAX_INPUT_BYTES: usize = 1024;
/// Maximum byte length of a code language identifier.
pub const WIDGET_MAX_LANG_BYTES: usize = 32;
/// Per-plugin widget mutation token-bucket burst capacity.
pub const WIDGET_RATE_BURST: u32 = 32;
/// Per-plugin sustained widget mutations per second.
pub const WIDGET_RATE_PER_SEC: u32 = 10;

/// Maximum block type definitions registered by a single plugin.
pub const BLOCK_MAX_TYPES_PER_PLUGIN: usize = 16;
/// Maximum open plugin blocks owned by a single plugin.
pub const BLOCK_MAX_OPEN_PER_PLUGIN: usize = 32;
/// Maximum open plugin blocks across the entire daemon.
pub const BLOCK_MAX_OPEN_TOTAL: usize = 64;
/// Maximum raw UTF-8 JSON bytes accepted for `blocks.render`.
pub const BLOCK_MAX_RENDER_JSON_BYTES: usize = 131_072;
/// Maximum serialized JSON bytes persisted per block via `blocks.state_save`.
///
/// Paired with [`BLOCK_MAX_FILE_BYTES`], which sizes the persisted snapshot file to hold
/// [`BLOCK_MAX_OPEN_TOTAL`] blocks at max saved state, max args, and metadata overhead.
pub const BLOCK_MAX_SAVED_STATE_BYTES: usize = 262_144;
/// Maximum serialized JSON bytes for `blocks.open` `args` or event `args`.
pub const BLOCK_MAX_ARGS_BYTES: usize = 16_384;
/// Upper bound for the persisted blocks snapshot file covering [`BLOCK_MAX_OPEN_TOTAL`] blocks
/// at their maximum saved-state, args, and JSON metadata sizes.
pub const BLOCK_MAX_FILE_BYTES: u64 = (BLOCK_MAX_OPEN_TOTAL as u64)
    * ((BLOCK_MAX_SAVED_STATE_BYTES + BLOCK_MAX_ARGS_BYTES + 4096) as u64);
/// Maximum recursive AST nodes in a block's main body.
pub const BLOCK_MAX_NODES: usize = 512;
/// Maximum recursive AST nodes in a block's dock bar.
pub const BLOCK_MAX_DOCK_NODES: usize = 64;
/// Maximum byte length of a block type description.
pub const BLOCK_MAX_DESCRIPTION_BYTES: usize = 256;
/// Maximum byte length of a block key name.
pub const BLOCK_MAX_KEY_BYTES: usize = 32;
/// Maximum modifiers attached to a block key event.
pub const BLOCK_MAX_KEY_MODIFIERS: usize = 8;

/// Maximum command lenses registered by a single plugin.
pub const LENS_MAX_DEFS_PER_PLUGIN: usize = 32;
/// Maximum glob match patterns per lens definition.
pub const LENS_MAX_PATTERNS_PER_DEF: usize = 16;
/// Maximum UTF-8 byte length of a single lens glob pattern.
pub const LENS_MAX_PATTERN_BYTES: usize = 128;
/// Maximum cached lens views retained per pane (LRU evicted).
pub const LENS_MAX_VIEWS_PER_PANE: usize = 64;
/// Maximum JSON byte size of a `lenses.render` request payload.
pub const LENS_MAX_RENDER_JSON_BYTES: usize = 131_072;
/// Maximum normalized lines dispatched to a Lua plugin lens parser.
pub const LENS_MAX_INVOKE_LINES: usize = 2000;

/// Protocol version for fire-and-forget in-band rich flow cards (`ESC _ thurm;flow;<json> ESC \`).
pub const FLOW_APC_VERSION: u32 = 1;
/// APC payload prefix identifying a rich flow card frame.
pub const FLOW_APC_PREFIX: &[u8] = b"thurm;flow;";
/// Maximum raw UTF-8 JSON bytes accepted for one in-band flow card APC payload.
pub const FLOW_MAX_APC_BYTES: usize = 65_536;
/// Maximum flow cards retained per pane scrollback buffer.
pub const FLOW_MAX_CARDS: usize = 64;
/// Maximum recursive AST nodes accepted in a single flow card.
pub const FLOW_MAX_NODES: usize = WIDGET_MAX_NODES_PER_PANEL;

/// Semantic tone for declarative plugin badges and widget elements.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BadgeTone {
    #[default]
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
}

/// Where a declarative plugin badge should appear.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BadgeTarget {
    #[default]
    Both,
    Sidebar,
    Header,
}

/// Parameters of [`method::UI_BADGE_SET`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BadgeSpec {
    pub id: String,
    pub pane: Option<crate::PaneId>,
    pub text: String,
    pub icon: Option<String>,
    pub tone: BadgeTone,
    pub tooltip: Option<String>,
    pub target: BadgeTarget,
    pub order: i32,
}

/// A registered plugin badge in [`WidgetsSnapshot`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BadgeInfo {
    pub plugin: String,
    pub id: String,
    pub pane: Option<crate::PaneId>,
    pub text: String,
    pub icon: Option<String>,
    pub tone: BadgeTone,
    pub tooltip: Option<String>,
    pub target: BadgeTarget,
    pub order: i32,
    pub updated_seq: u64,
}

/// Typography style for [`WidgetNode::Text`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TextStyle {
    #[default]
    Body,
    Caption,
    Mono,
}

/// Visual style for [`WidgetNode::Progress`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProgressStyle {
    #[default]
    Ring,
    Bar,
}

/// Visual style for [`WidgetNode::Button`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ButtonStyle {
    #[default]
    Secondary,
    Primary,
    Destructive,
}

/// One row item inside [`WidgetNode::List`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ListItem {
    pub id: Option<String>,
    pub title: String,
    pub subtitle: Option<String>,
    pub badge: Option<String>,
    pub icon: Option<String>,
    pub tone: BadgeTone,
}

/// Horizontal text alignment for a [`WidgetNode::Table`] column.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TableAlign {
    #[default]
    Left,
    Center,
    Right,
}

/// Column definition inside [`WidgetNode::Table`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct TableColumn {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub align: TableAlign,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_weight: Option<f64>,
}

/// One row inside [`WidgetNode::Table`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct TableRow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default)]
    pub cells: Vec<String>,
    #[serde(default)]
    pub tone: BadgeTone,
}

/// One tab option inside [`WidgetNode::Tabs`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct TabItem {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
}

/// One metric card inside [`WidgetNode::Stats`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct StatItem {
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<String>,
    #[serde(default)]
    pub tone: BadgeTone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

fn default_progress_max() -> f64 {
    1.0
}

/// Declarative AST node inside a plugin inspector panel or full-pane plugin block.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WidgetNode {
    Section {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        children: Vec<WidgetNode>,
    },
    Row {
        #[serde(default)]
        children: Vec<WidgetNode>,
    },
    Text {
        text: String,
        #[serde(default)]
        tone: BadgeTone,
        #[serde(default)]
        style: TextStyle,
        #[serde(default)]
        multiline: bool,
    },
    Markdown {
        text: String,
    },
    KeyValue {
        key: String,
        value: String,
        #[serde(default)]
        tone: BadgeTone,
        #[serde(default)]
        monospace: bool,
    },
    Progress {
        value: f64,
        #[serde(default = "default_progress_max")]
        max: f64,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        sublabel: Option<String>,
        #[serde(default)]
        style: ProgressStyle,
        #[serde(default)]
        tone: BadgeTone,
    },
    List {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        items: Vec<ListItem>,
        #[serde(default)]
        empty_text: Option<String>,
    },
    Button {
        id: String,
        label: String,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        style: ButtonStyle,
        #[serde(default)]
        disabled: bool,
        #[serde(default)]
        action: Option<String>,
        #[serde(default)]
        args: Option<Value>,
    },
    Table {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default)]
        columns: Vec<TableColumn>,
        #[serde(default)]
        rows: Vec<TableRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        empty_text: Option<String>,
        #[serde(default)]
        selectable: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected_row: Option<String>,
    },
    Tabs {
        id: String,
        #[serde(default)]
        tabs: Vec<TabItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active: Option<String>,
    },
    Code {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_line: Option<u32>,
    },
    Diff {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Stats {
        #[serde(default)]
        items: Vec<StatItem>,
    },
    Badge {
        text: String,
        #[serde(default)]
        tone: BadgeTone,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<String>,
    },
    Input {
        id: String,
        #[serde(default)]
        value: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        submit_label: Option<String>,
    },
    /// Forward-compatibility fallback when decoding unrecognized node kinds from newer daemons.
    #[serde(other)]
    Unknown,
}

/// Parameters of [`method::UI_PANEL_SET`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct PanelSpec {
    pub id: String,
    pub pane: Option<crate::PaneId>,
    pub title: String,
    pub icon: Option<String>,
    pub order: i32,
    pub nodes: Vec<WidgetNode>,
}

/// A registered plugin inspector panel in [`WidgetsSnapshot`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct PanelInfo {
    pub plugin: String,
    pub id: String,
    pub pane: Option<crate::PaneId>,
    pub title: String,
    pub icon: Option<String>,
    pub order: i32,
    pub nodes: Vec<WidgetNode>,
    pub updated_seq: u64,
}

/// Response payload of [`method::UI_WIDGETS_LIST`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct WidgetsSnapshot {
    pub badges: Vec<BadgeInfo>,
    pub panels: Vec<PanelInfo>,
    pub seq: u64,
}

/// Parameters of [`method::UI_PANEL_ACTION`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct PanelActionInvoke {
    pub plugin: String,
    pub panel_id: String,
    pub button_id: String,
    pub pane: Option<crate::PaneId>,
}

/// Parameters of [`method::UI_BADGE_CLEAR`] and [`method::UI_PANEL_CLEAR`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct WidgetClear {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
}

/// Parameters of [`method::UI_WIDGETS_LIST`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct WidgetsListParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
}

/// Change category in [`WidgetsChangedNotice`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WidgetsChangedKind {
    Badges,
    Panels,
    #[default]
    All,
}

/// Payload of [`notice::UI_WIDGETS_CHANGED`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct WidgetsChangedNotice {
    pub kind: WidgetsChangedKind,
    pub seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
}

/// Payload of [`notice::UI_PANEL_ACTION`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct PanelActionNotice {
    pub plugin: String,
    pub panel_id: String,
    pub button_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    pub source: String,
}

// MARK: - Full-Pane Plugin Blocks

/// Definition of a full-pane plugin block type sent via [`method::BLOCKS_DEFINE`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BlockTypeDef {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// When true, the daemon buffers interactions until the owner signals [`method::BLOCKS_READY`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defer_input: bool,
}

/// Registered full-pane plugin block type returned by [`method::BLOCKS_TYPES`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BlockTypeInfo {
    pub plugin: String,
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Parameters of [`method::BLOCKS_OPEN`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct BlockOpenParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split: Option<String>,
    #[serde(default)]
    pub background: bool,
}

/// Parameters of [`method::BLOCKS_CLOSE`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BlockCloseParams {
    pub id: String,
}

/// Parameters of [`method::BLOCKS_RENDER`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct BlockRenderParams {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub nodes: Vec<WidgetNode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dock: Vec<WidgetNode>,
}

/// Parameters of [`method::BLOCKS_STATE_SAVE`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct BlockStateSaveParams {
    pub id: String,
    pub state: Value,
}

/// Interactive event type dispatched via [`method::BLOCKS_EVENT`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlockEventKind {
    #[default]
    Button,
    Input,
    Tab,
    TableSelect,
    ListSelect,
    Custom,
}

/// Parameters of [`method::BLOCKS_EVENT`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct BlockEventParams {
    pub id: String,
    #[serde(default)]
    pub kind: BlockEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
}

/// Parameters of [`method::BLOCKS_KEY`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BlockKeyParams {
    pub id: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modifiers: Vec<String>,
}

/// Live full-pane plugin block instance returned by [`method::BLOCKS_LIST`] and [`notice::BLOCK_UPDATED`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct BlockInfo {
    pub id: String,
    pub plugin: String,
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    #[serde(default)]
    pub nodes: Vec<WidgetNode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dock: Vec<WidgetNode>,
    /// Whether the block has completed at least one successful render (even if empty).
    #[serde(default)]
    pub has_rendered: bool,
    /// Whether the block is still running its startup `init` gate before accepting live input.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub initializing: bool,
    /// Whether the block's startup `init` failed terminally (queued input dropped, retry allowed).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub init_failed: bool,
    /// Optional error message from a failed `init`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_error: Option<String>,
    pub updated_seq: u64,
}

/// Payload of [`notice::BLOCK_CLOSED`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BlockClosedNotice {
    pub id: String,
    pub plugin: String,
    pub kind: String,
    pub seq: u64,
}

/// Payload of [`notice::BLOCK_TYPES_CHANGED`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BlockTypesChangedNotice {
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
}

/// Payload of [`notice::BLOCK_INVOKE_INIT`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct BlockInvokeInit {
    pub id: String,
    pub plugin: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<crate::PaneId>,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub saved: Value,
    #[serde(default)]
    pub generation: u64,
}

/// Payload of [`notice::BLOCK_INVOKE_EVENT`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct BlockInvokeEvent {
    pub id: String,
    pub kind: String,
    pub event: BlockEventParams,
    pub source: String,
    #[serde(default)]
    pub generation: u64,
}

/// Payload of [`notice::BLOCK_INVOKE_KEY`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BlockInvokeKey {
    pub id: String,
    pub kind: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modifiers: Vec<String>,
    pub source: String,
    #[serde(default)]
    pub generation: u64,
}

/// Payload of [`notice::BLOCK_INVOKE_CLOSE`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BlockInvokeClose {
    pub id: String,
    pub kind: String,
}

// MARK: - Declarative Command Lenses

/// Definition of a declarative command lens sent via [`method::LENSES_DEFINE`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct LensDef {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub patterns: Vec<String>,
    #[serde(default)]
    pub priority: i32,
}

/// Catalog entry returned by [`method::LENSES_LIST`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct LensInfo {
    pub id: String,
    pub source: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub patterns: Vec<String>,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default)]
    pub enabled: bool,
}

/// Parameters of [`method::LENSES_GET`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct LensGetParams {
    pub pane: crate::PaneId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<u64>,
}

/// Parameters of [`method::LENSES_RENDER`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct LensRenderParams {
    pub pane: crate::PaneId,
    pub block_id: u64,
    pub lens_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub nodes: Vec<WidgetNode>,
}

/// Structured command lens view emitted by [`method::LENSES_GET`] and [`notice::LENS_UPDATED`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct LensView {
    pub pane: crate::PaneId,
    pub block_id: u64,
    pub lens_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub nodes: Vec<WidgetNode>,
    pub updated_seq: u64,
}

/// Payload of [`notice::LENS_CLEARED`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct LensClearedNotice {
    pub pane: crate::PaneId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<u64>,
    pub seq: u64,
}

/// Validated hyperlink attached to a [`LensInvokeLine`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct LensInvokeLink {
    pub url: String,
    pub start_col: usize,
    pub end_col: usize,
}

/// One normalized line passed to a plugin lens parser via [`notice::LENS_INVOKE_PARSE`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct LensInvokeLine {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<LensInvokeLink>,
}

/// Payload of [`notice::LENS_INVOKE_PARSE`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct LensInvokeParse {
    pub pane: crate::PaneId,
    pub block_id: u64,
    pub lens_id: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub lines: Vec<LensInvokeLine>,
}

/// Returns `true` if `c` belongs to Unicode general category `Cf` (Format).
fn is_unicode_format_char(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// Whether `c` is a forbidden control, line-separator, or bidi scalar in widget text.
///
/// Multiline text (`allow_multiline == true`) permits `\n` and `\t` while rejecting all other
/// C0 (`\0`, `\u{0001}..=\u{001F}`), DEL (`\u{007F}`), C1 (`\u{0080}..=\u{009F}`), Unicode
/// line/paragraph separators (`\u{2028}`, `\u{2029}`), and bidirectional override/isolate
/// controls (`\u{202A}..=\u{202E}`, `\u{2066}..=\u{2069}`, `\u{061C}`, `\u{200E}`, `\u{200F}`).
pub fn is_forbidden_widget_scalar(c: char, allow_multiline: bool) -> bool {
    if allow_multiline && matches!(c, '\n' | '\t') {
        return false;
    }
    c.is_control()
        || matches!(
            c,
            '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
        )
}

/// Stricter scalar policy for untrusted in-band flow cards: rejects all Unicode format (`Cf`)
/// scalars (including zero-width spaces, joiners, BOM, and tag characters) in addition to
/// [`is_forbidden_widget_scalar`].
pub fn is_forbidden_flow_scalar(c: char, allow_multiline: bool) -> bool {
    is_forbidden_widget_scalar(c, allow_multiline) || is_unicode_format_char(c)
}

/// Validates a widget, panel, or button identifier: `1..=WIDGET_MAX_ID_BYTES` ASCII bytes in
/// `[a-zA-Z0-9._-]`.
pub fn validate_widget_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > WIDGET_MAX_ID_BYTES {
        return Err(format!("widget id must be 1..={WIDGET_MAX_ID_BYTES} bytes"));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("widget id must contain only ASCII [a-zA-Z0-9._-]".into());
    }
    Ok(())
}

/// Validates a widget icon identifier: `1..=WIDGET_MAX_ICON_BYTES` ASCII bytes in `[a-zA-Z0-9._-]`.
pub fn validate_widget_icon(icon: &str) -> Result<(), String> {
    if icon.is_empty() || icon.len() > WIDGET_MAX_ICON_BYTES {
        return Err(format!(
            "widget icon must be 1..={WIDGET_MAX_ICON_BYTES} bytes"
        ));
    }
    if !icon
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("widget icon must contain only ASCII [a-zA-Z0-9._-]".into());
    }
    Ok(())
}

/// Validates UTF-8 byte length and scalar safety of a widget display string.
pub fn validate_widget_text(
    text: &str,
    max_bytes: usize,
    allow_multiline: bool,
    field: &str,
) -> Result<(), String> {
    if text.len() > max_bytes {
        return Err(format!("{field} must not exceed {max_bytes} bytes"));
    }
    if text
        .chars()
        .any(|c| is_forbidden_widget_scalar(c, allow_multiline))
    {
        return Err(format!(
            "{field} contains forbidden control or bidi characters"
        ));
    }
    Ok(())
}

fn validate_flow_text(
    text: &str,
    max_bytes: usize,
    allow_multiline: bool,
    field: &str,
) -> Result<(), String> {
    if text.len() > max_bytes {
        return Err(format!("{field} must not exceed {max_bytes} bytes"));
    }
    if text
        .chars()
        .any(|c| is_forbidden_flow_scalar(c, allow_multiline))
    {
        return Err(format!(
            "{field} contains forbidden control, format, or bidi characters"
        ));
    }
    Ok(())
}

/// Validates a URL referenced in a declarative widget (e.g. Markdown link): allows `http://` and
/// `https://` only and rejects whitespace, control/bidi scalars, and unsafe authority forms.
pub fn validate_widget_url(raw: &str) -> Result<String, String> {
    crate::validate_browser_url(raw)
}

/// Validates a [`BadgeSpec`] for bounds, ID/icon grammar, and scalar sanitization.
pub fn validate_badge_spec(spec: &BadgeSpec) -> Result<(), String> {
    validate_widget_id(&spec.id)?;
    validate_widget_text(&spec.text, WIDGET_MAX_TITLE_BYTES, false, "badge.text")?;
    if let Some(ref icon) = spec.icon {
        validate_widget_icon(icon)?;
    }
    if let Some(ref tooltip) = spec.tooltip {
        validate_widget_text(tooltip, WIDGET_MAX_SHORT_TEXT_BYTES, false, "badge.tooltip")?;
    }
    Ok(())
}

#[derive(Default)]
struct WidgetValidationState<'a> {
    node_count: usize,
    max_nodes: usize,
    button_ids: std::collections::HashSet<&'a str>,
    table_ids: std::collections::HashSet<&'a str>,
    tabs_ids: std::collections::HashSet<&'a str>,
    input_ids: std::collections::HashSet<&'a str>,
    allow_block_controls: bool,
    strict_flow_scalars: bool,
}

impl WidgetValidationState<'_> {
    fn check_text(
        &self,
        text: &str,
        max_bytes: usize,
        allow_multiline: bool,
        field: &str,
    ) -> Result<(), String> {
        if self.strict_flow_scalars {
            validate_flow_text(text, max_bytes, allow_multiline, field)
        } else {
            validate_widget_text(text, max_bytes, allow_multiline, field)
        }
    }
}

fn validate_widget_node<'a>(
    node: &'a WidgetNode,
    depth: usize,
    state: &mut WidgetValidationState<'a>,
) -> Result<(), String> {
    if depth > WIDGET_MAX_DEPTH {
        return Err(format!(
            "widget tree exceeds maximum nesting depth of {WIDGET_MAX_DEPTH}"
        ));
    }
    state.node_count += 1;
    if state.node_count > state.max_nodes {
        return Err(format!(
            "widget tree exceeds maximum of {} nodes",
            state.max_nodes
        ));
    }
    match node {
        WidgetNode::Section { title, children } => {
            if let Some(title) = title {
                state.check_text(title, WIDGET_MAX_TITLE_BYTES, false, "section.title")?;
            }
            for child in children {
                validate_widget_node(child, depth + 1, state)?;
            }
        }
        WidgetNode::Row { children } => {
            for child in children {
                validate_widget_node(child, depth + 1, state)?;
            }
        }
        WidgetNode::Text {
            text,
            tone: _,
            style: _,
            multiline,
        } => {
            let max_bytes = if *multiline {
                WIDGET_MAX_MARKDOWN_BYTES
            } else {
                WIDGET_MAX_SHORT_TEXT_BYTES
            };
            state.check_text(text, max_bytes, *multiline, "text.text")?;
        }
        WidgetNode::Markdown { text } => {
            state.check_text(text, WIDGET_MAX_MARKDOWN_BYTES, true, "markdown.text")?;
        }
        WidgetNode::KeyValue {
            key,
            value,
            tone: _,
            monospace: _,
        } => {
            state.check_text(key, WIDGET_MAX_TITLE_BYTES, false, "key_value.key")?;
            state.check_text(value, WIDGET_MAX_SHORT_TEXT_BYTES, false, "key_value.value")?;
        }
        WidgetNode::Progress {
            value,
            max,
            label,
            sublabel,
            style: _,
            tone: _,
        } => {
            if !value.is_finite() || *value < 0.0 {
                return Err("progress.value must be finite and non-negative".into());
            }
            if !max.is_finite() || *max <= 0.0 {
                return Err("progress.max must be finite and greater than 0".into());
            }
            if let Some(label) = label {
                state.check_text(label, WIDGET_MAX_SHORT_TEXT_BYTES, false, "progress.label")?;
            }
            if let Some(sublabel) = sublabel {
                state.check_text(
                    sublabel,
                    WIDGET_MAX_SHORT_TEXT_BYTES,
                    false,
                    "progress.sublabel",
                )?;
            }
        }
        WidgetNode::List {
            title,
            items,
            empty_text,
        } => {
            if let Some(title) = title {
                state.check_text(title, WIDGET_MAX_SHORT_TEXT_BYTES, false, "list.title")?;
            }
            if let Some(empty_text) = empty_text {
                state.check_text(
                    empty_text,
                    WIDGET_MAX_SHORT_TEXT_BYTES,
                    false,
                    "list.empty_text",
                )?;
            }
            if items.len() > WIDGET_MAX_LIST_ITEMS {
                return Err(format!(
                    "list exceeds maximum of {WIDGET_MAX_LIST_ITEMS} items"
                ));
            }
            for item in items {
                state.node_count += 1;
                if state.node_count > state.max_nodes {
                    return Err(format!(
                        "widget tree exceeds maximum of {} nodes",
                        state.max_nodes
                    ));
                }
                if let Some(ref id) = item.id {
                    validate_widget_id(id)?;
                }
                state.check_text(
                    &item.title,
                    WIDGET_MAX_SHORT_TEXT_BYTES,
                    false,
                    "list.item.title",
                )?;
                if let Some(ref subtitle) = item.subtitle {
                    state.check_text(
                        subtitle,
                        WIDGET_MAX_SHORT_TEXT_BYTES,
                        false,
                        "list.item.subtitle",
                    )?;
                }
                if let Some(ref badge) = item.badge {
                    state.check_text(
                        badge,
                        WIDGET_MAX_SHORT_TEXT_BYTES,
                        false,
                        "list.item.badge",
                    )?;
                }
                if let Some(ref icon) = item.icon {
                    validate_widget_icon(icon)?;
                }
            }
        }
        WidgetNode::Button {
            id,
            label,
            icon,
            style: _,
            disabled: _,
            action,
            args,
        } => {
            validate_widget_id(id)?;
            if !state.button_ids.insert(id.as_str()) {
                return Err(format!("duplicate button id {id:?}"));
            }
            state.check_text(label, WIDGET_MAX_TITLE_BYTES, false, "button.label")?;
            if let Some(icon) = icon {
                validate_widget_icon(icon)?;
            }
            if let Some(action) = action
                && !valid_action_name(action)
            {
                return Err(format!("invalid button action {action:?}"));
            }
            if let Some(args) = args {
                let encoded_len = serde_json::to_vec(args)
                    .map_err(|e| format!("invalid button.args: {e}"))?
                    .len();
                if encoded_len > WIDGET_MAX_ACTION_ARGS_BYTES {
                    return Err(format!(
                        "button.args exceeds maximum of {WIDGET_MAX_ACTION_ARGS_BYTES} bytes"
                    ));
                }
            }
        }
        WidgetNode::Table {
            id,
            columns,
            rows,
            empty_text,
            selectable,
            selected_row,
        } => {
            if *selectable && !state.allow_block_controls {
                return Err("selectable table is not supported in inspector panels".into());
            }
            if let Some(id) = id {
                validate_widget_id(id)?;
                if !state.table_ids.insert(id.as_str()) {
                    return Err(format!("duplicate table id {id:?}"));
                }
            } else if *selectable {
                return Err("selectable table requires an id".into());
            }
            if columns.is_empty() || columns.len() > WIDGET_MAX_TABLE_COLUMNS {
                return Err(format!(
                    "table.columns must have 1..={WIDGET_MAX_TABLE_COLUMNS} items"
                ));
            }
            if rows.len() > WIDGET_MAX_TABLE_ROWS {
                return Err(format!(
                    "table.rows exceeds maximum of {WIDGET_MAX_TABLE_ROWS} rows"
                ));
            }
            let mut col_ids = std::collections::HashSet::with_capacity(columns.len());
            let mut weight_sum: f64 = 0.0;
            for col in columns {
                validate_widget_id(&col.id)?;
                if !col_ids.insert(col.id.as_str()) {
                    return Err(format!("duplicate table column id {:?}", col.id));
                }
                state.check_text(&col.label, WIDGET_MAX_TITLE_BYTES, false, "table.column.label")?;
                let weight = if let Some(w) = col.width_weight {
                    if !w.is_finite() || w <= 0.0 {
                        return Err(
                            "table.column.width_weight must be finite and greater than 0".into(),
                        );
                    }
                    w
                } else {
                    1.0
                };
                weight_sum += weight;
            }
            if !weight_sum.is_finite() || weight_sum <= 0.0 {
                return Err("table.columns width_weight sum must be finite".into());
            }
            if let Some(empty_text) = empty_text {
                state.check_text(
                    empty_text,
                    WIDGET_MAX_SHORT_TEXT_BYTES,
                    false,
                    "table.empty_text",
                )?;
            }
            if let Some(selected_row) = selected_row {
                validate_widget_id(selected_row)?;
            }
            let mut row_ids = std::collections::HashSet::with_capacity(rows.len());
            for row in rows {
                state.node_count += 1;
                if state.node_count > state.max_nodes {
                    return Err(format!(
                        "widget tree exceeds maximum of {} nodes",
                        state.max_nodes
                    ));
                }
                if let Some(ref id) = row.id {
                    validate_widget_id(id)?;
                    if !row_ids.insert(id.as_str()) {
                        return Err(format!("duplicate table row id {id:?}"));
                    }
                }
                if row.cells.len() > columns.len() {
                    return Err("table.row.cells exceeds table.columns length".into());
                }
                for cell in &row.cells {
                    state.check_text(
                        cell,
                        WIDGET_MAX_SHORT_TEXT_BYTES,
                        false,
                        "table.row.cell",
                    )?;
                }
            }
        }
        WidgetNode::Tabs { id, tabs, active } => {
            if !state.allow_block_controls {
                return Err("tabs widget is not supported in inspector panels".into());
            }
            validate_widget_id(id)?;
            if !state.tabs_ids.insert(id.as_str()) {
                return Err(format!("duplicate tabs id {id:?}"));
            }
            if tabs.is_empty() || tabs.len() > WIDGET_MAX_TABS {
                return Err(format!("tabs must have 1..={WIDGET_MAX_TABS} items"));
            }
            let mut tab_ids = std::collections::HashSet::with_capacity(tabs.len());
            for tab in tabs {
                state.node_count += 1;
                if state.node_count > state.max_nodes {
                    return Err(format!(
                        "widget tree exceeds maximum of {} nodes",
                        state.max_nodes
                    ));
                }
                validate_widget_id(&tab.id)?;
                if !tab_ids.insert(tab.id.as_str()) {
                    return Err(format!("duplicate tab id {:?}", tab.id));
                }
                state.check_text(&tab.label, WIDGET_MAX_TITLE_BYTES, false, "tabs.tab.label")?;
                if let Some(ref icon) = tab.icon {
                    validate_widget_icon(icon)?;
                }
                if let Some(ref badge) = tab.badge {
                    state.check_text(badge, WIDGET_MAX_TITLE_BYTES, false, "tabs.tab.badge")?;
                }
            }
            if let Some(active) = active {
                validate_widget_id(active)?;
            }
        }
        WidgetNode::Code {
            text,
            lang,
            start_line: _,
        } => {
            state.check_text(text, WIDGET_MAX_CODE_BYTES, true, "code.text")?;
            if let Some(lang) = lang
                && (lang.is_empty()
                    || lang.len() > WIDGET_MAX_LANG_BYTES
                    || !lang
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+')))
            {
                return Err(format!(
                    "code.lang must be 1..={WIDGET_MAX_LANG_BYTES} ASCII [a-zA-Z0-9._-+]"
                ));
            }
        }
        WidgetNode::Diff { text, path } => {
            state.check_text(text, WIDGET_MAX_DIFF_BYTES, true, "diff.text")?;
            if let Some(path) = path {
                state.check_text(path, WIDGET_MAX_SHORT_TEXT_BYTES, false, "diff.path")?;
            }
        }
        WidgetNode::Stats { items } => {
            if items.len() > WIDGET_MAX_STATS {
                return Err(format!("stats exceeds maximum of {WIDGET_MAX_STATS} items"));
            }
            for item in items {
                state.node_count += 1;
                if state.node_count > state.max_nodes {
                    return Err(format!(
                        "widget tree exceeds maximum of {} nodes",
                        state.max_nodes
                    ));
                }
                state.check_text(&item.label, WIDGET_MAX_TITLE_BYTES, false, "stats.item.label")?;
                state.check_text(&item.value, WIDGET_MAX_TITLE_BYTES, false, "stats.item.value")?;
                if let Some(ref delta) = item.delta {
                    state.check_text(
                        delta,
                        WIDGET_MAX_TITLE_BYTES,
                        false,
                        "stats.item.delta",
                    )?;
                }
                if let Some(ref icon) = item.icon {
                    validate_widget_icon(icon)?;
                }
            }
        }
        WidgetNode::Badge { text, tone: _, icon } => {
            state.check_text(text, WIDGET_MAX_TITLE_BYTES, false, "badge.text")?;
            if let Some(icon) = icon {
                validate_widget_icon(icon)?;
            }
        }
        WidgetNode::Input {
            id,
            value,
            placeholder,
            submit_label,
        } => {
            if !state.allow_block_controls {
                return Err("input widget is not supported in inspector panels".into());
            }
            validate_widget_id(id)?;
            if !state.input_ids.insert(id.as_str()) {
                return Err(format!("duplicate input id {id:?}"));
            }
            state.check_text(value, WIDGET_MAX_INPUT_BYTES, false, "input.value")?;
            if let Some(placeholder) = placeholder {
                state.check_text(
                    placeholder,
                    WIDGET_MAX_SHORT_TEXT_BYTES,
                    false,
                    "input.placeholder",
                )?;
            }
            if let Some(submit_label) = submit_label {
                state.check_text(
                    submit_label,
                    WIDGET_MAX_TITLE_BYTES,
                    false,
                    "input.submit_label",
                )?;
            }
        }
        WidgetNode::Unknown => {
            return Err("unknown widget node kind".into());
        }
    }
    Ok(())
}

/// Validates a [`PanelSpec`] for bounds, nesting depth, node count, unique control IDs,
/// ID/icon/action grammar, finite progress values, and scalar sanitization.
pub fn validate_panel_spec(spec: &PanelSpec) -> Result<(), String> {
    validate_widget_id(&spec.id)?;
    validate_widget_text(&spec.title, WIDGET_MAX_TITLE_BYTES, false, "panel.title")?;
    if let Some(ref icon) = spec.icon {
        validate_widget_icon(icon)?;
    }
    let mut state = WidgetValidationState {
        max_nodes: WIDGET_MAX_NODES_PER_PANEL,
        ..Default::default()
    };
    for node in &spec.nodes {
        validate_widget_node(node, 1, &mut state)?;
    }
    Ok(())
}

/// Validates a [`BlockTypeDef`] sent via [`method::BLOCKS_DEFINE`].
pub fn validate_block_type_def(def: &BlockTypeDef) -> Result<(), String> {
    validate_widget_id(&def.id)?;
    validate_widget_text(&def.title, WIDGET_MAX_TITLE_BYTES, false, "block.title")?;
    if let Some(ref icon) = def.icon {
        validate_widget_icon(icon)?;
    }
    if let Some(ref description) = def.description {
        validate_widget_text(
            description,
            BLOCK_MAX_DESCRIPTION_BYTES,
            false,
            "block.description",
        )?;
    }
    Ok(())
}

/// Validates a [`BlockOpenParams`] payload.
pub fn validate_block_open_params(params: &BlockOpenParams) -> Result<(), String> {
    if let Some(ref plugin) = params.plugin {
        validate_widget_text(plugin, 128, false, "block.plugin")?;
    }
    validate_widget_id(&params.kind)?;
    if let Some(ref id) = params.id {
        validate_widget_id(id)?;
    }
    if let Some(ref title) = params.title {
        validate_widget_text(title, WIDGET_MAX_TITLE_BYTES, false, "block.title")?;
    }
    if let Some(ref split) = params.split
        && !matches!(split.as_str(), "right" | "down" | "left" | "up")
    {
        return Err(format!("split {split:?}: use right, down, left or up"));
    }
    if let Some(ref args) = params.args {
        let len = serde_json::to_vec(args)
            .map_err(|e| format!("invalid block.args: {e}"))?
            .len();
        if len > BLOCK_MAX_ARGS_BYTES {
            return Err(format!(
                "block.args exceeds maximum of {BLOCK_MAX_ARGS_BYTES} bytes"
            ));
        }
    }
    Ok(())
}

/// Validates a [`BlockRenderParams`] payload.
pub fn validate_block_render_params(params: &BlockRenderParams) -> Result<(), String> {
    validate_widget_id(&params.id)?;
    if let Some(ref title) = params.title {
        validate_widget_text(title, WIDGET_MAX_TITLE_BYTES, false, "block.title")?;
    }
    if let Some(ref icon) = params.icon {
        validate_widget_icon(icon)?;
    }
    let mut state = WidgetValidationState {
        max_nodes: BLOCK_MAX_NODES,
        allow_block_controls: true,
        ..Default::default()
    };
    for node in &params.nodes {
        validate_widget_node(node, 1, &mut state)?;
    }
    // Separate node count cap for dock while sharing control ID uniqueness sets across nodes + dock.
    state.node_count = 0;
    state.max_nodes = BLOCK_MAX_DOCK_NODES;
    for node in &params.dock {
        validate_widget_node(node, 1, &mut state)?;
    }
    Ok(())
}

/// Validates a [`BlockEventParams`] payload.
pub fn validate_block_event_params(params: &BlockEventParams) -> Result<(), String> {
    validate_widget_id(&params.id)?;
    if let Some(ref control_id) = params.control_id {
        validate_widget_id(control_id)?;
    }
    if let Some(ref value) = params.value {
        validate_widget_text(value, WIDGET_MAX_INPUT_BYTES, false, "block.event.value")?;
    }
    if let Some(ref row_id) = params.row_id {
        validate_widget_id(row_id)?;
    }
    if let Some(ref tab_id) = params.tab_id {
        validate_widget_id(tab_id)?;
    }
    if let Some(ref args) = params.args {
        let len = serde_json::to_vec(args)
            .map_err(|e| format!("invalid block.event.args: {e}"))?
            .len();
        if len > BLOCK_MAX_ARGS_BYTES {
            return Err(format!(
                "block.event.args exceeds maximum of {BLOCK_MAX_ARGS_BYTES} bytes"
            ));
        }
    }
    Ok(())
}

/// Validates a [`BlockKeyParams`] payload.
pub fn validate_block_key_params(params: &BlockKeyParams) -> Result<(), String> {
    validate_widget_id(&params.id)?;
    if params.key.is_empty() {
        return Err("block key must not be empty".into());
    }
    validate_widget_text(&params.key, BLOCK_MAX_KEY_BYTES, false, "block.key")?;
    if params.modifiers.len() > BLOCK_MAX_KEY_MODIFIERS {
        return Err(format!(
            "block.modifiers exceeds maximum of {BLOCK_MAX_KEY_MODIFIERS}"
        ));
    }
    for m in &params.modifiers {
        validate_widget_text(m, BLOCK_MAX_KEY_BYTES, false, "block.modifier")?;
    }
    Ok(())
}

/// Validates a [`BlockStateSaveParams`] payload.
pub fn validate_block_state_save_params(params: &BlockStateSaveParams) -> Result<(), String> {
    validate_widget_id(&params.id)?;
    let len = serde_json::to_vec(&params.state)
        .map_err(|e| format!("invalid block state JSON: {e}"))?
        .len();
    if len > BLOCK_MAX_SAVED_STATE_BYTES {
        return Err(format!(
            "block state exceeds maximum of {BLOCK_MAX_SAVED_STATE_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Validates a [`PanelActionInvoke`] request payload.
pub fn validate_panel_action_invoke(invoke: &PanelActionInvoke) -> Result<(), String> {
    if invoke.plugin.is_empty() {
        return Err("plugin must not be empty".into());
    }
    validate_widget_text(&invoke.plugin, 128, false, "plugin")?;
    validate_widget_id(&invoke.panel_id)?;
    validate_widget_id(&invoke.button_id)?;
    Ok(())
}

/// Validates a [`LensDef`] sent via [`method::LENSES_DEFINE`].
pub fn validate_lens_def(def: &LensDef) -> Result<(), String> {
    validate_widget_id(&def.id)?;
    validate_widget_text(&def.title, WIDGET_MAX_TITLE_BYTES, false, "lens.title")?;
    if let Some(ref icon) = def.icon {
        validate_widget_icon(icon)?;
    }
    if def.patterns.is_empty() || def.patterns.len() > LENS_MAX_PATTERNS_PER_DEF {
        return Err(format!(
            "lens.patterns must have 1..={LENS_MAX_PATTERNS_PER_DEF} entries"
        ));
    }
    for pat in &def.patterns {
        if pat.is_empty() {
            return Err("lens pattern must not be empty".into());
        }
        validate_widget_text(pat, LENS_MAX_PATTERN_BYTES, false, "lens.pattern")?;
    }
    Ok(())
}

/// Validates a [`LensRenderParams`] payload sent via [`method::LENSES_RENDER`].
pub fn validate_lens_render_params(params: &LensRenderParams) -> Result<(), String> {
    if params.block_id == 0 {
        return Err("lens block_id must be non-zero".into());
    }
    validate_widget_id(&params.lens_id)?;
    if let Some(ref title) = params.title {
        validate_widget_text(title, WIDGET_MAX_TITLE_BYTES, false, "lens.title")?;
    }
    let mut state = WidgetValidationState {
        max_nodes: BLOCK_MAX_NODES,
        ..Default::default()
    };
    for node in &params.nodes {
        validate_widget_node(node, 1, &mut state)?;
    }
    Ok(())
}

/// Validates a [`LensView`] payload before storing or broadcasting.
pub fn validate_lens_view(view: &LensView) -> Result<(), String> {
    if view.block_id == 0 {
        return Err("lens block_id must be non-zero".into());
    }
    validate_widget_id(&view.lens_id)?;
    validate_widget_text(&view.title, WIDGET_MAX_TITLE_BYTES, false, "lens.title")?;
    let mut state = WidgetValidationState {
        max_nodes: BLOCK_MAX_NODES,
        ..Default::default()
    };
    for node in &view.nodes {
        validate_widget_node(node, 1, &mut state)?;
    }
    Ok(())
}

// MARK: - In-Band Rich Flow Cards

/// Payload of a fire-and-forget in-band rich flow card (`ESC _ thurm;flow;<json> ESC \`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct FlowCardSpec {
    pub v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub nodes: Vec<WidgetNode>,
}

/// Scans a single Markdown segment using inline token recognition matching
/// `PluginWidgetMarkdown.parseInline`: skips confirmed inline code spans `` `...` `` (while
/// unclosed backticks remain scanned), validates complete `[label](url)` link tokens (with
/// non-empty label), and validates angle-bracket autolinks `<scheme:...>`.
fn validate_markdown_segment_urls(seg: &str) -> Result<(), String> {
    let bytes = seg.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Inline code: skip confirmed non-empty `` `...` `` spans so code examples like
        // `items[i](value)` are not mistaken for links. Unclosed backticks are NOT skipped.
        if bytes[i] == b'`'
            && let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b'`')
            && rel_end > 0
        {
            i = i + 1 + rel_end + 1;
            continue;
        }
        // Link: `[label](url)` matching Swift's `PluginWidgetMarkdown.parseInline` scan.
        if bytes[i] == b'['
            && let Some(rel_close_bracket) = bytes[i + 1..].iter().position(|&b| b == b']')
        {
            let close_bracket = i + 1 + rel_close_bracket;
            if bytes.get(close_bracket + 1) == Some(&b'(')
                && let Some(rel_close_paren) =
                    bytes[close_bracket + 2..].iter().position(|&b| b == b')')
            {
                let label = &seg[i + 1..close_bracket];
                let url_start = close_bracket + 2;
                let close_paren = url_start + rel_close_paren;
                if !label.is_empty() {
                    let href = seg[url_start..close_paren].trim_matches([' ', '\t']);
                    validate_widget_url(href)?;
                }
                i = close_paren + 1;
                continue;
            }
        }
        // Bare autolinks `<scheme:...>` outside confirmed code spans.
        if bytes[i] == b'<'
            && let Some(close_rel) =
                bytes[i + 1..].iter().position(|&b| b == b'>' || b == b'\n' || b == b' ')
        {
            let close = i + 1 + close_rel;
            if bytes[close] == b'>' {
                let inner = &seg[i + 1..close];
                if let Some((scheme, _)) = inner.split_once(':')
                    && !scheme.is_empty()
                    && scheme.as_bytes()[0].is_ascii_alphabetic()
                    && scheme
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
                {
                    validate_widget_url(inner)?;
                }
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    Ok(())
}

/// Validates inline Markdown links and angle-bracket autolinks `<scheme:...>` inside a flow card
/// node tree, rejecting any non-`http`/`https` URL or unsafe authority form.
///
/// Joins consecutive paragraph lines before scanning (matching Swift's `PluginWidgetMarkdown`)
/// so multi-line inline code spans are recognized while unclosed backticks and fenced code block
/// lines remain validated.
fn validate_markdown_inline_urls(text: &str) -> Result<(), String> {
    let mut paragraph: Vec<&str> = Vec::new();
    let mut in_fence = false;
    let flush_paragraph = |buf: &mut Vec<&str>| -> Result<(), String> {
        if !buf.is_empty() {
            let joined = buf.join(" ");
            buf.clear();
            validate_markdown_segment_urls(&joined)?;
        }
        Ok(())
    };

    for raw_line in text.split('\n') {
        let trimmed = raw_line.trim_matches(|c| c == ' ' || c == '\t');
        if trimmed.starts_with("```") {
            flush_paragraph(&mut paragraph)?;
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            validate_markdown_segment_urls(raw_line)?;
            continue;
        }
        if trimmed.is_empty() {
            flush_paragraph(&mut paragraph)?;
        } else if let Some(rest) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
            .or_else(|| trimmed.strip_prefix("- "))
            .or_else(|| trimmed.strip_prefix("* "))
        {
            flush_paragraph(&mut paragraph)?;
            validate_markdown_segment_urls(rest)?;
        } else {
            paragraph.push(trimmed);
        }
    }
    flush_paragraph(&mut paragraph)?;
    Ok(())
}

fn validate_flow_json_scalars(value: &Value, field: &str) -> Result<(), String> {
    match value {
        Value::String(s) => {
            if s.chars().any(|c| is_forbidden_flow_scalar(c, false)) {
                return Err(format!(
                    "{field} contains forbidden control, format, or bidi characters"
                ));
            }
        }
        Value::Array(items) => {
            for item in items {
                validate_flow_json_scalars(item, field)?;
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if k.chars().any(|c| is_forbidden_flow_scalar(c, false)) {
                    return Err(format!(
                        "{field} key contains forbidden control, format, or bidi characters"
                    ));
                }
                validate_flow_json_scalars(v, field)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_flow_node_safety(node: &WidgetNode) -> Result<(), String> {
    match node {
        WidgetNode::Markdown { text } => validate_markdown_inline_urls(text)?,
        WidgetNode::Button {
            args: Some(args), ..
        } => validate_flow_json_scalars(args, "button.args")?,
        WidgetNode::Section { children, .. } | WidgetNode::Row { children } => {
            for child in children {
                validate_flow_node_safety(child)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Validates a [`FlowCardSpec`] for version, bounds, scalar safety, and safe Markdown URLs.
pub fn validate_flow_card_spec(spec: &FlowCardSpec) -> Result<(), String> {
    if spec.v != FLOW_APC_VERSION {
        return Err(format!(
            "unsupported flow card version {} (expected {FLOW_APC_VERSION})",
            spec.v
        ));
    }
    if let Some(ref id) = spec.id {
        validate_widget_id(id)?;
    }
    if let Some(ref title) = spec.title {
        validate_flow_text(title, WIDGET_MAX_TITLE_BYTES, false, "flow.title")?;
    }
    if let Some(ref icon) = spec.icon {
        validate_widget_icon(icon)?;
    }
    if spec.nodes.is_empty() {
        return Err("flow.nodes must not be empty".into());
    }
    let mut state = WidgetValidationState {
        max_nodes: FLOW_MAX_NODES,
        strict_flow_scalars: true,
        ..Default::default()
    };
    for node in &spec.nodes {
        validate_widget_node(node, 1, &mut state)?;
        validate_flow_node_safety(node)?;
    }
    Ok(())
}

/// Parses and validates a raw JSON flow card APC payload, returning the validated spec,
/// its canonical JSON `nodes` array string, and the canonical JSON card payload bytes.
pub fn parse_and_validate_flow_card(
    json_bytes: &[u8],
) -> Result<(FlowCardSpec, String, Vec<u8>), String> {
    if json_bytes.len() > FLOW_MAX_APC_BYTES {
        return Err(format!(
            "flow card payload exceeds maximum of {FLOW_MAX_APC_BYTES} bytes"
        ));
    }
    let text = std::str::from_utf8(json_bytes).map_err(|_| "flow card payload is not valid UTF-8".to_owned())?;
    let spec: FlowCardSpec =
        serde_json::from_str(text).map_err(|e| format!("invalid flow card JSON: {e}"))?;
    validate_flow_card_spec(&spec)?;
    let nodes_json = serde_json::to_string(&spec.nodes)
        .map_err(|e| format!("failed to serialize flow nodes: {e}"))?;
    let canonical = serde_json::to_vec(&spec)
        .map_err(|e| format!("failed to serialize flow card: {e}"))?;
    if canonical
        .iter()
        .any(|&b| matches!(b, 0x1b | 0x07 | 0x18 | 0x1a))
    {
        return Err("canonical flow card payload contains forbidden APC control byte".into());
    }
    if canonical.len() > FLOW_MAX_APC_BYTES {
        return Err(format!(
            "canonical flow card payload exceeds maximum of {FLOW_MAX_APC_BYTES} bytes"
        ));
    }
    Ok((spec, nodes_json, canonical))
}

/// Strips forbidden control, bidi, format, and line-separator scalars from `raw`.
/// Useful for CLI emitters sanitizing external command output before validation.
pub fn sanitize_widget_string(raw: &str, max_bytes: usize, allow_multiline: bool) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    for c in raw.chars() {
        let mapped = if !allow_multiline && matches!(c, '\n' | '\r' | '\t') {
            ' '
        } else if allow_multiline && c == '\r' {
            continue;
        } else {
            c
        };
        if is_forbidden_flow_scalar(mapped, allow_multiline) {
            continue;
        }
        if out.len() + mapped.len_utf8() > max_bytes {
            break;
        }
        out.push(mapped);
    }
    out
}

// ---------------------------------------------------------------------------------------------
// ACP (Agent Client Protocol) extension payloads (JSON only; postcard wire format unchanged)
// ---------------------------------------------------------------------------------------------

/// One ACP agent entry returned by [`method::ACP_AGENTS`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpAgentInfo {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli: Option<String>,
    pub source: String,
    pub available: bool,
    pub supports_message_cut: bool,
}

/// Request payload for [`method::ACP_START`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpStartRequest {
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    pub continue_last: bool,
    pub fork: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub add_dirs: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub forward_args: Vec<String>,
    /// Optional existing pane id to bind to; when omitted, the daemon creates a new pane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<u64>,
}

/// Response payload for [`method::ACP_START`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpStartResponse {
    pub pane: u64,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub supports_steering: bool,
    pub supports_fork: bool,
    pub supports_message_cut: bool,
}

/// Request payload for [`method::ACP_STEER`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpSteerRequest {
    pub pane: u64,
    pub text: String,
    /// Optional resolved attachment paths/tokens carried through steering or queued follow-ups.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    /// `"interrupt"` (default: steer mid-turn if supported, else cancel + run next) or
    /// `"follow_up"` (queue until the active turn finishes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    /// Echo the active turn from `acp.state_changed` for an explicit interrupt.
    /// Guarded steers wait for the agent to confirm delivery. Rejection does not queue
    /// a new prompt. A timeout means delivery is unknown and must not trigger a retry.
    /// When omitted, preserve the original delivery behavior for older clients.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_turn_id: Option<String>,
}

/// Response payload for [`method::ACP_STEER`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpSteerResponse {
    pub lane: String,
    pub queue_count: usize,
}

/// One selectable permission option advertised by an ACP session.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpPermissionOptionInfo {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

/// Request payload for [`method::ACP_PERMISSION`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpPermissionRequest {
    pub pane: u64,
    pub prompt_id: u64,
    /// Selected option id; omitted or empty cancels the permission prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_id: Option<String>,
    pub cancelled: bool,
}

/// Request payload for [`method::ACP_REWIND`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpRewindRequest {
    pub pane: u64,
    pub message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<u32>,
}

/// Request payload for [`method::ACP_FORK`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpForkRequest {
    pub pane: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<u32>,
}

/// Summary of an ACP subagent attached to a session.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpSubagentInfo {
    pub id: String,
    pub name: String,
    pub task: String,
    /// `"running"`, `"completed"`, `"failed"`, `"cancelled"`, or `"disconnected"`.
    pub state: String,
}

/// Maps a normalized user `AgentItem.seq` to its ACP rewindable `message_id`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpRewindTarget {
    pub seq: u64,
    pub message_id: String,
}

/// Live ACP session state notice broadcast via [`notice::ACP_STATE_CHANGED`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpStateNotice {
    pub pane: u64,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub supports_steering: bool,
    pub supports_fork: bool,
    pub supports_message_cut: bool,
    pub turn_active: bool,
    /// Opaque identity of the active turn. Absent on idle sessions and older hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub stopping: bool,
    /// True when the ACP session has closed and clients should clear cached state.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closed: bool,
    pub queue_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_permission_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_permission_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_permission_request: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub permission_options: Vec<AcpPermissionOptionInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<AcpSubagentInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rewindable_message_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rewind_targets: Vec<AcpRewindTarget>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_turn_guards_are_optional_on_both_sides() {
        let legacy: AcpSteerRequest =
            serde_json::from_str(r#"{"pane":7,"text":"help","delivery":"follow_up"}"#).unwrap();
        assert_eq!(legacy.expected_turn_id, None);
        let mut request = serde_json::to_value(legacy).unwrap();
        assert!(request.get("expected_turn_id").is_none());
        let notice: AcpStateNotice =
            serde_json::from_str(r#"{"pane":7,"turn_active":true}"#).unwrap();
        assert_eq!(notice.turn_id, None);
        assert!(
            serde_json::to_value(&notice)
                .unwrap()
                .get("turn_id")
                .is_none()
        );

        let active = AcpStateNotice {
            turn_id: Some("stream-2".into()),
            ..notice
        };
        request["delivery"] = "interrupt".into();
        request["expected_turn_id"] = serde_json::to_value(&active).unwrap()["turn_id"].clone();
        let guarded: AcpSteerRequest = serde_json::from_value(request).unwrap();
        assert_eq!(guarded.expected_turn_id.as_deref(), Some("stream-2"));
    }

    #[test]
    fn missing_and_unknown_fields_are_tolerated() {
        let a: ActionInfo = serde_json::from_str(r#"{"name":"x","later":1}"#).unwrap();
        assert_eq!(a.name, "x");
        assert_eq!(a.title(), "x");
        assert!(a.args.is_null());
        assert!(a.keywords.is_empty());
        let encoded = serde_json::to_string(&a).unwrap();
        assert!(!encoded.contains("args"));
        assert!(!encoded.contains("keywords"));
    }

    #[test]
    fn action_keywords_and_pick_extensions_round_trip() {
        let a = ActionInfo {
            name: "leaf.open".into(),
            title: "Open Document".into(),
            keywords: vec!["pdf".into(), "markdown".into()],
            ..Default::default()
        };
        let encoded = serde_json::to_value(&a).unwrap();
        assert_eq!(encoded["keywords"], serde_json::json!(["pdf", "markdown"]));
        assert_eq!(serde_json::from_value::<ActionInfo>(encoded).unwrap(), a);

        let p = Pick {
            title: "Open".into(),
            placeholder: "Filter or type path".into(),
            allow_other: true,
            items: vec![PickItem {
                id: serde_json::json!("open:/tmp/a.pdf"),
                title: "a.pdf".into(),
                detail: "42%".into(),
                search_text: "/tmp/a.pdf".into(),
            }],
        };
        let encoded = serde_json::to_value(&p).unwrap();
        assert_eq!(encoded["allow_other"], true);
        assert_eq!(encoded["items"][0]["search_text"], "/tmp/a.pdf");
        assert_eq!(serde_json::from_value::<Pick>(encoded).unwrap(), p);
    }

    #[test]
    fn ui_requests_are_tagged_by_kind() {
        let r = UiRequest::Pick {
            id: 3,
            pick: Pick {
                title: "Branch".into(),
                items: vec![PickItem {
                    title: "main".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["kind"], "pick");
        assert_eq!(v["id"], 3);
        assert_eq!(v["items"][0]["title"], "main");
        assert_eq!(serde_json::from_value::<UiRequest>(v).unwrap(), r);

        let open_req = UiRequest::Open {
            id: 9,
            open: Open {
                target: "https://example.com".into(),
                pane: Some(42),
                leaf: true,
                app: None,
            },
        };
        let ov = serde_json::to_value(&open_req).unwrap();
        assert_eq!(ov["kind"], "open");
        assert_eq!(ov["id"], 9);
        assert_eq!(ov["target"], "https://example.com");
        assert_eq!(ov["pane"], 42);
        assert_eq!(ov["leaf"], true);
        assert!(ov.get("app").is_none());
        assert_eq!(serde_json::from_value::<UiRequest>(ov).unwrap(), open_req);

        let app_open_req = UiRequest::Open {
            id: 10,
            open: Open {
                target: "file:///work/repo".into(),
                pane: Some(42),
                leaf: false,
                app: Some("zed".into()),
            },
        };
        let av = serde_json::to_value(&app_open_req).unwrap();
        assert_eq!(av["kind"], "open");
        assert_eq!(av["app"], "zed");
        assert_eq!(serde_json::from_value::<UiRequest>(av).unwrap(), app_open_req);
        assert!(method_blocks(method::UI_OPEN));
    }

    #[test]
    fn names_are_checked() {
        assert!(valid_action_name("git.sync"));
        assert!(valid_action_name("Open lazygit"));
        assert!(!valid_action_name(" x"));
        assert!(!valid_action_name(""));
        assert!(!valid_action_name("a/b"));
        assert!(valid_plugin_name("git-worktrees"));
        assert!(!valid_plugin_name("../x"));
        assert!(!valid_plugin_name("-x"));
    }

    #[test]
    fn browser_ui_requests_and_methods_block() {
        for m in [
            method::BROWSER_OPEN,
            method::BROWSER_NAVIGATE,
            method::BROWSER_RELOAD,
            method::BROWSER_CLOSE,
            method::BROWSER_LIST,
            method::BROWSER_SCREENSHOT,
            method::BROWSER_CONSOLE,
            method::BROWSER_NETWORK,
            method::BROWSER_EVAL,
            method::BROWSER_CLICK,
            method::BROWSER_WAIT,
        ] {
            assert!(method_blocks(m), "{m} should block");
        }
        let reqs = [
            UiRequest::BrowserOpen {
                id: 10,
                params: BrowserOpen {
                    url: "http://localhost:5173".into(),
                    id: Some("b1".into()),
                    pane: Some(4),
                    split: Some("right".into()),
                    reuse: true,
                    hide_address_bar: Some(true),
                    ..Default::default()
                },
            },
            UiRequest::BrowserOpen {
                id: 101,
                params: BrowserOpen {
                    url: "http://localhost:5173".into(),
                    hide_address_bar: Some(false),
                    ..Default::default()
                },
            },
            UiRequest::BrowserNavigate {
                id: 11,
                params: BrowserNavigate {
                    id: Some("b1".into()),
                    pane: None,
                    url: "https://example.com".into(),
                },
            },
            UiRequest::BrowserReload {
                id: 12,
                params: BrowserReload {
                    id: Some("b1".into()),
                    pane: None,
                    hard: true,
                },
            },
            UiRequest::BrowserClose {
                id: 13,
                params: BrowserTarget {
                    id: Some("b1".into()),
                    pane: None,
                },
            },
            UiRequest::BrowserList { id: 14 },
            UiRequest::BrowserScreenshot {
                id: 15,
                params: BrowserScreenshot {
                    id: Some("b1".into()),
                    pane: None,
                    selector: Some("#app".into()),
                    full_page: true,
                },
            },
            UiRequest::BrowserConsole {
                id: 16,
                params: BrowserConsole {
                    id: None,
                    pane: Some(4),
                    level: Some("error".into()),
                    limit: Some(50),
                    clear: true,
                },
            },
            UiRequest::BrowserNetwork {
                id: 17,
                params: BrowserNetwork {
                    id: None,
                    pane: Some(4),
                    status: Some("500".into()),
                    failed: true,
                    limit: Some(20),
                    clear: false,
                },
            },
            UiRequest::BrowserEval {
                id: 18,
                params: BrowserEval {
                    id: Some("b1".into()),
                    pane: None,
                    script: "document.title".into(),
                },
            },
            UiRequest::BrowserClick {
                id: 19,
                params: BrowserClick {
                    id: Some("b1".into()),
                    pane: None,
                    selector: "button.save".into(),
                    timeout_ms: Some(5000),
                },
            },
            UiRequest::BrowserWait {
                id: 20,
                params: BrowserWait {
                    id: Some("b1".into()),
                    pane: None,
                    selector: Some(".ready".into()),
                    visible: true,
                    text: None,
                    load: false,
                    url: None,
                    timeout_ms: Some(15000),
                },
            },
        ];
        for r in reqs {
            let v = serde_json::to_value(&r).unwrap();
            assert_eq!(serde_json::from_value::<UiRequest>(v).unwrap(), r);
        }
    }

    #[test]
    fn widget_methods_notices_and_capability_contract() {
        assert_eq!(crate::CAP_WIDGET_ACTIONS, "widget-actions");
        assert!(!crate::CAPABILITIES.contains(&crate::CAP_WIDGET_ACTIONS));

        assert!(!method_blocks(method::UI_BADGE_SET));
        assert!(!method_blocks(method::UI_BADGE_CLEAR));
        assert!(!method_blocks(method::UI_PANEL_SET));
        assert!(!method_blocks(method::UI_PANEL_CLEAR));
        assert!(!method_blocks(method::UI_WIDGETS_LIST));
        assert!(method_blocks(method::UI_PANEL_ACTION));
        assert!(method_blocks(method::ACP_START));
        assert!(method_blocks(method::ACP_STEER));
        assert!(method_blocks(method::ACP_REWIND));
        assert!(method_blocks(method::ACP_FORK));
        assert!(method_blocks(method::ACP_CLOSE));
        assert!(method_blocks(method::ACP_AGENTS));

        assert_eq!(notice::UI_WIDGETS_CHANGED, "ui.widgets_changed");
        assert_eq!(notice::UI_PANEL_ACTION, "ui.panel.action");
    }

    #[test]
    fn widget_forward_compat_and_defaults() {
        let snap: WidgetsSnapshot = serde_json::from_str(
            r#"{
                "seq": 7,
                "future_top": true,
                "badges": [
                    { "plugin": "plugin:demo", "id": "b1", "text": "Ready", "extra": 123 }
                ],
                "panels": [
                    {
                        "plugin": "plugin:demo",
                        "id": "p1",
                        "title": "Demo",
                        "nodes": [
                            { "kind": "future_chart", "points": [1, 2, 3] },
                            { "kind": "progress", "value": 0.5 },
                            { "kind": "text", "text": "hello" }
                        ]
                    }
                ]
            }"#,
        )
        .unwrap();

        assert_eq!(snap.seq, 7);
        assert_eq!(snap.badges.len(), 1);
        assert_eq!(snap.badges[0].tone, BadgeTone::Neutral);
        assert_eq!(snap.badges[0].target, BadgeTarget::Both);
        assert_eq!(snap.panels.len(), 1);
        assert_eq!(snap.panels[0].nodes[0], WidgetNode::Unknown);
        assert_eq!(
            snap.panels[0].nodes[1],
            WidgetNode::Progress {
                value: 0.5,
                max: 1.0,
                label: None,
                sublabel: None,
                style: ProgressStyle::Ring,
                tone: BadgeTone::Neutral,
            }
        );
        assert_eq!(
            snap.panels[0].nodes[2],
            WidgetNode::Text {
                text: "hello".into(),
                tone: BadgeTone::Neutral,
                style: TextStyle::Body,
                multiline: false,
            }
        );
    }

    #[test]
    fn widget_validation_accepts_valid_and_rejects_invalid_specs() {
        let valid_badge = BadgeSpec {
            id: "git.status_1-ok".into(),
            pane: Some(4),
            text: "main (+2)".into(),
            icon: Some("git-branch".into()),
            tone: BadgeTone::Accent,
            tooltip: Some("2 modified files".into()),
            target: BadgeTarget::Both,
            order: -1,
        };
        assert!(validate_badge_spec(&valid_badge).is_ok());

        for bad_id in ["", "bad space", "bad/slash", "bad:colon", &"a".repeat(65)] {
            let mut b = valid_badge.clone();
            b.id = bad_id.into();
            assert!(validate_badge_spec(&b).is_err(), "id {bad_id:?}");
        }
        for bad_icon in ["", "bad icon", "a/b", &"x".repeat(65)] {
            let mut b = valid_badge.clone();
            b.icon = Some(bad_icon.into());
            assert!(validate_badge_spec(&b).is_err(), "icon {bad_icon:?}");
        }
        let mut long_badge = valid_badge.clone();
        long_badge.text = "x".repeat(WIDGET_MAX_TITLE_BYTES + 1);
        assert!(validate_badge_spec(&long_badge).is_err());

        let mut bad_tooltip = valid_badge.clone();
        bad_tooltip.tooltip = Some("a".repeat(WIDGET_MAX_SHORT_TEXT_BYTES + 1));
        assert!(validate_badge_spec(&bad_tooltip).is_err());

        // Combining acute accent (valid scalar) is accepted, while bidi/control/line-sep are rejected.
        let mut accented = valid_badge.clone();
        accented.text = "Cafe\u{0301}".into();
        assert!(validate_badge_spec(&accented).is_ok());

        for bad_scalar in [
            "a\nb",
            "a\tb",
            "a\rb",
            "a\0b",
            "a\u{0007}b",
            "a\u{007F}b",
            "a\u{0085}b",
            "a\u{2028}b",
            "a\u{2029}b",
            "a\u{202E}b",
            "a\u{2066}b",
            "a\u{061C}b",
            "a\u{200E}b",
            "a\u{200F}b",
        ] {
            let mut b = valid_badge.clone();
            b.text = bad_scalar.into();
            assert!(
                validate_badge_spec(&b).is_err(),
                "single-line should reject {bad_scalar:?}"
            );
        }

        // Valid panel with multiline \n and \t, depth 6, and button args within bounds.
        let mut deep_leaf = WidgetNode::Text {
            text: "leaf".into(),
            tone: BadgeTone::Neutral,
            style: TextStyle::Body,
            multiline: false,
        };
        for _ in 0..(WIDGET_MAX_DEPTH - 1) {
            deep_leaf = WidgetNode::Section {
                title: None,
                children: vec![deep_leaf],
            };
        }
        let ok_panel = PanelSpec {
            id: "pulse".into(),
            pane: Some(1),
            title: "Workspace Pulse".into(),
            icon: Some("waveform.path.ecg".into()),
            order: 0,
            nodes: vec![
                deep_leaf.clone(),
                WidgetNode::Markdown {
                    text: "Line 1\n\tIndented line 2".into(),
                },
                WidgetNode::Text {
                    text: "Multi\n\tline".into(),
                    tone: BadgeTone::Neutral,
                    style: TextStyle::Mono,
                    multiline: true,
                },
                WidgetNode::Button {
                    id: "btn-1".into(),
                    label: "Run".into(),
                    icon: Some("play.fill".into()),
                    style: ButtonStyle::Primary,
                    disabled: false,
                    action: Some("todo.add".into()),
                    args: Some(serde_json::json!({ "text": "x" })),
                },
            ],
        };
        assert!(validate_panel_spec(&ok_panel).is_ok());

        // Depth 7 rejected.
        let too_deep = PanelSpec {
            id: "deep".into(),
            title: "Too Deep".into(),
            nodes: vec![WidgetNode::Row {
                children: vec![deep_leaf],
            }],
            ..Default::default()
        };
        assert!(validate_panel_spec(&too_deep).is_err());

        // Multiline rejects \r, \0, bidi, U+2028.
        for bad_multi in ["a\rb", "a\0b", "a\u{2028}b", "a\u{202E}b", "a\u{061C}b"] {
            let p = PanelSpec {
                id: "bad-md".into(),
                title: "MD".into(),
                nodes: vec![WidgetNode::Markdown {
                    text: bad_multi.into(),
                }],
                ..Default::default()
            };
            assert!(
                validate_panel_spec(&p).is_err(),
                "multiline should reject {bad_multi:?}"
            );
        }

        // Duplicate button id rejected.
        let dup_btn = PanelSpec {
            id: "dup".into(),
            title: "Dup".into(),
            nodes: vec![
                WidgetNode::Button {
                    id: "same".into(),
                    label: "One".into(),
                    icon: None,
                    style: ButtonStyle::Secondary,
                    disabled: false,
                    action: None,
                    args: None,
                },
                WidgetNode::Section {
                    title: None,
                    children: vec![WidgetNode::Button {
                        id: "same".into(),
                        label: "Two".into(),
                        icon: None,
                        style: ButtonStyle::Secondary,
                        disabled: false,
                        action: None,
                        args: None,
                    }],
                },
            ],
            ..Default::default()
        };
        assert!(validate_panel_spec(&dup_btn).is_err());

        // Progress invalid values rejected.
        for (value, max) in [
            (-0.1, 1.0),
            (f64::NAN, 1.0),
            (f64::INFINITY, 1.0),
            (0.5, 0.0),
            (0.5, -1.0),
            (0.5, f64::NAN),
            (0.5, f64::INFINITY),
        ] {
            let p = PanelSpec {
                id: "prog".into(),
                title: "Prog".into(),
                nodes: vec![WidgetNode::Progress {
                    value,
                    max,
                    label: None,
                    sublabel: None,
                    style: ProgressStyle::Bar,
                    tone: BadgeTone::Neutral,
                }],
                ..Default::default()
            };
            assert!(
                validate_panel_spec(&p).is_err(),
                "progress ({value}, {max}) should fail"
            );
        }

        // Node count bound (including list items): 1 List + 64 items + 63 Text = 128 ok; +1 fails.
        let items: Vec<ListItem> = (0..WIDGET_MAX_LIST_ITEMS)
            .map(|i| ListItem {
                title: format!("item-{i}"),
                ..Default::default()
            })
            .collect();
        let mut nodes = vec![WidgetNode::List {
            title: None,
            items: items.clone(),
            empty_text: None,
        }];
        for i in 0..63 {
            nodes.push(WidgetNode::Text {
                text: format!("t{i}"),
                tone: BadgeTone::Neutral,
                style: TextStyle::Body,
                multiline: false,
            });
        }
        let exact_128 = PanelSpec {
            id: "n128".into(),
            title: "128".into(),
            nodes: nodes.clone(),
            ..Default::default()
        };
        assert!(validate_panel_spec(&exact_128).is_ok());
        nodes.push(WidgetNode::Text {
            text: "over".into(),
            tone: BadgeTone::Neutral,
            style: TextStyle::Body,
            multiline: false,
        });
        let over_128 = PanelSpec {
            id: "n129".into(),
            title: "129".into(),
            nodes,
            ..Default::default()
        };
        assert!(validate_panel_spec(&over_128).is_err());

        // List > 64 items rejected.
        let mut items_65 = items;
        items_65.push(ListItem {
            title: "extra".into(),
            ..Default::default()
        });
        let over_list = PanelSpec {
            id: "list65".into(),
            title: "65".into(),
            nodes: vec![WidgetNode::List {
                title: None,
                items: items_65,
                empty_text: None,
            }],
            ..Default::default()
        };
        assert!(validate_panel_spec(&over_list).is_err());

        // Unknown node kind rejected on validate_panel_spec.
        let unknown_panel = PanelSpec {
            id: "unk".into(),
            title: "Unk".into(),
            nodes: vec![WidgetNode::Unknown],
            ..Default::default()
        };
        assert!(validate_panel_spec(&unknown_panel).is_err());

        // Button args > 4096 bytes rejected.
        let big_args = PanelSpec {
            id: "args".into(),
            title: "Args".into(),
            nodes: vec![WidgetNode::Button {
                id: "b".into(),
                label: "Go".into(),
                icon: None,
                style: ButtonStyle::Primary,
                disabled: false,
                action: None,
                args: Some(serde_json::json!({ "blob": "a".repeat(WIDGET_MAX_ACTION_ARGS_BYTES) })),
            }],
            ..Default::default()
        };
        assert!(validate_panel_spec(&big_args).is_err());

        // URL validator.
        assert_eq!(
            validate_widget_url("HTTPS://example.com/docs").unwrap(),
            "https://example.com/docs"
        );
        for bad_url in [
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "file:///etc/passwd",
            "https://user:pass@example.com/",
            "https://example.com/%E2%80%AE",
        ] {
            assert!(validate_widget_url(bad_url).is_err(), "{bad_url}");
        }

        // PanelActionInvoke validation.
        assert!(
            validate_panel_action_invoke(&PanelActionInvoke {
                plugin: "plugin:workspace-pulse".into(),
                panel_id: "pulse".into(),
                button_id: "btn-1".into(),
                pane: Some(4),
            })
            .is_ok()
        );
        assert!(
            validate_panel_action_invoke(&PanelActionInvoke {
                plugin: "".into(),
                panel_id: "pulse".into(),
                button_id: "btn-1".into(),
                pane: None,
            })
            .is_err()
        );
    }

    #[test]
    fn flow_card_validation_bounds_urls_and_sanitization() {
        let valid = FlowCardSpec {
            v: FLOW_APC_VERSION,
            id: Some("build-1".into()),
            title: Some("Build Summary".into()),
            icon: Some("hammer.fill".into()),
            nodes: vec![
                WidgetNode::Markdown {
                    text: "See [docs](https://example.com/docs) for details.".into(),
                },
                WidgetNode::Table {
                    id: None,
                    columns: vec![TableColumn {
                        id: "c1".into(),
                        label: "Key".into(),
                        align: TableAlign::Left,
                        width_weight: None,
                    }],
                    rows: vec![TableRow {
                        id: None,
                        cells: vec!["ok".into()],
                        tone: BadgeTone::Success,
                    }],
                    empty_text: None,
                    selectable: false,
                    selected_row: None,
                },
            ],
        };
        let raw = serde_json::to_vec(&valid).unwrap();
        let (parsed, nodes_json, canonical) = parse_and_validate_flow_card(&raw).unwrap();
        assert_eq!(parsed, valid);
        assert!(nodes_json.starts_with('['));
        assert!(canonical.len() <= FLOW_MAX_APC_BYTES);

        // Wrong version rejected.
        let mut bad_v = valid.clone();
        bad_v.v = 2;
        assert!(validate_flow_card_spec(&bad_v).is_err());

        // Empty nodes rejected.
        let mut empty = valid.clone();
        empty.nodes.clear();
        assert!(validate_flow_card_spec(&empty).is_err());

        // Raw JSON size limit: exact limit succeeds, +1 byte fails with raw-size error.
        let mut padded_ok = raw.clone();
        padded_ok.resize(FLOW_MAX_APC_BYTES, b' ');
        assert!(parse_and_validate_flow_card(&padded_ok).is_ok());
        padded_ok.push(b' ');
        let huge_err = parse_and_validate_flow_card(&padded_ok).unwrap_err();
        assert!(
            huge_err.contains("exceeds maximum"),
            "unexpected size-limit error: {huge_err}"
        );

        // Non-http/https markdown links rejected.
        for bad_md in [
            "[click](javascript:alert(1))",
            "[x](data:text/html,<script>)",
            "[f](file:///etc/passwd)",
            "<javascript:alert(1)>",
            "<file:///etc/passwd>",
        ] {
            let card = FlowCardSpec {
                v: FLOW_APC_VERSION,
                nodes: vec![WidgetNode::Markdown {
                    text: bad_md.into(),
                }],
                ..Default::default()
            };
            assert!(validate_flow_card_spec(&card).is_err(), "should reject {bad_md}");
        }

        // Forbidden bidi/control scalars rejected.
        let bidi_card = FlowCardSpec {
            v: FLOW_APC_VERSION,
            title: Some("ok\u{202E}evil".into()),
            nodes: vec![WidgetNode::Text {
                text: "hi".into(),
                tone: BadgeTone::Neutral,
                style: TextStyle::Body,
                multiline: false,
            }],
            ..Default::default()
        };
        assert!(validate_flow_card_spec(&bidi_card).is_err());

        // sanitize_widget_string strips forbidden scalars and preserves UTF-8 boundaries.
        assert_eq!(
            sanitize_widget_string("a\u{202E}b\u{0007}c\nline2", 64, false),
            "abc line2"
        );
        assert_eq!(
            sanitize_widget_string("a\r\n\tb\u{2028}c", 64, true),
            "a\n\tbc"
        );
        assert_eq!(sanitize_widget_string("ééé", 4, false), "éé");

        // Duplicate interactive IDs rejected.
        let dup_btn = FlowCardSpec {
            v: FLOW_APC_VERSION,
            nodes: vec![
                WidgetNode::Button {
                    id: "dup".into(),
                    label: "A".into(),
                    icon: None,
                    style: ButtonStyle::Secondary,
                    disabled: false,
                    action: None,
                    args: None,
                },
                WidgetNode::Button {
                    id: "dup".into(),
                    label: "B".into(),
                    icon: None,
                    style: ButtonStyle::Secondary,
                    disabled: false,
                    action: None,
                    args: None,
                },
            ],
            ..Default::default()
        };
        assert!(validate_flow_card_spec(&dup_btn).is_err());

        // Depth > WIDGET_MAX_DEPTH (6) rejected.
        let mut deep = WidgetNode::Text {
            text: "leaf".into(),
            tone: BadgeTone::Neutral,
            style: TextStyle::Body,
            multiline: false,
        };
        for _ in 0..WIDGET_MAX_DEPTH {
            deep = WidgetNode::Section {
                title: None,
                children: vec![deep],
            };
        }
        assert!(validate_flow_card_spec(&FlowCardSpec {
            v: FLOW_APC_VERSION,
            nodes: vec![deep],
            ..Default::default()
        }).is_err());

        // Node count > FLOW_MAX_NODES (128) rejected.
        let too_many = (0..=FLOW_MAX_NODES)
            .map(|i| WidgetNode::Text {
                text: format!("n{i}"),
                tone: BadgeTone::Neutral,
                style: TextStyle::Body,
                multiline: false,
            })
            .collect();
        assert!(validate_flow_card_spec(&FlowCardSpec {
            v: FLOW_APC_VERSION,
            nodes: too_many,
            ..Default::default()
        }).is_err());

        // Existing widget policy allows ZWJ (e.g. family emoji) in plugin badges/panels.
        let zwj_badge = BadgeSpec {
            id: "family".into(),
            text: "ok 👨‍👩‍👧".into(),
            tone: BadgeTone::Neutral,
            icon: None,
            tooltip: None,
            ..Default::default()
        };
        assert!(validate_badge_spec(&zwj_badge).is_ok());
        assert!(!is_forbidden_widget_scalar('\u{200D}', false));
        assert!(is_forbidden_flow_scalar('\u{200D}', false));

        // Unicode Cf format scalars rejected in flow text fields and Button args leaves/keys.
        for bad_ch in ['\u{0600}', '\u{200B}', '\u{FEFF}', '\u{E0001}', '\u{E0041}'] {
            assert!(is_forbidden_flow_scalar(bad_ch, false));
            assert!(is_forbidden_flow_scalar(bad_ch, true));
            let card = FlowCardSpec {
                v: FLOW_APC_VERSION,
                title: Some(format!("a{bad_ch}b")),
                nodes: vec![WidgetNode::Text {
                    text: "ok".into(),
                    tone: BadgeTone::Neutral,
                    style: TextStyle::Body,
                    multiline: false,
                }],
                ..Default::default()
            };
            assert!(validate_flow_card_spec(&card).is_err());

            let btn_args = FlowCardSpec {
                v: FLOW_APC_VERSION,
                nodes: vec![WidgetNode::Button {
                    id: "b1".into(),
                    label: "Go".into(),
                    icon: None,
                    style: ButtonStyle::Secondary,
                    disabled: false,
                    action: None,
                    args: Some(serde_json::json!({ "nested": [format!("x{bad_ch}y")] })),
                }],
                ..Default::default()
            };
            assert!(validate_flow_card_spec(&btn_args).is_err());
        }

        // Button args rejecting raw control characters as well.
        let btn_ctrl = FlowCardSpec {
            v: FLOW_APC_VERSION,
            nodes: vec![WidgetNode::Button {
                id: "b2".into(),
                label: "Go".into(),
                icon: None,
                style: ButtonStyle::Secondary,
                disabled: false,
                action: None,
                args: Some(serde_json::json!({ "k": "a\x1bb" })),
            }],
            ..Default::default()
        };
        assert!(validate_flow_card_spec(&btn_ctrl).is_err());

        // Markdown URL bypass forms rejected (unclosed backtick, fenced code block, cross-line
        // link, nested brackets, whitespace inside URL).
        for bypass_md in [
            "`[click](javascript:alert(1))",
            "`open line\n[click](javascript:alert(1))",
            "```\n[click](javascript:alert(1))\n```",
            "[click\n](javascript:alert(1))",
            "[click](javascript:\nalert(1))",
            "[click](javascript:alert(\n1))",
            "[[ok](javascript:alert(1))](https://example.com)",
            "[click](https://example.com)[x](data:text/html,hi)",
            "`items[i](value)` and [evil](javascript:alert(1))",
            "[bad](https://exa mple.com)",
            "```\n<javascript:alert(1)>\n```",
            "`<data:text/plain,evil>",
        ] {
            let card = FlowCardSpec {
                v: FLOW_APC_VERSION,
                nodes: vec![WidgetNode::Markdown {
                    text: bypass_md.into(),
                }],
                ..Default::default()
            };
            assert!(
                validate_flow_card_spec(&card).is_err(),
                "should reject markdown bypass: {bypass_md:?}"
            );
        }

        // Inert code examples with link-like text and valid cross-line/http URLs remain accepted.
        for ok_md_text in [
            "See [the\n  docs](https://example.com/guide) and <https://example.org>",
            "Use `items[i](value)` and [docs](https://example.com)",
            "Example `[safe](javascript:alert(1))` in code",
            "Multi-line `foo\n[safe](javascript:alert(1)) bar` code span",
            "Padded [docs]( https://example.com/a ) and [tab](\thttps://example.com/b\t)",
        ] {
            let ok_md = FlowCardSpec {
                v: FLOW_APC_VERSION,
                nodes: vec![WidgetNode::Markdown {
                    text: ok_md_text.into(),
                }],
                ..Default::default()
            };
            assert!(
                validate_flow_card_spec(&ok_md).is_ok(),
                "should accept valid markdown: {ok_md_text:?}"
            );
        }
    }
}
