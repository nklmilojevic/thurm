//! The extension API ([`thurm_proto::ext`]): actions, key bindings, events and the services
//! plugins use (panes, the UI, running programs). Every caller is a [`Client`]: an app or the
//! CLI on the socket, or a plugin the daemon runs, through a client of its own.

pub mod blocks;
pub mod lenses;
pub mod registry;
pub mod widgets;

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use thurm_proto::ext::{self, method, notice};
use thurm_proto::{
    CreatePane, Event, PaneId, PaneInfo, PortEntry, Request, Response, ServerMessage,
};

use super::{Client, Daemon};
use crate::user_exec;
use registry::{Provider, Registry};

const PORTS_CHANGED: &str = "ports_changed";
const FORWARD_OPENED: &str = "forward_opened";
const FORWARD_CLOSED: &str = "forward_closed";

/// How deep actions may run one another.
const MAX_DEPTH: u32 = 16;

/// How long a provider has to carry out an action, and the user to answer a picker.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Maximum byte length of a `ui.open` target URL or path.
const MAX_OPEN_TARGET_BYTES: usize = 8192;

/// A question to a client: who was asked, how deep an action it is (0 for one to the user),
/// whether it is a port-forward request, and where the answer goes.
struct Pending {
    to: u64,
    depth: u32,
    is_forward: bool,
    /// Client that initiated the root action invocation (so UI prompts and pane placement
    /// triggered while executing an action route back to the calling remote or local UI).
    origin_client: Option<u64>,
    tx: Sender<ext::Reply>,
}

#[derive(Clone, Default)]
struct ForwardHolder {
    desktop: bool,
    forwards: Vec<ext::ForwardInfo>,
}

fn pick_forwarding_app(forwards: &HashMap<u64, ForwardHolder>) -> Option<u64> {
    forwards
        .iter()
        .min_by_key(|&(&id, holder)| (!holder.desktop, id))
        .map(|(&id, _)| id)
}

/// The extension API's state in the daemon.
#[derive(Default)]
pub struct Ext {
    registry: Mutex<Registry>,
    widgets: Mutex<widgets::WidgetRegistry>,
    blocks: Mutex<blocks::BlockRegistry>,
    /// Held across registry mutation and notice enqueueing for block lifecycle changes so close
    /// and reopen notices for a reused ID stay strictly ordered. Never held during disk I/O.
    blocks_lifecycle_lock: Mutex<()>,
    blocks_save_lock: Mutex<()>,
    lenses: Mutex<lenses::LensRegistry>,
    /// Serializes lens cache mutations with `LENS_UPDATED` / `LENS_CLEARED` broadcasts so a
    /// stale update can never follow a pane close or clear. Acquired BEFORE `lenses`.
    lenses_notice_lock: Mutex<()>,
    /// Questions sent to clients (an action to carry out, a picker to show), by id: the asked
    /// client and where its answer goes.
    pending: Mutex<HashMap<u64, Pending>>,
    next: AtomicU64,
    /// Every app that forwards (by client), with whether it is a desktop app and the forwards it
    /// reported last ([`method::FORWARDS_REPORT`]). Desktop apps always outrank mobile clients;
    /// plugins see only the active holder's forwards (see [`Daemon::forwarding_app`]).
    forwards: Mutex<HashMap<u64, ForwardHolder>>,
    /// Held from a change of `forwards` until its `forward_opened` and `forward_closed` are
    /// sent (a report, an app gone): plugins hear the changes in the order they were made.
    /// Taken before any other of these locks.
    forward_events: Mutex<()>,
    /// The remote hosts' port lists each app relayed last ([`method::PORTS_REPORT`]), by
    /// client, host and pane: what a new subscriber is told first. Taken before `forwards`,
    /// whose first app is the one whose lists plugins hear.
    remote_ports: Mutex<HashMap<u64, RemoteLists>>,
    /// Subscribers to `ports_changed` waiting for the look that sends them their first lists:
    /// until it is done, they hear none of the watch's changes (a look under way when they
    /// subscribed may have a change they would take for a server just started). With each,
    /// whether that look left it out (it had unsubscribed meanwhile): back by the time the
    /// look is done, it is queued again.
    ports_joining: Mutex<HashMap<u64, bool>>,
}

impl Ext {
    pub(super) fn new(state_dir: &Path) -> Self {
        Self {
            blocks: Mutex::new(blocks::BlockRegistry::load_from_dir(state_dir)),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn lock_lenses_notice_for_test(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.lenses_notice_lock.lock()
    }
}

/// A remote host's panes' lists: by host and pane, the ports and whether they are complete.
type RemoteLists = std::collections::BTreeMap<(String, u64), RemoteList>;

/// A remote pane's list as its app reported it last.
#[derive(Clone, PartialEq)]
struct RemoteList {
    ports: Vec<PortEntry>,
    complete: bool,
    /// Its host's daemon sent it as running already (`initial`), not as a change.
    initial: bool,
}

/// `ports_changed` as plugins hear it: of pane `id`, with `initial` when it was sent as running
/// already. A local pane adds `pane` (its info), a remote one `host`.
fn ports_changed(id: u64, ports: &[PortEntry], complete: bool, initial: bool) -> Value {
    let mut payload =
        json!({ "event": PORTS_CHANGED, "id": id, "ports": ports, "complete": complete });
    if initial {
        payload["initial"] = true.into();
    }
    payload
}

impl RemoteList {
    /// Listens on nothing, for sure (an empty, complete list).
    fn is_known_empty(&self) -> bool {
        self.ports.is_empty() && self.complete
    }
}

/// `ports_changed` of remote `host`'s `pane`; `initial` as given (what its daemon said, or that
/// a new subscriber hears it as running already).
fn remote_payload(host: &str, pane: u64, list: &RemoteList, initial: bool) -> Value {
    let mut payload = ports_changed(pane, &list.ports, list.complete, initial);
    payload["host"] = host.into();
    payload
}

pub use thurm_proto::ext::method_blocks as blocks;

/// What a tailnet caller may ask of the extension API: reading action/plugin lists, plus
/// `actions.run`, `ui.reply`, interactive block methods (`blocks.open`, `blocks.close`,
/// `blocks.event`, `blocks.key`), and ACP controls when opted into
/// [`thurm_proto::CAP_REMOTE_EXT_UI`] or [`thurm_proto::CAP_MOBILE_EXT_UI`], and
/// `forwards.report` / `ports.report` when opted into [`thurm_proto::CAP_MOBILE_EXT_FORWARDS`].
/// Running arbitrary programs (`exec`, `script.run`), registering actions/keys, defining/rendering
/// blocks, hearing events and managing plugins remain for this machine's own clients and its
/// plugins.
fn over_tailnet(client: &Client, method: &str) -> bool {
    match method {
        method::ACTIONS_LIST
        | method::PLUGINS_LIST
        | method::UI_WIDGETS_LIST
        | method::ACP_AGENTS => true,
        method::ACP_STATE => client_can_read_acp_state(client),
        method::BLOCKS_TYPES | method::BLOCKS_LIST | method::LENSES_LIST | method::LENSES_GET => {
            !client.is_share_or_pending()
        }
        method::BLOCKS_OPEN | method::BLOCKS_CLOSE | method::BLOCKS_EVENT | method::BLOCKS_KEY => {
            !client.is_share_or_pending()
                && (client.remote_ext_ui.load(Ordering::Relaxed)
                    || client.mobile_ext_ui.load(Ordering::Relaxed))
        }
        method::ACTIONS_RUN
        | method::UI_REPLY
        | method::ACP_STEER
        | method::ACP_PERMISSION
        | method::ACP_CANCEL => {
            client.remote_ext_ui.load(Ordering::Relaxed)
                || client.mobile_ext_ui.load(Ordering::Relaxed)
        }
        method::UI_PANEL_ACTION => {
            client.remote_ext_ui.load(Ordering::Relaxed)
                || client.mobile_ext_ui.load(Ordering::Relaxed)
                || client.widget_actions.load(Ordering::Relaxed)
        }
        method::FORWARDS_REPORT | method::PORTS_REPORT => {
            client.mobile_ext_forwards.load(Ordering::Relaxed)
        }
        _ => false,
    }
}

/// A remote caller (Tailscale gateway or WireGuard listener), rather than a local machine process.
fn client_is_remote(client: &Client) -> bool {
    client.principal.lock().as_ref().is_some_and(|p| {
        matches!(
            p.kind,
            thurm_proto::PrincipalKind::Tailscale
                | thurm_proto::PrincipalKind::WireGuard
                | thurm_proto::PrincipalKind::Iroh
        )
    })
}

fn client_can_invoke_panel_action(client: &Client) -> bool {
    client.ext_ui.load(Ordering::Relaxed)
        || client.remote_ext_ui.load(Ordering::Relaxed)
        || client.mobile_ext_ui.load(Ordering::Relaxed)
        || client.widget_actions.load(Ordering::Relaxed)
        || (!client.mobile.load(Ordering::Relaxed)
            && !client.passive_ui.load(Ordering::Relaxed)
            && client.is_verified_local_peer())
}

fn is_isolated_web_or_mobile(c: &Client) -> bool {
    !c.ext_ui.load(Ordering::Relaxed)
        && !c.remote_ext_ui.load(Ordering::Relaxed)
        && (c.mobile_ext_ui.load(Ordering::Relaxed)
            || c.mobile.load(Ordering::Relaxed)
            || c.widget_actions.load(Ordering::Relaxed))
}

fn client_can_read_acp_state(client: &Client) -> bool {
    Daemon::client_receives_acp_notices(client)
        && (client.is_verified_local_peer() || client_is_remote(client))
}

fn client_can_manage_acp(client: &Client) -> bool {
    client.is_verified_local_peer()
        && !client.mobile.load(Ordering::Relaxed)
        && !client.mobile_ext_ui.load(Ordering::Relaxed)
        && !client.remote_ext_ui.load(Ordering::Relaxed)
        && !client.passive_ui.load(Ordering::Relaxed)
        && !client.widget_actions.load(Ordering::Relaxed)
}

fn client_can_control_acp(client: &Client) -> bool {
    if client.is_share_or_pending() {
        return false;
    }
    if client_is_remote(client) {
        return client.remote_ext_ui.load(Ordering::Relaxed)
            || client.mobile_ext_ui.load(Ordering::Relaxed);
    }
    client.is_verified_local_peer()
        && !client.passive_ui.load(Ordering::Relaxed)
        && !is_non_promptable_web_or_mobile(client)
}

fn is_remote_or_mobile_ui_client(client: &Client) -> bool {
    client_is_remote(client)
        || client.remote_ext_ui.load(Ordering::Relaxed)
        || client.mobile_ext_ui.load(Ordering::Relaxed)
}

fn client_receives_blocks_notice(client: &Client) -> bool {
    !client.gone.load(Ordering::Relaxed)
        && !client.is_share_or_pending()
        && (client.ext.load(Ordering::Relaxed)
            || client.ext_ui.load(Ordering::Relaxed)
            || client.remote_ext_ui.load(Ordering::Relaxed)
            || client.mobile_ext_ui.load(Ordering::Relaxed)
            || client.widget_actions.load(Ordering::Relaxed))
}

fn client_can_interact_with_blocks(client: &Client) -> bool {
    if client.is_share_or_pending() {
        return false;
    }
    if client_is_remote(client) {
        return client.remote_ext_ui.load(Ordering::Relaxed)
            || client.mobile_ext_ui.load(Ordering::Relaxed);
    }
    // In-process Lua plugins run with `client.plugin = Some(_)` and no socket principal.
    if client.plugin.lock().is_some() {
        return true;
    }
    client.is_verified_local_peer()
        && (client.remote_ext_ui.load(Ordering::Relaxed)
            || client.mobile_ext_ui.load(Ordering::Relaxed)
            || (!client.passive_ui.load(Ordering::Relaxed)
                && !is_non_promptable_web_or_mobile(client)))
}

fn is_non_promptable_web_or_mobile(c: &Client) -> bool {
    (c.mobile.load(Ordering::Relaxed) || c.widget_actions.load(Ordering::Relaxed))
        && !c.ext_ui.load(Ordering::Relaxed)
        && !c.remote_ext_ui.load(Ordering::Relaxed)
        && !c.mobile_ext_ui.load(Ordering::Relaxed)
}

/// `key` of `v` as an unsigned integer (an id): none when absent or null, refused when it is
/// anything else (`-1`, `"3"`), rather than taken for none.
fn opt_u64(v: &Value, key: &str) -> Result<Option<u64>, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(x) => x
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("bad {key:?}: {x} is not an id")),
    }
}

/// `key` of `v` as a boolean: none when absent or null, refused when it is anything else.
fn opt_bool(v: &Value, key: &str) -> Result<Option<bool>, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(x) => x
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("bad {key:?}: {x} is not true or false")),
    }
}

/// The remote lists `app` relayed, as `ports_changed` payloads of servers running already (for
/// a subscriber that just came: whatever they were, they run now).
fn remote_lists(all: &HashMap<u64, RemoteLists>, app: Option<u64>) -> Vec<Value> {
    app.and_then(|a| all.get(&a))
        .into_iter()
        .flatten()
        .map(|((host, pane), list)| remote_payload(host, *pane, list, true))
        .collect()
}

/// Refuses `method` unless `client` is an app that opens forwards.
fn only_the_app(client: &Client, method: &str) -> Result<(), String> {
    if client.ext_forwards.load(Ordering::Relaxed)
        || client.mobile_ext_forwards.load(Ordering::Relaxed)
    {
        Ok(())
    } else {
        Err(format!("{method} is only for the Thurm app"))
    }
}

fn params<T: DeserializeOwned + Default>(v: Value) -> Result<T, String> {
    if v.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value(v).map_err(|e| format!("bad parameters: {e}"))
}

fn names(v: &Value) -> Vec<String> {
    v.get("names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|n| n.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn str_param<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing {key:?}"))
}

enum OriginUi {
    Target(Arc<Client>),
    Unsupported,
    None,
}

impl Daemon {
    /// Non-spoofable, collision-free plugin identifier for declarative widgets:
    /// named daemon plugins use `plugin:<name>`; non-plugin callers get `#<client.id>` appended.
    fn widget_plugin_id(&self, client: &Client) -> String {
        if let Some(p) = client.plugin.lock().as_ref() {
            return format!("plugin:{p}");
        }
        let raw = self.ext_source(client);
        let sanitized: String = raw
            .chars()
            .map(|c| {
                if ext::is_forbidden_widget_scalar(c, false) {
                    '?'
                } else {
                    c
                }
            })
            .collect();
        let suffix = format!("#{}", client.id);
        let max_prefix = 128usize.saturating_sub(suffix.len());
        let mut prefix_end = sanitized.len().min(max_prefix);
        while prefix_end > 0 && !sanitized.is_char_boundary(prefix_end) {
            prefix_end -= 1;
        }
        format!("{}{}", &sanitized[..prefix_end], suffix)
    }

    /// Non-spoofable scope for full-pane plugin blocks and whether its state persists to disk.
    ///
    /// Named daemon plugins use `("plugin:<name>", true)`. One-shot scripts (`run_script` sets
    /// `client.plugin = Some("script")` while `Instance.plugin == None`) and non-plugin callers
    /// get collision-free ephemeral instance scopes that never persist or restore from
    /// `blocks.json`.
    fn block_plugin_scope(&self, client: &Client) -> (String, bool) {
        if client.is_script.load(Ordering::Relaxed) {
            return (format!("script#{}", client.id), false);
        }
        if let Some(p) = client.plugin.lock().as_ref() {
            return (format!("plugin:{p}"), true);
        }
        (self.widget_plugin_id(client), false)
    }

    fn block_close_caller_plugin(&self, client: &Client) -> Option<String> {
        if client.is_script.load(Ordering::Relaxed) {
            return Some(format!("script#{}", client.id));
        }
        client.plugin.lock().as_ref().map(|p| format!("plugin:{p}"))
    }

    /// What `client` is called as the source of its actions and in logs: `plugin:<name>` for a
    /// plugin, else the name it gave (`app`, `cli`).
    pub(super) fn ext_source(&self, client: &Client) -> String {
        if let Some(p) = client.plugin.lock().as_ref() {
            return format!("plugin:{p}");
        }
        let name = client.name.lock().clone();
        if name.is_empty() {
            format!("client:{}", client.id)
        } else {
            name
        }
    }

    fn check_ext_access(client: &Client, method: &str) -> Result<(), String> {
        if client.gone.load(Ordering::SeqCst) {
            return Err("this client was disconnected".into());
        }
        if client_is_remote(client) && !over_tailnet(client, method) {
            if method == method::ACP_STATE {
                return Err("acp.state is not permitted for this client".into());
            }
            return Err(format!(
                "{method} is for this machine's own clients, not over the tailnet or WireGuard"
            ));
        }
        Ok(())
    }

    /// Socket callers may defer only the reply. Keep the permission checks
    /// and parameter decoding identical to synchronous extension calls.
    pub(super) fn submit_ext_steer(
        self: &Arc<Self>,
        client: &Arc<Client>,
        value: Value,
    ) -> Result<crate::acp::SteerSubmission, String> {
        Self::check_ext_access(client, method::ACP_STEER)?;
        if !client_can_control_acp(client) {
            return Err("acp.steer is not permitted for this client".into());
        }
        self.acp.submit_steer(self, params(value)?)
    }

    /// Answers one method of the extension API for `client`.
    pub fn ext_call(
        self: &Arc<Self>,
        client: &Arc<Client>,
        method: &str,
        params_json: Value,
    ) -> Result<Value, String> {
        let p = params_json;
        if method == method::ACP_STEER {
            let response = self.submit_ext_steer(client, p)?.finish()?;
            return serde_json::to_value(response).map_err(|e| e.to_string());
        }
        Self::check_ext_access(client, method)?;
        match method {
            method::REQUEST => {
                let invocation = opt_u64(&p, "invocation")?;
                let req: Request =
                    serde_json::from_value(p.get("request").cloned().ok_or("missing \"request\"")?)
                        .map_err(|e| format!("bad request: {e}"))?;
                if matches!(
                    req,
                    Request::Hello { .. }
                        | Request::Ext { .. }
                        | Request::GetPolicyAudit(_)
                        | Request::ClearPolicyAudit
                        | Request::AgentHookWithDecision { .. }
                        | Request::ExportReplay { .. }
                        | Request::RetiredManagedChat { .. }
                        | Request::RetiredAgentHistory { .. }
                        | Request::LaunchAgentPane {
                            mode: thurm_proto::AgentLaunchMode::FullAccess,
                            ..
                        }
                ) {
                    return Err("not through `request`".into());
                }
                if let Request::SetSetting { ref key, .. } = req
                    && super::dispatch::is_protected_agent_setting_key(key)
                {
                    return Err(
                        "agents.policy and reserved legacy managed chat settings cannot be modified by extensions".into(),
                    );
                }
                // Clipboard requests carry up to 32 MiB, which JSON would make many times that,
                // past the daemon's bound on clipboard data: sent as themselves.
                if req.carries_clipboard() || matches!(req, Request::ClipboardReadChunk { .. }) {
                    return Err(
                        "not through `request`: send clipboard requests as requests of their own"
                            .into(),
                    );
                }
                let resp = if let Request::Ui(mut cmd) = req {
                    super::dispatch::validate_browser_ui_cmd(&mut cmd)?;
                    let origin = self
                        .ext_origin_client(client, invocation)
                        .filter(|c| !c.gone.load(Ordering::Relaxed));
                    if let Some(remote_app) = origin
                        .as_ref()
                        .filter(|c| c.remote_ext_ui.load(Ordering::Relaxed))
                    {
                        if matches!(cmd, thurm_proto::UiCommand::OpenLayout { .. }) {
                            return Err("use ApplyLayout to wait for desktop confirmation".into());
                        }
                        if cmd.needs_ui_layout() {
                            self.send_layout_ui_to(remote_app, cmd)?
                        } else {
                            remote_app.send(ServerMessage::Event(Event::Ui(cmd)));
                            Response::Ok
                        }
                    } else if is_isolated_web_or_mobile(origin.as_deref().unwrap_or(client)) {
                        // Mobile callers manage their own viewport instead of mutating a desktop
                        // window on this host.
                        Response::Ok
                    } else {
                        self.answer(client, Request::Ui(cmd))?
                    }
                } else {
                    self.answer(client, req)?
                };
                serde_json::to_value(resp).map_err(|e| e.to_string())
            }
            method::ACTIONS_LIST => {
                let reg = self.ext.registry.lock();
                Ok(json!(ext::Actions {
                    actions: reg.actions(),
                    bindings: reg.bindings(),
                    modes: reg.modes(),
                }))
            }
            method::ACTIONS_REGISTER => {
                let actions: Vec<ext::ActionInfo> = serde_json::from_value(
                    p.get("actions").cloned().unwrap_or(Value::Array(vec![])),
                )
                .map_err(|e| format!("bad actions: {e}"))?;
                let source = self.ext_source(client);
                self.ext_registry(client)?
                    .register(client.id, &source, actions)?;
                self.actions_changed();
                Ok(Value::Null)
            }
            method::ACTIONS_UNREGISTER => {
                if self.ext.registry.lock().unregister(client.id, &names(&p)) {
                    self.actions_changed();
                }
                Ok(Value::Null)
            }
            method::ACTIONS_RUN => {
                let run: ext::RunAction = params(p)?;
                let origin = self.ext_source(client);
                self.run_action(client, &origin, run)
            }
            method::ACTIONS_RESULT | method::UI_REPLY => {
                let reply: ext::Reply = params(p)?;
                self.ext_reply(client.id, reply);
                Ok(Value::Null)
            }
            method::KEYS_BIND => {
                let b: ext::Binding = params(p)?;
                let source = self.ext_source(client);
                self.ext_registry(client)?.bind(client.id, &source, b)?;
                self.actions_changed();
                Ok(Value::Null)
            }
            method::KEYS_UNBIND => {
                let key = str_param(&p, "key")?;
                if self.ext.registry.lock().unbind(client.id, key) {
                    self.actions_changed();
                }
                Ok(Value::Null)
            }
            method::MODES_DEFINE => {
                let mode: ext::ModeInfo = params(p)?;
                let source = self.ext_source(client);
                self.ext_registry(client)?
                    .define_mode(client.id, &source, mode)?;
                self.actions_changed();
                Ok(Value::Null)
            }
            method::MODES_REMOVE => {
                let name = str_param(&p, "name")?;
                if self.ext.registry.lock().remove_mode(client.id, name) {
                    self.actions_changed();
                }
                Ok(Value::Null)
            }
            method::MODES_ENTER => {
                let name = str_param(&p, "name")?;
                if !self.ext.registry.lock().has_mode(name) {
                    return Err(format!("unknown mode {name:?}"));
                }
                self.send_mode_change(Some(name));
                Ok(Value::Null)
            }
            method::MODES_EXIT => {
                self.send_mode_change(None);
                Ok(Value::Null)
            }
            method::EVENTS_SUBSCRIBE => self.ext_subscribe(client, names(&p)),
            method::EVENTS_UNSUBSCRIBE => {
                // A client waiting for its first lists stays marked: it is still queued in the
                // watch, whose look clears the mark (`ext_ports_served`), and a subscription
                // again meanwhile is not queued twice.
                let names = names(&p);
                self.ext.registry.lock().unsubscribe(client.id, &names);
                // The last to hear of ports may have left: the watch sees whether to go on.
                if names.is_empty() || names.iter().any(|n| n == PORTS_CHANGED) {
                    self.ports.poke();
                }
                Ok(Value::Null)
            }
            method::EVENTS_EMIT => {
                let name = str_param(&p, "name")?;
                if !name.contains('.') || !ext::valid_action_name(name) {
                    return Err(format!(
                        "{name:?}: a plugin's event names have a dot (`git.changed`)"
                    ));
                }
                let mut payload = match p.get("payload") {
                    Some(Value::Object(o)) => Value::Object(o.clone()),
                    None | Some(Value::Null) => json!({}),
                    Some(other) => json!({ "value": other }),
                };
                payload["event"] = name.into();
                payload["source"] = self.ext_source(client).into();
                self.deliver_event(name, &payload);
                Ok(Value::Null)
            }
            method::PANES_OPEN => {
                let invocation = opt_u64(&p, "invocation")?;
                let open: ext::OpenPane = params(p)?;
                self.open_pane(client, invocation, open)
            }
            method::UI_TOAST => {
                let text = str_param(&p, "text")?.to_owned();
                let pane = p.get("pane").and_then(Value::as_u64);
                let invocation = opt_u64(&p, "invocation")?;
                match self.resolve_origin_ui(client, invocation) {
                    OriginUi::Target(origin) => self.toast_for(text, pane, Some(origin)),
                    OriginUi::Unsupported => {
                        log::info!("toast: {text}");
                    }
                    OriginUi::None => self.toast_for(text, pane, None),
                }
                Ok(Value::Null)
            }
            method::UI_PICK => {
                let invocation = opt_u64(&p, "invocation")?;
                let pick: ext::Pick = params(p)?;
                if pick.items.is_empty() && !pick.allow_other {
                    return Ok(Value::Null);
                }
                self.ask_ui(client, invocation, |id| ext::UiRequest::Pick { id, pick })
            }
            method::UI_INPUT => {
                let invocation = opt_u64(&p, "invocation")?;
                let input: ext::Input = params(p)?;
                self.ask_ui(client, invocation, |id| ext::UiRequest::Input { id, input })
            }
            method::UI_CONFIRM => {
                let invocation = opt_u64(&p, "invocation")?;
                let confirm: ext::Confirm = params(p)?;
                let answer =
                    self.ask_ui(client, invocation, |id| ext::UiRequest::Confirm { id, confirm })?;
                Ok(Value::Bool(answer.as_bool().unwrap_or(false)))
            }
            method::UI_OPEN => {
                let invocation = opt_u64(&p, "invocation")?;
                let mut open: ext::Open = params(p)?;
                open.app = normalize_open_app(open.app)?;
                let pane = open.pane.or_else(|| self.focused_pane());
                open.pane = pane;
                open.target =
                    self.normalize_open_target(&open.target, pane, open.app.as_deref())?;
                let app = if let Some(ref app_name) = open.app {
                    match self.resolve_origin_ui(client, invocation) {
                        OriginUi::Target(origin) => {
                            if !Self::is_open_app_ui_client(&origin) {
                                return Err(format!(
                                    "the connected Thurm app does not support opening paths in {app_name} (update Thurm)"
                                ));
                            }
                            origin
                        }
                        OriginUi::Unsupported => {
                            return Err(
                                "this interactive prompt is not supported from the web client"
                                    .into(),
                            );
                        }
                        OriginUi::None => self.open_app_ui_client(pane, app_name)?,
                    }
                } else {
                    match self.resolve_origin_ui(client, invocation) {
                        OriginUi::Target(app) => app,
                        OriginUi::Unsupported => {
                            return Err(
                                "this interactive prompt is not supported from the web client"
                                    .into(),
                            );
                        }
                        OriginUi::None => self
                            .open_ui_client(client, invocation, pane)
                            .ok_or("no Thurm window is open to open it in (or the app is too old)")?,
                    }
                };
                let answer = self.ask(&app, client, false, |id| ext::UiRequest::Open {
                    id,
                    open: open.clone(),
                })?;
                match answer {
                    Value::Null => Err(
                        "the connected Thurm app does not support ui.open (update Thurm)".into(),
                    ),
                    Value::Bool(opened) => Ok(json!({ "opened": opened })),
                    Value::Object(obj) if obj.get("opened").and_then(Value::as_bool).is_some() => {
                        Ok(Value::Object(obj))
                    }
                    _ => Err("unexpected reply to ui.open from the Thurm app".into()),
                }
            }
            method::EXEC => {
                let exec: ext::Exec = params(p)?;
                if exec.argv.is_empty() || exec.argv[0].is_empty() {
                    return Err("nothing to run".into());
                }
                let result = user_exec::run(
                    user_exec::Launch {
                        argv: &exec.argv,
                        cwd: exec.cwd.as_deref(),
                        env: self
                            .user_exec_env(None, None)
                            .into_iter()
                            .chain(exec.env)
                            .collect(),
                        stdin: exec.stdin.map(String::into_bytes),
                    },
                    exec.timeout_ms.map(Duration::from_millis),
                    // Stopped with its caller (a script that ended, a client that left).
                    &|| client.gone.load(Ordering::SeqCst),
                )
                .map_err(|e| format!("cannot run {:?}: {e}", exec.argv[0]))?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }
            method::LOG => {
                let message = str_param(&p, "message")?;
                let source = self.ext_source(client);
                let level = p.get("level").and_then(Value::as_str).unwrap_or("info");
                self.plugin_log(client, level, message);
                match level {
                    "error" => log::error!("{source}: {message}"),
                    "warn" => log::warn!("{source}: {message}"),
                    "debug" => log::debug!("{source}: {message}"),
                    _ => log::info!("{source}: {message}"),
                }
                Ok(Value::Null)
            }
            method::PORTS_LIST => {
                // No pane is every pane; a pane that is not one is refused, not taken for none.
                let pane = opt_u64(&p, "pane")?;
                let mut list = match self.answer(client, Request::Ports { pane })? {
                    Response::Ports(list) => list,
                    other => return Err(format!("unexpected answer: {other:?}")),
                };
                // A pane asked for whose processes were not looked at (it has none yet, or no
                // more) has a list too: empty, and complete only when nothing runs in it.
                if let Some(p) = pane
                    && !list.iter().any(|e| e.pane == p)
                {
                    let alive = self.pane(p).is_some_and(|x| x.state.lock().info.alive);
                    list.push(thurm_proto::PanePorts {
                        pane: p,
                        ports: Vec::new(),
                        complete: !alive,
                    });
                }
                Ok(json!(list))
            }
            method::PORTS_REPORT => {
                only_the_app(client, method)?;
                let host = str_param(&p, "host")?;
                // The app's connection to the host is gone: what it listed is not known now.
                // Plugins that heard its lists hear them end: nothing is known of them now.
                // The lists are kept and sent under their lock: what plugins hear of a pane is in
                // the order it was kept, whoever sends it (a report, a replay).
                if opt_bool(&p, "gone")? == Some(true) {
                    let mut all = self.ext.remote_ports.lock();
                    let mut ended = Vec::new();
                    if let Some(lists) = all.get_mut(&client.id) {
                        lists.retain(|(h, pane), list| {
                            // Plugins know an empty pane listens on nothing: no news.
                            if h == host && !list.is_known_empty() {
                                ended.push((h.clone(), *pane));
                            }
                            h != host
                        });
                    }
                    let heard = self.forwarding_app_id() == Some(client.id);
                    if heard {
                        self.remote_lists_ended(&ended);
                    }
                    return Ok(json!({ "heard": heard }));
                }
                let pane = opt_u64(&p, "pane")?.ok_or("missing \"pane\"")?;
                let ports: Vec<PortEntry> =
                    serde_json::from_value(p.get("ports").cloned().unwrap_or(json!([])))
                        .map_err(|e| format!("bad ports: {e}"))?;
                let complete = opt_bool(&p, "complete")?.unwrap_or(true);
                let initial = opt_bool(&p, "initial")? == Some(true);
                let mut all = self.ext.remote_ports.lock();
                // Not for an app that went: its lists went with it (`ext_client_gone`, which takes
                // this lock after the flag is set), and none are made for it again.
                if client.gone.load(Ordering::SeqCst) {
                    return Err("this client was disconnected".into());
                }
                let lists = all.entry(client.id).or_default();
                let at = (host.to_owned(), pane);
                // An empty list that could not read every process may have missed servers: kept,
                // so a later subscriber knows the pane is unsure, until a complete one or the
                // host going says otherwise.
                let list = RemoteList {
                    ports,
                    complete,
                    initial,
                };
                let holder = self.forwarding_app_id() == Some(client.id);
                // Kept even when empty for another app: one that takes over lists what it knows,
                // an empty pane too, rather than leave plugins guessing (a pane it never listed is
                // `gone`). The holder's empty pane is dropped once plugins heard it (a closed
                // pane's would pile up): what it said is all there is to say.
                // A pane plugins never heard listen on anything, still listening on nothing: no news
                // (as many come as the app connects to a host: a list for each of its panes).
                let unheard = !lists.contains_key(&at);
                if holder && list.is_known_empty() {
                    lists.remove(&at);
                    if unheard {
                        return Ok(json!({ "heard": true }));
                    }
                } else {
                    lists.insert(at, list.clone());
                }
                // Only the app that holds plugins' forwards is heard, as with its forwards. The
                // answer says whether plugins heard it: an app sends one they did not again as it
                // came.
                if !holder {
                    return Ok(json!({ "heard": false }));
                }
                // Tests: a report that takes a while, for what happens while it holds the lock.
                if let Some(delay) = crate::ports::test_delay("THURM_EXT_REPORT_DELAY_MS") {
                    std::thread::sleep(delay);
                }
                // `initial`: listening already when the app connected to the host, not news.
                self.emit(
                    PORTS_CHANGED,
                    None,
                    remote_payload(host, pane, &list, list.initial),
                );
                drop(all);
                Ok(json!({ "heard": true }))
            }
            method::FORWARDS_REPORT => {
                only_the_app(client, method)?;
                let report: ext::ForwardsReport = params(p)?;
                self.forwards_reported(client, report);
                Ok(Value::Null)
            }
            method::FORWARDS_LIST => {
                let app = self.forwarding_app()?;
                let forwards = self.ext.forwards.lock();
                let mut list: Vec<&ext::ForwardInfo> = forwards
                    .get(&app.id)
                    .map(|h| h.forwards.as_slice())
                    .into_iter()
                    .flatten()
                    .collect();
                list.sort_by_key(|f| f.id);
                Ok(json!(list))
            }
            method::FORWARDS_OPEN => {
                let open: ext::ForwardOpen = params(p)?;
                if open.host.is_empty() || open.port == 0 {
                    return Err("a host and a port to forward".into());
                }
                let app = self.forwarding_app()?;
                self.ask(&app, client, true, |id| ext::UiRequest::ForwardOpen {
                    id,
                    open,
                })
            }
            method::FORWARDS_CLOSE => {
                let forward = opt_u64(&p, "id")?.ok_or("missing \"id\"")?;
                let app = self.forwarding_app()?;
                self.ask(&app, client, true, |id| ext::UiRequest::ForwardClose {
                    id,
                    forward,
                })
            }
            method::SETTINGS_GET => {
                if !client.is_local_peer() {
                    return Err("not allowed over the tailnet".into());
                }
                let key = str_param(&p, "key")?;
                let cfg = self.config.read().clone();
                let value = thurm_config::settings::value_of(&cfg, key)?;
                Ok(json!({ "value": value }))
            }
            method::BROWSER_OPEN => {
                let invocation = opt_u64(&p, "invocation")?;
                let mut open: ext::BrowserOpen = params(p)?;
                open.url = thurm_proto::validate_browser_url(&open.url)?;
                if let Some(ref id) = open.id {
                    thurm_proto::validate_browser_id(id)?;
                }
                if let Some(ref split) = open.split
                    && !matches!(split.as_str(), "right" | "down" | "left" | "up")
                {
                    return Err(format!("split {split:?}: use right, down, left or up"));
                }
                if let Some(f) = open.frame {
                    let [_, _, w, h] = f;
                    if f.iter().any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
                        || w <= 0.0
                        || h <= 0.0
                    {
                        return Err(
                            "frame: fractions go from 0 to 1, and the width and height can't be 0"
                                .into(),
                        );
                    }
                }
                if open.split.is_some()
                    && (open.float || open.minimized || open.frame.is_some() || open.tab)
                {
                    return Err("cannot combine split with float, minimized, frame, or tab".into());
                }
                if open.tab && (open.float || open.minimized || open.frame.is_some()) {
                    return Err("cannot combine tab with float, minimized, or frame".into());
                }
                open.pane = open.pane.or_else(|| self.focused_pane());
                let pane = open.pane;
                self.ask_browser(client, invocation, pane, REPLY_TIMEOUT, |id| {
                    ext::UiRequest::BrowserOpen { id, params: open }
                })
            }
            method::BROWSER_NAVIGATE => {
                let invocation = opt_u64(&p, "invocation")?;
                let mut nav: ext::BrowserNavigate = params(p)?;
                nav.url = thurm_proto::validate_browser_url(&nav.url)?;
                if let Some(ref id) = nav.id {
                    thurm_proto::validate_browser_id(id)?;
                }
                let pane = nav.pane.or_else(|| self.focused_pane());
                self.ask_browser(client, invocation, pane, REPLY_TIMEOUT, |id| {
                    ext::UiRequest::BrowserNavigate { id, params: nav }
                })
            }
            method::BROWSER_RELOAD => {
                let invocation = opt_u64(&p, "invocation")?;
                let reload: ext::BrowserReload = params(p)?;
                if let Some(ref id) = reload.id {
                    thurm_proto::validate_browser_id(id)?;
                }
                let pane = reload.pane.or_else(|| self.focused_pane());
                self.ask_browser(client, invocation, pane, REPLY_TIMEOUT, |id| {
                    ext::UiRequest::BrowserReload { id, params: reload }
                })
            }
            method::BROWSER_CLOSE => {
                let invocation = opt_u64(&p, "invocation")?;
                let target: ext::BrowserTarget = params(p)?;
                if let Some(ref id) = target.id {
                    thurm_proto::validate_browser_id(id)?;
                }
                let pane = target.pane.or_else(|| self.focused_pane());
                self.ask_browser(client, invocation, pane, REPLY_TIMEOUT, |id| {
                    ext::UiRequest::BrowserClose { id, params: target }
                })
            }
            method::BROWSER_LIST => {
                let invocation = opt_u64(&p, "invocation")?;
                let pane = self.focused_pane();
                self.ask_browser(client, invocation, pane, REPLY_TIMEOUT, |id| {
                    ext::UiRequest::BrowserList { id }
                })
            }
            method::BROWSER_SCREENSHOT => {
                let invocation = opt_u64(&p, "invocation")?;
                let screenshot: ext::BrowserScreenshot = params(p)?;
                if let Some(ref id) = screenshot.id {
                    thurm_proto::validate_browser_id(id)?;
                }
                if let Some(ref selector) = screenshot.selector {
                    validate_browser_selector(selector)?;
                }
                let pane = screenshot.pane.or_else(|| self.focused_pane());
                self.ask_browser(client, invocation, pane, REPLY_TIMEOUT, |id| {
                    ext::UiRequest::BrowserScreenshot {
                        id,
                        params: screenshot,
                    }
                })
            }
            method::BROWSER_CONSOLE => {
                let invocation = opt_u64(&p, "invocation")?;
                let mut console: ext::BrowserConsole = params(p)?;
                if let Some(ref id) = console.id {
                    thurm_proto::validate_browser_id(id)?;
                }
                if let Some(ref level) = console.level
                    && !matches!(
                        level.as_str(),
                        "all" | "log" | "info" | "warn" | "error" | "debug"
                    )
                {
                    return Err(
                        "console level must be one of: all, log, info, warn, error, debug".into(),
                    );
                }
                console.limit = console.limit.map(|l| l.clamp(1, 500));
                let pane = console.pane.or_else(|| self.focused_pane());
                self.ask_browser(client, invocation, pane, REPLY_TIMEOUT, |id| {
                    ext::UiRequest::BrowserConsole {
                        id,
                        params: console,
                    }
                })
            }
            method::BROWSER_NETWORK => {
                let invocation = opt_u64(&p, "invocation")?;
                let mut network: ext::BrowserNetwork = params(p)?;
                if let Some(ref id) = network.id {
                    thurm_proto::validate_browser_id(id)?;
                }
                if let Some(ref status) = network.status
                    && (status.is_empty()
                        || status.len() > 32
                        || status.chars().any(char::is_control))
                {
                    return Err("invalid network status filter".into());
                }
                network.limit = network.limit.map(|l| l.clamp(1, 500));
                let pane = network.pane.or_else(|| self.focused_pane());
                self.ask_browser(client, invocation, pane, REPLY_TIMEOUT, |id| {
                    ext::UiRequest::BrowserNetwork {
                        id,
                        params: network,
                    }
                })
            }
            method::BROWSER_EVAL => {
                let invocation = opt_u64(&p, "invocation")?;
                let eval: ext::BrowserEval = params(p)?;
                if let Some(ref id) = eval.id {
                    thurm_proto::validate_browser_id(id)?;
                }
                if eval.script.is_empty() || eval.script.len() > 65_536 {
                    return Err("browser eval script must be 1..=65536 bytes".into());
                }
                let pane = eval.pane.or_else(|| self.focused_pane());
                self.ask_browser(client, invocation, pane, REPLY_TIMEOUT, |id| {
                    ext::UiRequest::BrowserEval { id, params: eval }
                })
            }
            method::BROWSER_CLICK => {
                let invocation = opt_u64(&p, "invocation")?;
                let mut click: ext::BrowserClick = params(p)?;
                if let Some(ref id) = click.id {
                    thurm_proto::validate_browser_id(id)?;
                }
                validate_browser_selector(&click.selector)?;
                let timeout_ms = click.timeout_ms.map(|t| t.min(120_000));
                click.timeout_ms = timeout_ms;
                let wait_dur =
                    Duration::from_millis(timeout_ms.unwrap_or(10_000).saturating_add(5_000))
                        .min(REPLY_TIMEOUT);
                let pane = click.pane.or_else(|| self.focused_pane());
                self.ask_browser(client, invocation, pane, wait_dur, |id| {
                    ext::UiRequest::BrowserClick { id, params: click }
                })
            }
            method::BROWSER_WAIT => {
                let invocation = opt_u64(&p, "invocation")?;
                let mut wait: ext::BrowserWait = params(p)?;
                if let Some(ref id) = wait.id {
                    thurm_proto::validate_browser_id(id)?;
                }
                if wait.selector.is_none()
                    && wait.text.is_none()
                    && !wait.load
                    && wait.url.is_none()
                {
                    return Err(
                        "browser.wait requires at least one of selector, text, load, or url".into(),
                    );
                }
                if let Some(ref selector) = wait.selector {
                    validate_browser_selector(selector)?;
                }
                if let Some(ref text) = wait.text
                    && (text.is_empty() || text.len() > 4096)
                {
                    return Err("browser wait text must be 1..=4096 bytes".into());
                }
                if let Some(ref url) = wait.url
                    && (url.is_empty() || url.len() > 4096 || url.chars().any(char::is_control))
                {
                    return Err("browser wait url must be 1..=4096 bytes without control chars".into());
                }
                let timeout_ms = wait.timeout_ms.unwrap_or(30_000).clamp(1, 120_000);
                wait.timeout_ms = Some(timeout_ms);
                let wait_dur =
                    Duration::from_millis(timeout_ms.saturating_add(5_000)).min(REPLY_TIMEOUT);
                let pane = wait.pane.or_else(|| self.focused_pane());
                self.ask_browser(client, invocation, pane, wait_dur, |id| {
                    ext::UiRequest::BrowserWait { id, params: wait }
                })
            }
            method::UI_BADGE_SET => {
                if widgets::json_exceeds_bytes(&p, ext::WIDGET_MAX_PANEL_JSON_BYTES) {
                    return Err(format!(
                        "badge payload exceeds maximum of {} bytes",
                        ext::WIDGET_MAX_PANEL_JSON_BYTES
                    ));
                }
                let spec: ext::BadgeSpec = params(p)?;
                ext::validate_badge_spec(&spec)?;
                let plugin = self.widget_plugin_id(client);
                let (seq, notice) = {
                    let mut widgets = self.ext.widgets.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    widgets.set_badge(client.id, plugin, spec, std::time::Instant::now())?
                };
                self.broadcast_widgets_changed(&notice);
                Ok(json!({ "seq": seq }))
            }
            method::UI_BADGE_CLEAR => {
                let clear: ext::WidgetClear = params(p)?;
                let plugin = self.widget_plugin_id(client);
                let (removed, notice) = {
                    let mut widgets = self.ext.widgets.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    widgets.clear_badges(client.id, plugin, clear, std::time::Instant::now())?
                };
                if let Some(notice) = notice {
                    self.broadcast_widgets_changed(&notice);
                }
                Ok(json!({ "removed": removed }))
            }
            method::UI_PANEL_SET => {
                if widgets::json_exceeds_bytes(&p, ext::WIDGET_MAX_PANEL_JSON_BYTES) {
                    return Err(format!(
                        "panel payload exceeds maximum of {} bytes",
                        ext::WIDGET_MAX_PANEL_JSON_BYTES
                    ));
                }
                let spec: ext::PanelSpec = params(p)?;
                ext::validate_panel_spec(&spec)?;
                let plugin = self.widget_plugin_id(client);
                let (seq, notice) = {
                    let mut widgets = self.ext.widgets.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    widgets.set_panel(client.id, plugin, spec, std::time::Instant::now())?
                };
                self.broadcast_widgets_changed(&notice);
                Ok(json!({ "seq": seq }))
            }
            method::UI_PANEL_CLEAR => {
                let clear: ext::WidgetClear = params(p)?;
                let plugin = self.widget_plugin_id(client);
                let (removed, notice) = {
                    let mut widgets = self.ext.widgets.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    widgets.clear_panels(client.id, plugin, clear, std::time::Instant::now())?
                };
                if let Some(notice) = notice {
                    self.broadcast_widgets_changed(&notice);
                }
                Ok(json!({ "removed": removed }))
            }
            method::UI_WIDGETS_LIST => {
                let list: ext::WidgetsListParams = params(p)?;
                let snapshot = self.ext.widgets.lock().snapshot(list.pane);
                serde_json::to_value(snapshot).map_err(|e| e.to_string())
            }
            method::UI_PANEL_ACTION => {
                if !client_can_invoke_panel_action(client) {
                    return Err("not allowed to invoke panel actions".into());
                }
                let invoke: ext::PanelActionInvoke = params(p)?;
                ext::validate_panel_action_invoke(&invoke)?;
                let resolved = self.ext.widgets.lock().resolve_action(
                    &invoke.plugin,
                    &invoke.panel_id,
                    &invoke.button_id,
                    invoke.pane,
                )?;
                let target_pane = invoke.pane.or(resolved.panel_pane);
                if let Some(action_name) = resolved.action {
                    let origin = self.ext_source(client);
                    let result = self.run_action(
                        client,
                        &origin,
                        ext::RunAction {
                            name: action_name,
                            pane: target_pane,
                            no_pane: target_pane.is_none(),
                            args: resolved.args.unwrap_or(Value::Null),
                            depth: 0,
                            invocation: None,
                            ..Default::default()
                        },
                    )?;
                    Ok(json!({ "ok": true, "result": result }))
                } else {
                    let owner = self
                        .clients
                        .lock()
                        .get(&resolved.owner_client_id)
                        .cloned()
                        .filter(|c| !c.gone.load(Ordering::Relaxed))
                        .ok_or("panel owner disconnected")?;
                    let notice = ext::PanelActionNotice {
                        plugin: invoke.plugin,
                        panel_id: invoke.panel_id,
                        button_id: invoke.button_id,
                        pane: target_pane,
                        source: self.ext_source(client),
                    };
                    send_ext(&owner, notice::UI_PANEL_ACTION, &json!(notice));
                    Ok(json!({ "ok": true, "dispatched": "notice" }))
                }
            }
            method::BLOCKS_DEFINE => {
                let def: ext::BlockTypeDef = params(p)?;
                let (plugin, persistable) = self.block_plugin_scope(client);
                let _lifecycle = self.ext.blocks_lifecycle_lock.lock();
                let (types_notice, restored) = {
                    let mut blocks = self.ext.blocks.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    blocks.define_type(
                        client.id,
                        plugin,
                        def,
                        persistable,
                        std::time::Instant::now(),
                    )?
                };
                self.broadcast_blocks_notice(notice::BLOCK_TYPES_CHANGED, &json!(types_notice));
                for opened in restored {
                    self.broadcast_blocks_notice(notice::BLOCK_UPDATED, &json!(opened.info));
                    if let Some(owner) = self.live_client(opened.owner_client_id) {
                        send_ext(&owner, notice::BLOCK_INVOKE_INIT, &json!(opened.init));
                    }
                }
                Ok(json!({ "seq": types_notice.seq }))
            }
            method::BLOCKS_UNDEFINE => {
                let id = str_param(&p, "id")?;
                let (plugin, _) = self.block_plugin_scope(client);
                let _lifecycle = self.ext.blocks_lifecycle_lock.lock();
                let removed = {
                    let mut blocks = self.ext.blocks.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    blocks.undefine_type(client.id, plugin, id, std::time::Instant::now())?
                };
                if let Some((types_notice, closed)) = removed {
                    for c in closed {
                        self.broadcast_blocks_notice(notice::BLOCK_CLOSED, &json!(c.notice));
                        if let Some(owner) = self.live_client(c.owner_client_id) {
                            send_ext(&owner, notice::BLOCK_INVOKE_CLOSE, &json!(c.invoke));
                        }
                    }
                    self.broadcast_blocks_notice(notice::BLOCK_TYPES_CHANGED, &json!(types_notice));
                    Ok(json!({ "removed": true }))
                } else {
                    Ok(json!({ "removed": false }))
                }
            }
            method::BLOCKS_TYPES => {
                if client.is_share_or_pending() {
                    return Err("not allowed for share clients".into());
                }
                let types = self.ext.blocks.lock().list_types();
                serde_json::to_value(types).map_err(|e| e.to_string())
            }
            method::BLOCKS_OPEN => {
                if !client_can_interact_with_blocks(client) {
                    return Err(format!("{method} is not permitted for this client"));
                }
                let open: ext::BlockOpenParams = params(p)?;
                let _lifecycle = self.ext.blocks_lifecycle_lock.lock();
                let opened = {
                    let mut blocks = self.ext.blocks.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    blocks.open_block(client.id, open, std::time::Instant::now())?
                };
                if opened.newly_opened {
                    let neutral_payload = json!(opened.info);
                    let mut placement_payload = neutral_payload.clone();
                    if let Some(obj) = placement_payload.as_object_mut() {
                        if let Some(ref split) = opened.split {
                            obj.insert("split".into(), json!(split));
                        }
                        if opened.background {
                            obj.insert("background".into(), json!(true));
                        }
                        obj.insert("open".into(), json!(true));
                    }
                    if is_remote_or_mobile_ui_client(client) {
                        // Remote/mobile/SSH UI opens must not mount tabs or splits in other
                        // clients' windows: deliver placement only to the initiating client and
                        // send neutral metadata to everyone else.
                        self.broadcast_blocks_notice_with_initiator(
                            notice::BLOCK_UPDATED,
                            &neutral_payload,
                            client.id,
                            &placement_payload,
                        );
                    } else {
                        self.broadcast_blocks_notice(notice::BLOCK_UPDATED, &placement_payload);
                    }
                    if let Some(owner) = self.live_client(opened.owner_client_id) {
                        send_ext(&owner, notice::BLOCK_INVOKE_INIT, &json!(opened.init));
                    }
                }
                serde_json::to_value(opened.info).map_err(|e| e.to_string())
            }
            method::BLOCKS_CLOSE => {
                if !client_can_interact_with_blocks(client) {
                    return Err(format!("{method} is not permitted for this client"));
                }
                let close: ext::BlockCloseParams = params(p)?;
                let caller_plugin = self.block_close_caller_plugin(client);
                let live_only = is_remote_or_mobile_ui_client(client);
                let (closed, persist_needed) = {
                    let _lifecycle = self.ext.blocks_lifecycle_lock.lock();
                    let (closed, persist_needed) = {
                        let mut blocks = self.ext.blocks.lock();
                        if client.gone.load(Ordering::SeqCst) {
                            return Err("this client was disconnected".into());
                        }
                        blocks.close_block(
                            client.id,
                            caller_plugin.as_deref(),
                            &close.id,
                            live_only,
                            std::time::Instant::now(),
                        )?
                    };
                    if let Some(ref c) = closed {
                        self.broadcast_blocks_notice(notice::BLOCK_CLOSED, &json!(c.notice));
                        if let Some(owner) = self.live_client(c.owner_client_id) {
                            send_ext(&owner, notice::BLOCK_INVOKE_CLOSE, &json!(c.invoke));
                        }
                    }
                    (closed, persist_needed)
                };
                if persist_needed {
                    self.persist_blocks()?;
                }
                Ok(json!({ "closed": closed.is_some() }))
            }
            method::BLOCKS_READY => {
                let id = str_param(&p, "id")?;
                let generation = p.get("generation").and_then(Value::as_u64);
                let _lifecycle = self.ext.blocks_lifecycle_lock.lock();
                let (info, owner_client_id, drained) = {
                    let mut blocks = self.ext.blocks.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    blocks.mark_ready(client.id, id, generation)?
                };
                self.broadcast_blocks_notice(notice::BLOCK_UPDATED, &json!(info));
                if let Some(owner) = self.live_client(owner_client_id) {
                    for item in drained {
                        match item {
                            blocks::PendingBlockDispatch::Event(ev) => {
                                send_ext(&owner, notice::BLOCK_INVOKE_EVENT, &json!(ev));
                            }
                            blocks::PendingBlockDispatch::Key(k) => {
                                send_ext(&owner, notice::BLOCK_INVOKE_KEY, &json!(k));
                            }
                        }
                    }
                }
                Ok(json!({ "ok": true, "seq": info.updated_seq }))
            }
            method::BLOCKS_INIT_FAILED => {
                let id = str_param(&p, "id")?;
                let generation = p.get("generation").and_then(Value::as_u64);
                let error = p.get("error").and_then(Value::as_str).map(str::to_owned);
                let _lifecycle = self.ext.blocks_lifecycle_lock.lock();
                let info = {
                    let mut blocks = self.ext.blocks.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    blocks.mark_init_failed(client.id, id, generation, error)?
                };
                self.broadcast_blocks_notice(notice::BLOCK_UPDATED, &json!(info));
                Ok(json!({ "ok": true, "seq": info.updated_seq }))
            }
            method::BLOCKS_INPUT_ACK => {
                let id = str_param(&p, "id")?;
                let generation = p.get("generation").and_then(Value::as_u64);
                let count = p
                    .get("count")
                    .and_then(Value::as_u64)
                    .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
                    .unwrap_or(1)
                    .min(blocks::BLOCK_MAX_IN_FLIGHT_INPUTS);
                let _lifecycle = self.ext.blocks_lifecycle_lock.lock();
                let mut blocks = self.ext.blocks.lock();
                if client.gone.load(Ordering::SeqCst) {
                    return Err("this client was disconnected".into());
                }
                blocks.ack_inputs(client.id, id, generation, count)?;
                Ok(json!({ "ok": true }))
            }
            method::BLOCKS_LIST => {
                if client.is_share_or_pending() {
                    return Err("not allowed for share clients".into());
                }
                let list = self.ext.blocks.lock().list_blocks();
                serde_json::to_value(list).map_err(|e| e.to_string())
            }
            method::BLOCKS_RENDER => {
                if widgets::json_exceeds_bytes(&p, ext::BLOCK_MAX_RENDER_JSON_BYTES) {
                    return Err(format!(
                        "block render payload exceeds maximum of {} bytes",
                        ext::BLOCK_MAX_RENDER_JSON_BYTES
                    ));
                }
                let render: ext::BlockRenderParams = params(p)?;
                let _lifecycle = self.ext.blocks_lifecycle_lock.lock();
                let info = {
                    let mut blocks = self.ext.blocks.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    blocks.render_block(client.id, render, std::time::Instant::now())?
                };
                self.broadcast_blocks_notice(notice::BLOCK_UPDATED, &json!(info));
                Ok(json!({ "seq": info.updated_seq }))
            }
            method::BLOCKS_EVENT => {
                if !client_can_interact_with_blocks(client) {
                    return Err(format!("{method} is not permitted for this client"));
                }
                let ev: ext::BlockEventParams = params(p)?;
                let source = self.ext_source(client);
                let _lifecycle = self.ext.blocks_lifecycle_lock.lock();
                let outcome = self.ext.blocks.lock().dispatch_event(
                    client.id,
                    ev,
                    source,
                    std::time::Instant::now(),
                )?;
                match outcome {
                    blocks::DispatchOutcome::SendNow(dispatched) => {
                        let owner = self
                            .live_client(dispatched.owner_client_id)
                            .ok_or("block owner disconnected")?;
                        send_ext(&owner, notice::BLOCK_INVOKE_EVENT, &json!(dispatched.invoke));
                        Ok(json!({ "ok": true }))
                    }
                    blocks::DispatchOutcome::Queued => Ok(json!({ "ok": true, "queued": true })),
                }
            }
            method::BLOCKS_KEY => {
                if !client_can_interact_with_blocks(client) {
                    return Err(format!("{method} is not permitted for this client"));
                }
                let key: ext::BlockKeyParams = params(p)?;
                let source = self.ext_source(client);
                let _lifecycle = self.ext.blocks_lifecycle_lock.lock();
                let outcome = self.ext.blocks.lock().dispatch_key(
                    client.id,
                    key,
                    source,
                    std::time::Instant::now(),
                )?;
                match outcome {
                    blocks::DispatchOutcome::SendNow(dispatched) => {
                        let owner = self
                            .live_client(dispatched.owner_client_id)
                            .ok_or("block owner disconnected")?;
                        send_ext(&owner, notice::BLOCK_INVOKE_KEY, &json!(dispatched.invoke));
                        Ok(json!({ "ok": true }))
                    }
                    blocks::DispatchOutcome::Queued => Ok(json!({ "ok": true, "queued": true })),
                }
            }
            method::BLOCKS_STATE_SAVE => {
                if widgets::json_exceeds_bytes(&p, ext::BLOCK_MAX_SAVED_STATE_BYTES + 256) {
                    return Err(format!(
                        "block state payload exceeds maximum of {} bytes",
                        ext::BLOCK_MAX_SAVED_STATE_BYTES
                    ));
                }
                let save: ext::BlockStateSaveParams = params(p)?;
                let persist_needed = {
                    let mut blocks = self.ext.blocks.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    blocks.save_state(client.id, save, std::time::Instant::now())?
                };
                if persist_needed {
                    self.persist_blocks()?;
                }
                Ok(json!({ "ok": true }))
            }
            method::LENSES_DEFINE => {
                if client.is_share_or_pending() {
                    return Err("not allowed for share clients".into());
                }
                let def: ext::LensDef = params(p)?;
                let source = self.ext_source(client);
                let (global_enabled, disabled) = {
                    let cfg = self.config.read();
                    (cfg.terminal.command_lenses, cfg.terminal.disabled_lenses.clone())
                };
                let info = {
                    let mut lenses = self.ext.lenses.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    lenses.define(
                        client.id,
                        source,
                        def,
                        global_enabled,
                        &disabled,
                        std::time::Instant::now(),
                    )?
                };
                Ok(json!(info))
            }
            method::LENSES_UNDEFINE => {
                if client.is_share_or_pending() {
                    return Err("not allowed for share clients".into());
                }
                let id = str_param(&p, "id")?;
                let removed = self.ext.lenses.lock().undefine(client.id, id);
                Ok(json!({ "removed": removed }))
            }
            method::LENSES_LIST => {
                if client.is_share_or_pending() {
                    return Err("not allowed for share clients".into());
                }
                let (enabled, disabled) = {
                    let cfg = self.config.read();
                    (cfg.terminal.command_lenses, cfg.terminal.disabled_lenses.clone())
                };
                let list = self.ext.lenses.lock().list(enabled, &disabled);
                Ok(json!(list))
            }
            method::LENSES_GET => {
                if client.is_share_or_pending() {
                    return Err("not allowed for share clients".into());
                }
                let req: ext::LensGetParams = params(p)?;
                if self.pane(req.pane).is_none() {
                    return Ok(json!([]));
                }
                let views = self.ext.lenses.lock().get(req.pane, req.block_id);
                Ok(json!(views))
            }
            method::LENSES_RENDER => {
                if client.is_share_or_pending() {
                    return Err("not allowed for share clients".into());
                }
                if widgets::json_exceeds_bytes(&p, ext::LENS_MAX_RENDER_JSON_BYTES) {
                    return Err(format!(
                        "lens render payload exceeds maximum of {} bytes",
                        ext::LENS_MAX_RENDER_JSON_BYTES
                    ));
                }
                let render: ext::LensRenderParams = params(p)?;
                let Some(pane) = self.pane(render.pane) else {
                    return Err(format!("pane {} is not active", render.pane));
                };
                let _notice_guard = self.ext.lenses_notice_lock.lock();
                if !pane.lens_active() {
                    return Err(format!("pane {} is not active", render.pane));
                }
                let (global_enabled, disabled) = {
                    let cfg = self.config.read();
                    (cfg.terminal.command_lenses, cfg.terminal.disabled_lenses.clone())
                };
                if !global_enabled || disabled.iter().any(|d| d == &render.lens_id) {
                    return Err(format!("lens {:?} is disabled", render.lens_id));
                }
                let view = {
                    let mut lenses = self.ext.lenses.lock();
                    if client.gone.load(Ordering::SeqCst) {
                        return Err("this client was disconnected".into());
                    }
                    lenses.render_from_plugin(
                        client.id,
                        render,
                        pane.lens_active(),
                        std::time::Instant::now(),
                    )?
                };
                self.broadcast_lenses_notice(notice::LENS_UPDATED, &json!(view));
                Ok(json!(view))
            }
            method::ACP_AGENTS => {
                let config = self.config.read().clone();
                let agents = self.acp.list_agents(&config);
                serde_json::to_value(agents).map_err(|e| e.to_string())
            }
            method::ACP_STATE => {
                if !client_can_read_acp_state(client) {
                    return Err("acp.state is not permitted for this client".into());
                }
                let pane = opt_u64(&p, "pane")?.ok_or("missing pane")?;
                let session_id = str_param(&p, "session_id")?;
                if session_id.is_empty() {
                    return Err("empty session_id".into());
                }
                let notice = self
                    .acp
                    .notice_for_session(pane, session_id)
                    .ok_or("no matching active ACP session")?;
                serde_json::to_value(notice).map_err(|e| e.to_string())
            }
            method::ACP_START => {
                if !client_can_manage_acp(client) {
                    return Err("acp.start is local-only".into());
                }
                let req: ext::AcpStartRequest = params(p)?;
                let resp = self.acp.start(self, req)?;
                serde_json::to_value(resp).map_err(|e| e.to_string())
            }
            method::ACP_PERMISSION => {
                if !client_can_control_acp(client) {
                    return Err("acp.permission is not permitted for this client".into());
                }
                let req: ext::AcpPermissionRequest = params(p)?;
                self.acp.answer_permission(self, req)?;
                Ok(json!({ "ok": true }))
            }
            method::ACP_REWIND => {
                if !client_can_manage_acp(client) {
                    return Err("acp.rewind is local-only".into());
                }
                let req: ext::AcpRewindRequest = params(p)?;
                let notice = self.acp.rewind(self, req)?;
                serde_json::to_value(notice).map_err(|e| e.to_string())
            }
            method::ACP_FORK => {
                if !client_can_manage_acp(client) {
                    return Err("acp.fork is local-only".into());
                }
                let req: ext::AcpForkRequest = params(p)?;
                let resp = self.acp.fork(self, req)?;
                serde_json::to_value(resp).map_err(|e| e.to_string())
            }
            method::ACP_CANCEL => {
                if !client_can_control_acp(client) {
                    return Err("acp.cancel is not permitted for this client".into());
                }
                let pane = opt_u64(&p, "pane")?.ok_or("missing \"pane\"")?;
                let pause_queue = opt_bool(&p, "pause_queue")?.unwrap_or(false);
                self.acp.cancel(self, pane, pause_queue)?;
                Ok(json!({ "ok": true }))
            }
            method::ACP_CLOSE => {
                if !client_can_manage_acp(client) {
                    return Err("acp.close is local-only".into());
                }
                let pane = opt_u64(&p, "pane")?.ok_or("missing \"pane\"")?;
                self.acp.close_pane_and_notify(self, pane);
                Ok(json!({ "ok": true }))
            }
            other => self.plugin_method(client, other, p),
        }
    }

    /// `events.subscribe`: `client` hears `names` from now on.
    ///
    /// Locks, always in this order: the remote lists' (`ports.report` takes it first too), the
    /// registry's, then `ports_joining`. For `ports_changed`, the remote lists' lock is held from
    /// before the registration until the replay is sent, so a report cannot reach a new
    /// subscriber between the two; other subscriptions don't wait on reports.
    fn ext_subscribe(
        self: &Arc<Self>,
        client: &Arc<Client>,
        names: Vec<String>,
    ) -> Result<Value, String> {
        let ports = names.iter().any(|n| n == PORTS_CHANGED);
        // Only one that joins (it does not hear `ports_changed` yet) takes the remote lists' lock;
        // a subscription that joins nothing does not wait on reports.
        let joining = ports && !self.ext.registry.lock().has(client.id, PORTS_CHANGED);
        let mut all = joining.then(|| self.ext.remote_ports.lock());
        // Only a new subscriber joins: one that has the lists keeps hearing changes.
        // `queue`: not waiting in the watch already (subscribed, out and in again before the look
        // that serves it): queued once, it gets its first lists once.
        let (joins, queue) = {
            let mut reg = self.ext_registry(client)?;
            let mut joins = ports && !reg.has(client.id, PORTS_CHANGED);
            // It stopped hearing them since the look above (another call of the same client):
            // the lock first, in its order, then the registry again.
            if joins && all.is_none() {
                drop(reg);
                all = Some(self.ext.remote_ports.lock());
                reg = self.ext_registry(client)?;
                joins = !reg.has(client.id, PORTS_CHANGED);
            }
            // Waiting for its first lists before it is a listener: no change of a look under way
            // reaches it first.
            let queue = joins
                && match self.ext.ports_joining.lock().entry(client.id) {
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(false);
                        true
                    }
                    std::collections::hash_map::Entry::Occupied(_) => false,
                };
            if let Err(e) = reg.subscribe(client.id, names) {
                if queue {
                    self.ext.ports_joining.lock().remove(&client.id);
                }
                return Err(e);
            }
            (joins, queue)
        };
        // Its panes' ports are watched only while someone hears of them. A new subscriber joins
        // the watch as a client does: the next look sends it alone every pane's list, empty ones
        // too (`ext_ports_to`), as running already. Of remote hosts, it gets the lists the app
        // relayed so far, the same way.
        if joins && let Some(all) = &all {
            if queue {
                self.ports.subscribed(self.clone(), client.id);
            } else {
                // Still queued from before: the watch may have gone to sleep meanwhile (nobody
                // listened); wake it to serve the queue.
                self.ports.poke();
            }
            for payload in remote_lists(all, self.forwarding_app_id()) {
                send_ext(client, notice::EVENT, &payload);
            }
        }
        drop(all);
        Ok(Value::Null)
    }

    /// The app that holds plugins' forwards, connected or leaving now.
    fn forwarding_app_id(&self) -> Option<u64> {
        pick_forwarding_app(&self.ext.forwards.lock())
    }

    /// Remote panes whose lists plugins heard and nobody keeps up now (the app lost the host,
    /// or quit): each gets an empty list, not complete, as nothing is known of its ports, with
    /// `gone` (an incomplete list is otherwise a read that missed some processes).
    fn remote_lists_ended(&self, panes: &[(String, u64)]) {
        let payloads = panes.iter().map(|(host, pane)| {
            let mut payload = remote_payload(
                host,
                *pane,
                &RemoteList {
                    ports: Vec::new(),
                    complete: false,
                    initial: false,
                },
                false,
            );
            payload["gone"] = true.into();
            payload
        });
        self.deliver_ports(payloads.collect());
    }

    /// Sends `ports_changed` payloads to its subscribers, who are looked up once for all.
    fn deliver_ports(&self, payloads: Vec<Value>) {
        if payloads.is_empty() {
            return;
        }
        let listeners = self.ext.registry.lock().listeners(PORTS_CHANGED);
        for payload in &payloads {
            self.send_event(&listeners, payload);
        }
    }

    /// An app that forwards connected ([`thurm_proto::CAP_EXT_FORWARDS`] or
    /// [`thurm_proto::CAP_MOBILE_EXT_FORWARDS`]).
    ///
    /// Desktop apps always outrank mobile clients; when a desktop connects while a mobile client
    /// holds forwards, plugins hear `remote_lists_ended` and `forward_closed` (`"app"`) for the
    /// superseded mobile client, and any in-flight forward requests to it are cancelled with
    /// [`notice::UI_CANCEL`].
    pub(super) fn ext_forwarding_app_came(&self, client: u64, desktop: bool) {
        let _ordered = self.ext.forward_events.lock();
        let all = self.ext.remote_ports.lock();
        let (superseded_forwards, prev_id) = {
            let mut forwards = self.ext.forwards.lock();
            let prev = pick_forwarding_app(&forwards);
            let entry = forwards.entry(client).or_insert_with(|| ForwardHolder {
                desktop,
                forwards: Vec::new(),
            });
            if desktop {
                entry.desktop = true;
            }
            let now = pick_forwarding_app(&forwards);
            if now == Some(client)
                && let Some(prev_id) = prev
                && prev_id != client
            {
                let prev_forwards = forwards
                    .get(&prev_id)
                    .map(|h| h.forwards.clone())
                    .unwrap_or_default();
                (prev_forwards, Some(prev_id))
            } else {
                (Vec::new(), None)
            }
        };
        if let Some(prev_id) = prev_id {
            let ended: Vec<(String, u64)> = all
                .get(&prev_id)
                .into_iter()
                .flat_map(|lists| lists.iter())
                .filter(|(_, list)| !list.is_known_empty())
                .map(|(k, _)| k.clone())
                .collect();
            self.remote_lists_ended(&ended);
            drop(all);
            let mut cancelled = Vec::new();
            {
                let mut pending = self.ext.pending.lock();
                pending.retain(|&id, p| {
                    if p.to == prev_id && p.is_forward {
                        cancelled.push(id);
                        false
                    } else {
                        true
                    }
                });
            }
            if !cancelled.is_empty()
                && let Some(prev_client) = self.clients.lock().get(&prev_id).cloned()
            {
                for id in cancelled {
                    send_ext(&prev_client, notice::UI_CANCEL, &json!({ "id": id }));
                }
            }
            for f in &superseded_forwards {
                self.forward_event(FORWARD_CLOSED, f, Some("app"));
            }
        }
    }

    /// The app that holds plugins' forwards: a desktop app first, or the first connected mobile
    /// forwarding client when no desktop is present. Each app numbers its own forwards, so listing,
    /// opening, closing and the forward events all go by this one app's; another app's are heard
    /// once it takes over.
    fn forwarding_app(&self) -> Result<Arc<Client>, String> {
        let first = self.forwarding_app_id();
        first
            .and_then(|id| self.clients.lock().get(&id).cloned())
            .filter(|c| !c.gone.load(Ordering::SeqCst))
            .ok_or_else(|| "no Thurm app that forwards ports is open (or it is too old)".into())
    }

    /// The forwards app `client` has now. Of the active holder's, the ones that came are
    /// `forward_opened`, the ones that went `forward_closed`, with why when the report says;
    /// another app's are only kept.
    fn forwards_reported(&self, app: &Client, report: ext::ForwardsReport) {
        let client = app.id;
        let _ordered = self.ext.forward_events.lock();
        let changed = report.change.get("forward").and_then(|f| f.get("id"));
        let why = report
            .change
            .get("why")
            .and_then(Value::as_str)
            .unwrap_or("closed");
        let old = {
            let mut forwards = self.ext.forwards.lock();
            // Not for an app that went: its forwards went with it.
            if app.gone.load(Ordering::SeqCst) {
                return;
            }
            let entry = forwards.entry(client).or_insert_with(|| ForwardHolder {
                desktop: app.ext_forwards.load(Ordering::Relaxed),
                forwards: Vec::new(),
            });
            let old = std::mem::replace(&mut entry.forwards, report.forwards.clone());
            if pick_forwarding_app(&forwards) != Some(client) {
                return;
            }
            old
        };
        for f in old
            .iter()
            .filter(|f| !report.forwards.iter().any(|n| n.id == f.id))
        {
            let why = if changed.and_then(Value::as_u64) == Some(f.id) {
                why
            } else {
                "closed"
            };
            self.forward_event(FORWARD_CLOSED, f, Some(why));
        }
        for f in report
            .forwards
            .iter()
            .filter(|f| !old.iter().any(|o| o.id == f.id))
        {
            self.forward_event(FORWARD_OPENED, f, None);
        }
    }

    fn forward_event(&self, event: &str, f: &ext::ForwardInfo, why: Option<&str>) {
        let mut extra = json!(f);
        if let Some(why) = why {
            extra["why"] = why.into();
        }
        self.emit(event, None, extra);
    }

    /// Whether a subscriber wants its panes' ports watched: one that named `ports_changed`.
    pub(super) fn ext_watches_ports(&self) -> bool {
        self.ext.registry.lock().named(PORTS_CHANGED)
    }

    /// A change the watch found, for the extension API's subscribers but those in `except`:
    /// the ones that joined at this look, which get every list on their own
    /// ([`Daemon::ext_ports_to`]).
    pub(super) fn ext_ports_changed(&self, event: &Event, except: &[u64]) {
        // `ports_changed` has no `[[on]]` hooks: only the subscribers hear it. Left out: those still
        // waiting for their first lists (they get them on their own, and a change must not come
        // before them). With none, nothing is built.
        let listeners: Vec<u64> = self.ext.registry.lock().listeners(PORTS_CHANGED);
        let joining = self.ext.ports_joining.lock();
        let listeners: Vec<u64> = listeners
            .into_iter()
            .filter(|c| !except.contains(c) && !joining.contains_key(c))
            .collect();
        drop(joining);
        if listeners.is_empty() {
            return;
        }
        if let Some(payload) = self.ports_payload(event) {
            self.send_event(&listeners, &payload);
        }
    }

    /// A list of the watch for `client` alone, which joined it by subscribing: sent as running
    /// already, while it still hears `ports_changed`.
    pub(super) fn ext_ports_to(&self, client: &Client, event: &Event) {
        let reg = self.ext.registry.lock();
        if !reg.has(client.id, PORTS_CHANGED) {
            // Left out: queued again if it is back before the look is done. Under the
            // registry's lock, as a subscription marks it.
            if let Some(missed) = self.ext.ports_joining.lock().get_mut(&client.id) {
                *missed = true;
            }
            return;
        }
        drop(reg);
        if let Some(payload) = self.ports_payload(event) {
            send_ext(client, notice::EVENT, &payload);
        }
    }

    /// The look that sent `joined` their first lists is done: they hear changes now.
    pub(super) fn ext_ports_served(&self, joined: &[u64]) {
        // Tests: a look that takes a while to be done after it sent its lists.
        if !joined.is_empty()
            && let Some(delay) = crate::ports::test_delay("THURM_EXT_SERVED_DELAY_MS")
        {
            std::thread::sleep(delay);
        }
        let reg = self.ext.registry.lock();
        let mut joining = self.ext.ports_joining.lock();
        let mut again = Vec::new();
        for c in joined {
            // Left out by this look and subscribed again since: the next look serves it.
            if joining.remove(c) == Some(true) && reg.has(*c, PORTS_CHANGED) {
                joining.insert(*c, false);
                again.push(*c);
            }
        }
        drop(joining);
        drop(reg);
        for c in again {
            self.ports.rejoin(c);
        }
    }

    /// `ports_changed`'s payload for `event`, with `pane` while the pane is there, and
    /// `initial` when the watch sent it as a list of what was listening already as the
    /// subscriber joined.
    fn ports_payload(&self, event: &Event) -> Option<Value> {
        let Event::PortsChanged {
            pane,
            ports,
            complete,
            initial,
        } = event
        else {
            return None;
        };
        let mut payload = ports_changed(*pane, ports, *complete, *initial);
        if let Some(info) = self.pane(*pane).map(|p| p.state.lock().info.clone()) {
            payload["pane"] = serde_json::to_value(info).unwrap_or_default();
        }
        Some(payload)
    }

    /// Files sent to `pane` landed and their paths were typed there.
    pub(crate) fn files_uploaded(&self, pane: PaneId, paths: Vec<String>) {
        let info = self.pane(pane).map(|p| p.state.lock().info.clone());
        self.emit(
            "files_uploaded",
            info.as_ref(),
            json!({ "id": pane, "paths": paths }),
        );
    }

    /// The registry, to add what `client` provides or hears: refused once the client is gone.
    /// Checked under the registry's lock, which its removal takes after setting `gone`, so a
    /// registration either sees the flag or is cleaned up with the rest.
    fn ext_registry(
        &self,
        client: &Client,
    ) -> Result<parking_lot::MutexGuard<'_, Registry>, String> {
        let reg = self.ext.registry.lock();
        if client.gone.load(Ordering::SeqCst) {
            return Err("this client was disconnected".into());
        }
        Ok(reg)
    }

    /// Every action, for the plugin list.
    pub(super) fn ext_actions(&self) -> Vec<ext::ActionInfo> {
        self.ext.registry.lock().actions()
    }

    /// A [`Request`] answered to its end, including those `handle` answers on a thread of
    /// their own.
    fn answer(self: &Arc<Self>, client: &Arc<Client>, req: Request) -> Result<Response, String> {
        match req {
            Request::Wait {
                pane,
                until,
                timeout_ms,
            } => self
                .wait(client.id, pane, until, timeout_ms)
                .map(Response::Wait),
            Request::Explain { pane } => self.explain(pane).map(Response::Text),
            Request::AgentPrompt {
                pane,
                text,
                wait,
                timeout_ms,
            } => {
                let ticket = self.submit_agent_prompt(pane, &text, timeout_ms)?;
                if !wait {
                    return Ok(Response::AgentPrompt(
                        thurm_proto::AgentPromptOutcome::Submitted,
                    ));
                }
                self.wait_agent_prompt(client.id, pane, ticket)
                    .map(Response::AgentPrompt)
            }
            // Refused by the `request` method before this; anything else asking gets an error,
            // not dispatch's unreachable arm.
            req if req.carries_clipboard() => {
                Err("clipboard requests are answered only as requests of their own".into())
            }
            other => self.dispatch(client, other),
        }
    }

    /// Runs the action `run.name` for `caller` and returns what it returned.
    pub fn run_action(
        self: &Arc<Self>,
        caller: &Client,
        origin: &str,
        run: ext::RunAction,
    ) -> Result<Value, String> {
        // How deep this runs: what the caller says, or more if the caller is itself carrying
        // out actions it was asked to (a provider need not pass its depth on for the limit to
        // hold).
        let depth = run.depth.max(self.ext_depth_of(caller, run.invocation));
        if depth >= MAX_DEPTH {
            return Err(format!(
                "actions ran one another {MAX_DEPTH} deep: stopped at {:?}",
                run.name
            ));
        }
        let entry = self
            .ext
            .registry
            .lock()
            .get(&run.name)
            .cloned()
            .ok_or_else(|| format!("no action named {:?}", run.name))?;
        let pane = if run.no_pane {
            None
        } else {
            run.pane.or_else(|| self.focused_pane())
        };
        let origin_client = self
            .ext_origin_of(caller, run.invocation)
            .or(Some(caller.id));
        let origin_is_isolated = origin_client
            .and_then(|oid| self.clients.lock().get(&oid).cloned())
            .is_some_and(|orig| {
                !orig.ext_ui.load(Ordering::Relaxed)
                    && (orig.remote_ext_ui.load(Ordering::Relaxed)
                        || orig.mobile_ext_ui.load(Ordering::Relaxed)
                        || orig.mobile.load(Ordering::Relaxed)
                        || orig.widget_actions.load(Ordering::Relaxed)
                        || client_is_remote(&orig))
            });
        match entry.provider {
            Provider::Config => {
                if caller.remote_ext_ui.load(Ordering::Relaxed)
                    || caller.mobile_ext_ui.load(Ordering::Relaxed)
                    || ((caller.mobile.load(Ordering::Relaxed)
                        || caller.widget_actions.load(Ordering::Relaxed))
                        && !caller.ext_ui.load(Ordering::Relaxed))
                    || client_is_remote(caller)
                    || !caller.is_local_peer()
                    || origin_is_isolated
                {
                    return Err(format!(
                        "{:?} is a configured host command and cannot be run remotely",
                        run.name
                    ));
                }
                self.run_command(&run.name, pane).map(|_| Value::Null)
            }
            Provider::Client(id) => {
                let client = self
                    .clients
                    .lock()
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| format!("{} is gone", entry.info.source))?;
                // Remote, mobile, and web callers must never invoke this host's local desktop GUI actions.
                if (caller.remote_ext_ui.load(Ordering::Relaxed)
                    || caller.mobile_ext_ui.load(Ordering::Relaxed)
                    || ((caller.mobile.load(Ordering::Relaxed)
                        || caller.widget_actions.load(Ordering::Relaxed))
                        && !caller.ext_ui.load(Ordering::Relaxed))
                    || client_is_remote(caller)
                    || origin_is_isolated)
                    && client.ext_ui.load(Ordering::Relaxed)
                {
                    return Err(format!(
                        "{:?} is a desktop app action on this host and cannot be run remotely",
                        run.name
                    ));
                }
                let (qid, rx) = self.ext_question(id, depth + 1, false, origin_client);
                // A provider that left before the question was there to be dropped with it.
                if client.gone.load(Ordering::SeqCst) {
                    self.ext.pending.lock().remove(&qid);
                    return Err(format!(
                        "{} went away before it answered",
                        entry.info.source
                    ));
                }
                let invoke = ext::Invoke {
                    id: qid,
                    name: run.name.clone(),
                    args: run.args,
                    ctx: ext::Context {
                        pane,
                        origin: origin.to_owned(),
                        depth: depth + 1,
                        // Another host's pane is the reason for none.
                        remote: run.remote.filter(|_| pane.is_none()),
                        selection: run.selection,
                        file: run.file,
                    },
                };
                send_ext(&client, notice::ACTION_INVOKE, &json!(invoke));
                self.ext_wait(qid, &rx, &entry.info.source, caller)
                    .map_err(|(e, _)| e)
            }
        }
    }

    /// A new question to client `to`: its id, and where the answer comes.
    fn ext_question(
        &self,
        to: u64,
        depth: u32,
        is_forward: bool,
        origin_client: Option<u64>,
    ) -> (u64, Receiver<ext::Reply>) {
        let id = self.ext.next.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = bounded(1);
        self.ext.pending.lock().insert(
            id,
            Pending {
                to,
                depth,
                is_forward,
                origin_client,
                tx,
            },
        );
        (id, rx)
    }

    /// Waits for the answer to question `id`; gives up when `caller`, who waits for it, is gone.
    /// On error, returns `(message, needs_ui_cancel)`: `Disconnected` skips `UI_CANCEL` because
    /// the receiver either left or was already cancelled by handover.
    fn ext_wait(
        &self,
        id: u64,
        rx: &Receiver<ext::Reply>,
        who: &str,
        caller: &Client,
    ) -> Result<Value, (String, bool)> {
        self.ext_wait_with_timeout(id, rx, who, caller, REPLY_TIMEOUT)
    }

    /// Waits up to `timeout` for the answer to question `id`; gives up when `caller` leaves.
    fn ext_wait_with_timeout(
        &self,
        id: u64,
        rx: &Receiver<ext::Reply>,
        who: &str,
        caller: &Client,
        timeout: Duration,
    ) -> Result<Value, (String, bool)> {
        let deadline = std::time::Instant::now() + timeout.min(REPLY_TIMEOUT);
        let reply = loop {
            let step = deadline
                .saturating_duration_since(std::time::Instant::now())
                .min(Duration::from_millis(200));
            match rx.recv_timeout(step) {
                Err(crossbeam_channel::RecvTimeoutError::Timeout)
                    if std::time::Instant::now() < deadline =>
                {
                    if caller.gone.load(Ordering::SeqCst) {
                        self.ext.pending.lock().remove(&id);
                        return Err(("the caller went away".into(), true));
                    }
                }
                other => break other,
            }
        };
        self.ext.pending.lock().remove(&id);
        match reply {
            Ok(ext::Reply { error: Some(e), .. }) => Err((e, true)),
            Ok(r) => Ok(r.result),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                Err((format!("{who} did not answer"), true))
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                Err((format!("{who} went away before it answered"), false))
            }
        }
    }

    /// How deep an action `client` is carrying out: invocation `from`'s, when it names one it
    /// was asked to carry out, else the deepest one; 0 when none.
    fn ext_depth_of(&self, client: &Client, from: Option<u64>) -> u32 {
        let pending = self.ext.pending.lock();
        if let Some(p) = from
            .and_then(|id| pending.get(&id))
            .filter(|p| p.to == client.id)
        {
            return p.depth;
        }
        pending
            .values()
            .filter(|p| p.to == client.id)
            .map(|p| p.depth)
            .max()
            .unwrap_or(0)
    }

    /// Client id that originated the action invocation `client` is currently carrying out.
    /// Uses `from` when given, else succeeds when every active invocation on `client` shares one
    /// origin (so process plugins that do not pass `invocation` still route unambiguously).
    fn ext_origin_of(&self, client: &Client, from: Option<u64>) -> Option<u64> {
        let pending = self.ext.pending.lock();
        if let Some(id) = from {
            return pending
                .get(&id)
                .filter(|p| p.to == client.id)
                .and_then(|p| p.origin_client);
        }
        let mut found: Option<u64> = None;
        for p in pending.values().filter(|p| p.to == client.id) {
            let origin = p.origin_client?;
            match found {
                None => found = Some(origin),
                Some(prev) if prev == origin => {}
                Some(_) => return None,
            }
        }
        found
    }

    fn ext_origin_client(&self, client: &Client, from: Option<u64>) -> Option<Arc<Client>> {
        let id = self.ext_origin_of(client, from)?;
        self.clients.lock().get(&id).cloned()
    }

    fn ext_origin_ui_client(&self, client: &Client, from: Option<u64>) -> Option<Arc<Client>> {
        self.ext_origin_client(client, from).filter(|c| {
            !c.gone.load(Ordering::Relaxed)
                && (c.ext_ui.load(Ordering::Relaxed)
                    || c.remote_ext_ui.load(Ordering::Relaxed)
                    || c.mobile_ext_ui.load(Ordering::Relaxed))
        })
    }

    fn resolve_origin_ui(&self, caller: &Client, from: Option<u64>) -> OriginUi {
        if let Some(origin) = self
            .ext_origin_client(caller, from)
            .filter(|c| !c.gone.load(Ordering::Relaxed))
        {
            if origin.ext_ui.load(Ordering::Relaxed)
                || origin.remote_ext_ui.load(Ordering::Relaxed)
                || origin.mobile_ext_ui.load(Ordering::Relaxed)
            {
                return OriginUi::Target(origin);
            }
            if is_non_promptable_web_or_mobile(&origin) {
                return OriginUi::Unsupported;
            }
        }
        if is_non_promptable_web_or_mobile(caller) {
            return OriginUi::Unsupported;
        }
        OriginUi::None
    }

    /// An answer from client `from` to one of its questions; answers to someone else's are
    /// dropped.
    pub(super) fn ext_reply(&self, from: u64, reply: ext::Reply) {
        let mut pending = self.ext.pending.lock();
        if pending.get(&reply.id).is_some_and(|p| p.to == from)
            && let Some(Pending { tx, .. }) = pending.remove(&reply.id)
        {
            let _ = tx.send(reply);
        }
    }

    /// Forgets what `client` provided, heard and was asked.
    pub(super) fn ext_client_gone(&self, client: u64) {
        // Dropping the senders ends the waits on them.
        self.ext.pending.lock().retain(|_, p| p.to != client);
        // An app's forwards end with it; when it was the first, the next app's are plugins'
        // now. Their events go out before any report of the next app changes them.
        let ordered = self.ext.forward_events.lock();
        // The lists' lock is taken before the next app holds them, as a report takes it before
        // it asks who holds them: a report of the next app is heard as the holder's only after
        // the handover, which then does not tell it again.
        let mut all = self.ext.remote_ports.lock();
        let (first, gone, next, next_app) = {
            let mut forwards = self.ext.forwards.lock();
            let first = pick_forwarding_app(&forwards) == Some(client);
            let gone = forwards
                .remove(&client)
                .filter(|_| first)
                .map(|h| h.forwards);
            let next_app = pick_forwarding_app(&forwards).filter(|_| first);
            let next = next_app.and_then(|id| forwards.get(&id).map(|h| h.forwards.clone()));
            (first, gone, next, next_app)
        };
        // Tests: a handover that takes a while, for a report of the next app meanwhile.
        if next_app.is_some()
            && let Some(delay) = crate::ports::test_delay("THURM_EXT_HANDOVER_DELAY_MS")
        {
            std::thread::sleep(delay);
        }
        // The panes only the app that held plugins' lists knew of: no one tells of them now.
        // Under the lists' lock, as their reports: the next app's newer lists come after.
        {
            let had = all.remove(&client).unwrap_or_default();
            let next_has = next_app.and_then(|a| all.get(&a));
            let ended: Vec<(String, u64)> = had
                .iter()
                .filter(|(k, list)| {
                    first && !list.is_known_empty() && !next_has.is_some_and(|n| n.contains_key(*k))
                })
                .map(|(k, _)| k.clone())
                .collect();
            self.remote_lists_ended(&ended);
            // The remote lists heard from now on are that app's. Plugins heard the first app's:
            // a pane the next one lists the same is no news; any other list goes as that app
            // had it, a change or running already, as its host's daemon said.
            let mut news = Vec::new();
            for ((host, pane), list) in next_has.into_iter().flatten() {
                let heard = had.get(&(host.clone(), *pane));
                if heard.is_some_and(|h| h.ports == list.ports && h.complete == list.complete) {
                    continue;
                }
                // A pane plugins never heard of that listens on nothing: no news either.
                if heard.is_none() && list.is_known_empty() {
                    continue;
                }
                news.push(remote_payload(host, *pane, list, list.initial));
            }
            self.deliver_ports(news);
            // The next app holds plugins' lists now: its empty panes were said, or are no news.
            if let Some(lists) = next_app.and_then(|a| all.get_mut(&a)) {
                lists.retain(|_, list| !list.is_known_empty());
            }
        }
        drop(all);
        // Tests: an app gone takes a while to tell of the next app's forwards.
        if next.as_ref().is_some_and(|n| !n.is_empty())
            && let Some(delay) = crate::ports::test_delay("THURM_EXT_FORWARD_EVENT_DELAY_MS")
        {
            std::thread::sleep(delay);
        }
        for f in gone.iter().flatten() {
            self.forward_event(FORWARD_CLOSED, f, Some("app"));
        }
        for f in next.iter().flatten() {
            self.forward_event(FORWARD_OPENED, f, None);
        }
        drop(ordered);
        let (changed, watched) = {
            let mut registry = self.ext.registry.lock();
            let watched = registry.has(client, PORTS_CHANGED);
            (registry.client_gone(client), watched)
        };
        if changed {
            self.actions_changed();
        }
        // The last to hear of ports may have gone without unsubscribing: the watch sees whether
        // to go on, as on `events.unsubscribe`.
        if watched {
            self.ports.poke();
        }
        // After the registry's cleanup: a subscription under way holds the registry's lock while
        // it marks the client as joining, so it is done by now, and its mark goes too.
        self.ext.ports_joining.lock().remove(&client);
        let removed_widgets = self.ext.widgets.lock().client_gone(client);
        if let Some(notice) = removed_widgets {
            self.broadcast_widgets_changed(&notice);
        }
        let gone_blocks = {
            let _lifecycle = self.ext.blocks_lifecycle_lock.lock();
            let gone_blocks = self.ext.blocks.lock().client_gone(client);
            for d in &gone_blocks.disconnected {
                let mut payload = json!(d);
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("reloading".into(), json!(true));
                }
                self.broadcast_blocks_notice(notice::BLOCK_CLOSED, &payload);
            }
            for c in &gone_blocks.closed {
                self.broadcast_blocks_notice(notice::BLOCK_CLOSED, &json!(c));
            }
            if let Some(ref tc) = gone_blocks.types_changed {
                self.broadcast_blocks_notice(notice::BLOCK_TYPES_CHANGED, &json!(tc));
            }
            gone_blocks
        };
        if gone_blocks.persist_needed
            && let Err(e) = self.persist_blocks()
        {
            log::warn!("{e}");
        }
        self.ext.lenses.lock().client_gone(client);
    }

    fn live_client(&self, id: u64) -> Option<Arc<Client>> {
        self.clients
            .lock()
            .get(&id)
            .cloned()
            .filter(|c| !c.gone.load(Ordering::Relaxed))
    }

    fn persist_blocks(&self) -> Result<(), String> {
        // Lock order: blocks_save_lock -> blocks (brief snapshot only, released before disk I/O).
        // Serializing the snapshot after acquiring blocks_save_lock prevents stale-snapshot overwrites
        // and publishes `pending_on_disk` before releasing the registry lock for I/O.
        let _guard = self.ext.blocks_save_lock.lock();
        let (bytes, keys) = self
            .ext
            .blocks
            .lock()
            .snapshot_persisted_for_write()
            .map_err(|e| format!("failed to encode plugin blocks: {e}"))?;
        match blocks::write_blocks_file(&self.state_dir, &bytes) {
            Ok(()) => {
                self.ext
                    .blocks
                    .lock()
                    .finish_persisted_write(keys, blocks::WriteFinish::Synced);
                Ok(())
            }
            Err(blocks::WriteBlocksError::PostRenameSync(e)) => {
                // Rename succeeded, so the new snapshot IS live on disk, but keep dir-sync debt
                // dirty so a retried close attempts durability again.
                self.ext
                    .blocks
                    .lock()
                    .finish_persisted_write(keys, blocks::WriteFinish::RenamedNeedsSync);
                Err(format!(
                    "failed to sync plugin blocks directory after rename: {e}"
                ))
            }
            Err(blocks::WriteBlocksError::PreRename(e)) => {
                self.ext
                    .blocks
                    .lock()
                    .finish_persisted_write(keys, blocks::WriteFinish::FailedBeforeRename);
                Err(format!("failed to persist plugin blocks: {e}"))
            }
        }
    }

    fn broadcast_blocks_notice(&self, name: &str, payload: &Value) {
        let clients: Vec<Arc<Client>> = {
            self.clients
                .lock()
                .values()
                .filter(|c| client_receives_blocks_notice(c))
                .cloned()
                .collect()
        };
        for c in clients {
            send_ext(&c, name, payload);
        }
    }

    fn broadcast_blocks_notice_with_initiator(
        &self,
        name: &str,
        neutral_payload: &Value,
        initiator_id: u64,
        initiator_payload: &Value,
    ) {
        let clients: Vec<Arc<Client>> = {
            self.clients
                .lock()
                .values()
                .filter(|c| client_receives_blocks_notice(c))
                .cloned()
                .collect()
        };
        for c in clients {
            if c.id == initiator_id {
                send_ext(&c, name, initiator_payload);
            } else {
                send_ext(&c, name, neutral_payload);
            }
        }
    }

    fn broadcast_lenses_notice(&self, name: &str, payload: &Value) {
        let clients: Vec<Arc<Client>> = {
            self.clients
                .lock()
                .values()
                .filter(|c| {
                    !c.gone.load(Ordering::Relaxed)
                        && !c.is_share_or_pending()
                        && (c.ext.load(Ordering::Relaxed)
                            || c.ext_ui.load(Ordering::Relaxed)
                            || c.remote_ext_ui.load(Ordering::Relaxed)
                            || c.mobile_ext_ui.load(Ordering::Relaxed)
                            || c.widget_actions.load(Ordering::Relaxed))
                })
                .cloned()
                .collect()
        };
        for c in clients {
            send_ext(&c, name, payload);
        }
    }

    /// Evaluates matching plugin or built-in command lens on already-extracted,
    /// concealed-blanked command block output captured at the exact `CommandFinished` boundary.
    ///
    /// MUST be called with `pane.state` unlocked so parsing and dispatch never block hot locks.
    pub(super) fn evaluate_command_lens(
        &self,
        pane: &super::Pane,
        snap_epoch: u64,
        snap: thurm_term::CommandLensSnapshot,
    ) {
        if snap.block_id == 0 {
            return;
        }
        let Some(command) = snap.command_line.as_deref() else {
            return;
        };
        let (enabled, disabled) = {
            let cfg = self.config.read();
            (cfg.terminal.command_lenses, cfg.terminal.disabled_lenses.clone())
        };
        if !enabled {
            return;
        }
        let Some(cmd) = thurm_lens::normalize_command(command) else {
            return;
        };
        let plugin_match = self.ext.lenses.lock().match_plugin(&cmd.line, &disabled);
        if let Some(matched) = plugin_match {
            let invoke_lines: Vec<ext::LensInvokeLine> = snap
                .lines
                .into_iter()
                .take(ext::LENS_MAX_INVOKE_LINES)
                .map(|l| ext::LensInvokeLine {
                    text: l.text,
                    links: l
                        .links
                        .into_iter()
                        .filter_map(|lnk| {
                            let url = thurm_lens::validate_osc8_url(&lnk.url)?;
                            Some(ext::LensInvokeLink {
                                url,
                                start_col: lnk.start_col,
                                end_col: lnk.end_col,
                            })
                        })
                        .collect(),
                })
                .collect();
            if let Some(owner) = self.live_client(matched.owner_client_id) {
                let _notice_guard = self.ext.lenses_notice_lock.lock();
                let recorded = if !pane.lens_active()
                    || pane.lens_epoch.load(Ordering::Acquire) != snap_epoch
                {
                    false
                } else {
                    let (cur_enabled, cur_disabled) = {
                        let cfg = self.config.read();
                        (cfg.terminal.command_lenses, cfg.terminal.disabled_lenses.clone())
                    };
                    if !cur_enabled || cur_disabled.iter().any(|d| d == &matched.lens_id) {
                        false
                    } else {
                        let mut lenses = self.ext.lenses.lock();
                        if owner.gone.load(Ordering::SeqCst) {
                            false
                        } else {
                            lenses.record_pending(
                                pane.id,
                                snap.block_id,
                                matched.owner_client_id,
                                matched.lens_id.clone(),
                                snap.exit_code,
                                std::time::Instant::now(),
                            );
                            true
                        }
                    }
                };
                if recorded {
                    // Never expose command arguments to extensions: they may hold secrets.
                    let payload = ext::LensInvokeParse {
                        pane: pane.id,
                        block_id: snap.block_id,
                        lens_id: matched.lens_id,
                        command: cmd.program,
                        exit_code: snap.exit_code,
                        lines: invoke_lines,
                    };
                    send_ext(&owner, notice::LENS_INVOKE_PARSE, &json!(payload));
                }
            }
            return;
        }
        let Some(builtin) = thurm_lens::match_builtin(&cmd, &disabled) else {
            return;
        };
        let lens_lines: Vec<thurm_lens::LensLine> = snap
            .lines
            .into_iter()
            .map(|l| thurm_lens::LensLine {
                text: l.text,
                links: l
                    .links
                    .into_iter()
                    .filter_map(|lnk| {
                        let url = thurm_lens::validate_osc8_url(&lnk.url)?;
                        Some(thurm_lens::LensLink {
                            url,
                            start_col: lnk.start_col,
                            end_col: lnk.end_col,
                        })
                    })
                    .collect(),
                tab_fields: l.tab_fields,
            })
            .collect();
        let Some(nodes) = thurm_lens::run_builtin(builtin, &cmd, &lens_lines, snap.exit_code) else {
            return;
        };
        let view = ext::LensView {
            pane: pane.id,
            block_id: snap.block_id,
            lens_id: builtin.id.to_owned(),
            title: builtin.title.to_owned(),
            exit_code: snap.exit_code,
            nodes,
            updated_seq: 0,
        };
        let _notice_guard = self.ext.lenses_notice_lock.lock();
        if !pane.lens_active() || pane.lens_epoch.load(Ordering::Acquire) != snap_epoch {
            return;
        }
        let (cur_enabled, cur_disabled) = {
            let cfg = self.config.read();
            (cfg.terminal.command_lenses, cfg.terminal.disabled_lenses.clone())
        };
        if !cur_enabled || cur_disabled.iter().any(|d| d == builtin.id) {
            return;
        }
        let stored = match self.ext.lenses.lock().store_builtin(view) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("builtin lens {} rejected: {e}", builtin.id);
                return;
            }
        };
        self.broadcast_lenses_notice(notice::LENS_UPDATED, &json!(stored));
    }

    pub(super) fn clear_pane_lenses(&self, pane: PaneId) {
        let _notice_guard = self.ext.lenses_notice_lock.lock();
        let cleared = self.ext.lenses.lock().clear_pane(pane);
        if let Some(cleared) = cleared {
            self.broadcast_lenses_notice(notice::LENS_CLEARED, &json!(cleared));
        }
    }

    /// Marks a pane quarantined for lenses and advances its epoch under `lenses_notice_lock` so
    /// an admitted publication completes before `PaneClosed` and later commits see the new epoch.
    /// Callers holding `pane.state` preserve the `pane.state -> lenses_notice_lock` lock order.
    pub(super) fn quarantine_pane_lenses(&self, pane: &super::Pane) {
        let _notice_guard = self.ext.lenses_notice_lock.lock();
        pane.lens_quarantined.store(true, Ordering::Release);
        pane.lens_epoch.fetch_add(1, Ordering::Release);
    }

    pub(super) fn retain_pane_lenses(&self, pane: PaneId, surviving_ids: &[u64]) {
        let _notice_guard = self.ext.lenses_notice_lock.lock();
        let notices = self.ext.lenses.lock().retain_pane(pane, surviving_ids);
        for notice in notices {
            self.broadcast_lenses_notice(notice::LENS_CLEARED, &json!(notice));
        }
    }

    fn broadcast_widgets_changed(&self, notice: &ext::WidgetsChangedNotice) {
        let clients: Vec<Arc<Client>> = {
            self.clients
                .lock()
                .values()
                .filter(|c| {
                    !c.gone.load(Ordering::Relaxed)
                        && (c.ext.load(Ordering::Relaxed)
                            || c.ext_ui.load(Ordering::Relaxed)
                            || c.remote_ext_ui.load(Ordering::Relaxed)
                            || c.mobile_ext_ui.load(Ordering::Relaxed)
                            || c.widget_actions.load(Ordering::Relaxed))
                })
                .cloned()
                .collect()
        };
        if clients.is_empty() {
            return;
        }
        let payload = serde_json::to_value(notice).unwrap_or_default();
        for c in clients {
            send_ext(&c, notice::UI_WIDGETS_CHANGED, &payload);
        }
    }

    /// The config's `[[commands]]` as actions; called whenever the config is applied.
    pub(super) fn ext_config_applied(&self) {
        let commands = { self.config.read().commands.clone() };
        self.ext.registry.lock().set_config(&commands);
        // Serialize pending-job pruning with in-flight lens dispatches and LENSES_RENDER checks.
        {
            let _notice_guard = self.ext.lenses_notice_lock.lock();
            let (lenses_enabled, disabled_lenses) = {
                let cfg = self.config.read();
                (
                    cfg.terminal.command_lenses,
                    cfg.terminal.disabled_lenses.clone(),
                )
            };
            self.ext
                .lenses
                .lock()
                .prune_disabled_pending(lenses_enabled, &disabled_lenses);
        }
        self.actions_changed();
    }

    /// Tells the clients that use the extension API to read the actions again.
    fn actions_changed(&self) {
        let clients: Vec<_> = self.clients.lock().values().cloned().collect();
        for c in clients {
            if c.ext.load(Ordering::Relaxed) || c.mobile_ext_ui.load(Ordering::Relaxed) {
                send_ext(&c, notice::ACTIONS_CHANGED, &json!({}));
            }
        }
    }

    /// Tells desktop UI apps to enter `mode` (or leave any active mode when `None`).
    fn send_mode_change(&self, mode: Option<&str>) {
        let clients: Vec<_> = self.clients.lock().values().cloned().collect();
        let payload = json!({ "mode": mode });
        for c in clients {
            if c.ext_ui.load(Ordering::Relaxed) {
                send_ext(&c, notice::MODE_CHANGE, &payload);
            }
        }
    }

    /// An event of the daemon's own: the `[[on]]` hooks for it run, and the clients that
    /// subscribed hear it. `extra` is merged into the payload, beside `event` and `pane`.
    pub(super) fn emit(&self, event: &str, pane: Option<&PaneInfo>, extra: Value) {
        self.emit_with_private(event, pane, extra, Value::Null);
    }

    /// [`Daemon::emit`], with `private` added for the `[[on]]` hooks only: the user's own
    /// commands may see what other clients must not (a command line may hold a secret).
    pub(super) fn emit_with_private(
        &self,
        event: &str,
        pane: Option<&PaneInfo>,
        extra: Value,
        private: Value,
    ) {
        let hooks = thurm_config::HookEvent::parse(event).is_some_and(|e| {
            let secs = extra
                .get("duration_secs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.config
                .read()
                .hooks(e)
                .any(|h| e != thurm_config::HookEvent::CommandFinished || secs >= h.min_secs)
        });
        let listeners = self.ext.registry.lock().listeners(event);
        if !hooks && listeners.is_empty() {
            return;
        }
        let mut payload = json!({ "event": event });
        if let Some(info) = pane {
            payload["pane"] = serde_json::to_value(info).unwrap_or_default();
        }
        if let (Some(p), Value::Object(extra)) = (payload.as_object_mut(), extra) {
            p.extend(extra);
        }
        if hooks && let (Some(e), Some(info)) = (thurm_config::HookEvent::parse(event), pane) {
            let mut hook_payload = payload.clone();
            if let (Some(p), Value::Object(private)) = (hook_payload.as_object_mut(), private) {
                p.extend(private);
            }
            self.run_hooks(e, info, &hook_payload);
        }
        self.send_event(&listeners, &payload);
    }

    /// Sends `payload` to the clients that subscribed to `event`.
    fn deliver_event(&self, event: &str, payload: &Value) {
        let listeners = self.ext.registry.lock().listeners(event);
        self.send_event(&listeners, payload);
    }

    fn send_event(&self, listeners: &[u64], payload: &Value) {
        if listeners.is_empty() {
            return;
        }
        // Not under the clients lock: sending can take a while.
        let targets: Vec<Arc<Client>> = {
            let clients = self.clients.lock();
            listeners
                .iter()
                .filter_map(|id| clients.get(id).cloned())
                .collect()
        };
        for c in targets {
            send_ext(&c, notice::EVENT, payload);
        }
    }

    /// Events that are a client message too, heard by the extension API's subscribers.
    pub(super) fn emit_for(&self, event: &Event) {
        match event {
            Event::PaneInfo(info) => self.emit("pane_changed", Some(info), json!({})),
            Event::PaneClosed { pane } => self.emit("pane_closed", None, json!({ "id": pane })),
            Event::Bell { pane } => self.emit("bell", None, json!({ "id": pane })),
            Event::Notify {
                pane, title, body, ..
            }
            | Event::NotifyPrompt {
                pane, title, body, ..
            }
            | Event::NotifyPromptV2 {
                pane, title, body, ..
            } => self.emit(
                "notification",
                None,
                json!({ "id": pane, "title": title, "body": body }),
            ),
            Event::ConfigReloaded => self.emit("config_reloaded", None, json!({})),
            _ => {}
        }
    }

    /// The pane focused in a UI now, else the one focused last.
    pub(super) fn focused_pane(&self) -> Option<PaneId> {
        let history = self
            .focus
            .lock()
            .history(|p| self.pane(p).is_some(), std::time::Instant::now());
        history
            .iter()
            .find(|r| r.focused)
            .or(history.first())
            .map(|r| r.pane)
    }

    /// `panes.open`: a new pane, shown as asked.
    fn open_pane(
        self: &Arc<Self>,
        caller: &Client,
        invocation: Option<u64>,
        open: ext::OpenPane,
    ) -> Result<Value, String> {
        use thurm_proto::{SplitDir, UiCommand};
        let split = match open.split.as_deref() {
            None => None,
            Some("right") => Some(SplitDir::Right),
            Some("down") => Some(SplitDir::Down),
            Some("left") => Some(SplitDir::Left),
            Some("up") => Some(SplitDir::Up),
            Some(other) => {
                return Err(format!("split {other:?}: use right, down, left or up"));
            }
        };
        let target = open.target.or_else(|| self.focused_pane());
        let place = float_place(&open, target, |p| self.pane(p).is_some())?;
        let origin = self
            .ext_origin_client(caller, invocation)
            .filter(|c| !c.gone.load(Ordering::Relaxed));
        let origin_remote_ui = origin
            .as_ref()
            .filter(|c| c.remote_ext_ui.load(Ordering::Relaxed))
            .cloned();
        let origin_isolated_ui = is_isolated_web_or_mobile(origin.as_deref().unwrap_or(caller));
        let pane = self
            .create_pane(
                CreatePane {
                    command: (!open.command.is_empty()).then_some(open.command),
                    cwd: open.cwd,
                    env: open.env.into_iter().collect(),
                    agent_preset: open.agent,
                    inherit_cwd_from: target,
                    hold: open.hold,
                    ..Default::default()
                },
                None,
            )
            .map_err(|e| e.to_string())?;
        if open.detached || origin_isolated_ui {
            return Ok(json!({ "pane": pane, "shown": false }));
        }
        let send_ui = |cmd: UiCommand| match &origin_remote_ui {
            Some(remote_app) => self.send_layout_ui_to(remote_app, cmd),
            None => self.layout_ui(cmd),
        };
        let floating = UiCommand::OpenFloating {
            pane,
            target,
            background: open.background,
        };
        if let Some(place) = place {
            let at = UiCommand::OpenFloatingAt {
                pane,
                target,
                place,
                background: open.background,
            };
            // An app from before `OpenFloatingAt` floats it where new floating panes go.
            let shown = match send_ui(at) {
                Err(e) if e == thurm_proto::UI_TOO_OLD => send_ui(floating),
                other => other,
            }
            .is_ok();
            return Ok(json!({ "pane": pane, "shown": shown }));
        }
        let cmd = if open.float {
            floating
        } else {
            UiCommand::Open {
                pane,
                split,
                target,
                new_window: open.window,
                percent: open.percent,
                background: open.background,
            }
        };
        let shown = match send_ui(cmd) {
            Ok(_) => true,
            // An app from before `Open` shows a split or a tab with the plain commands; a
            // floating pane it cannot show, and stays unshown rather than misplaced.
            Err(e)
                if e == thurm_proto::UI_TOO_OLD
                    && !open.float
                    && (origin_remote_ui.is_some() || self.has_ui_clients()) =>
            {
                let plain = match split {
                    Some(dir) => UiCommand::Split { target, pane, dir },
                    None => UiCommand::NewTab {
                        pane,
                        new_window: open.window,
                    },
                };
                if let Some(remote_app) = &origin_remote_ui {
                    remote_app.send(ServerMessage::Event(Event::Ui(plain)));
                } else {
                    self.broadcast(Event::Ui(plain), true);
                }
                true
            }
            Err(_) => false,
        };
        Ok(json!({ "pane": pane, "shown": shown }))
    }

    fn ui_client_rank(c: &Client) -> u8 {
        if c.ext_ui.load(Ordering::Relaxed) {
            0
        } else if c.remote_ext_ui.load(Ordering::Relaxed) {
            1
        } else {
            2
        }
    }

    fn ui_clients(&self) -> Vec<Arc<Client>> {
        self.clients
            .lock()
            .values()
            .filter(|c| {
                !c.gone.load(Ordering::Relaxed)
                    && (c.ext_ui.load(Ordering::Relaxed)
                        || c.remote_ext_ui.load(Ordering::Relaxed)
                        || c.mobile_ext_ui.load(Ordering::Relaxed))
            })
            .cloned()
            .collect()
    }

    fn pick_ui_client(clients: Vec<Arc<Client>>, focused: &[u64]) -> Option<Arc<Client>> {
        clients.into_iter().min_by_key(|c| {
            let is_focused = focused.contains(&c.id);
            (!is_focused, Self::ui_client_rank(c), c.id)
        })
    }

    /// The app that shows plugins' UI: focused over unfocused, then local desktop over remote
    /// desktop over mobile, tie-broken deterministically by client id.
    pub(super) fn ui_client(&self) -> Option<Arc<Client>> {
        let clients = self.ui_clients();
        let focused = self.focus.lock().focused_clients();
        Self::pick_ui_client(clients, &focused)
    }

    /// The app that shows a toast over `pane`, preferring an eligible client whose active pane is
    /// `pane` (local desktop before remote desktop before mobile, lowest client id), else falling
    /// back to [`Self::ui_client`].
    fn toast_client(&self, pane: Option<PaneId>) -> Option<Arc<Client>> {
        let clients = self.ui_clients();
        if let Some(p) = pane
            && let Some(target) = clients
                .iter()
                .filter(|c| c.active_panes.lock().focused == Some(p))
                .min_by_key(|c| (Self::ui_client_rank(c), c.id))
                .cloned()
        {
            return Some(target);
        }
        let focused = self.focus.lock().focused_clients();
        Self::pick_ui_client(clients, &focused)
    }

    /// A short message over `pane` (the focused one), or in the log without an app to show it.
    pub(super) fn toast(&self, text: String, pane: Option<PaneId>) {
        self.toast_for(text, pane, None);
    }

    fn toast_for(&self, text: String, pane: Option<PaneId>, origin: Option<Arc<Client>>) {
        match origin.or_else(|| self.toast_client(pane)) {
            Some(c) => {
                let id = self.ext.next.fetch_add(1, Ordering::Relaxed) + 1;
                let req = ext::UiRequest::Toast { id, text, pane };
                send_ext(&c, notice::UI_REQUEST, &json!(req));
            }
            None => log::info!("toast: {text}"),
        }
    }

    /// Asks the app to show `make(id)` and waits for the user's answer.
    fn ask_ui(
        &self,
        caller: &Client,
        invocation: Option<u64>,
        make: impl FnOnce(u64) -> ext::UiRequest,
    ) -> Result<Value, String> {
        let app = match self.resolve_origin_ui(caller, invocation) {
            OriginUi::Target(app) => app,
            OriginUi::Unsupported => {
                return Err("this interactive prompt is not supported from the web client".into());
            }
            OriginUi::None => self
                .ui_client()
                .ok_or("no Thurm window is open to ask in (or the app is too old)")?,
        };
        self.ask(&app, caller, false, make)
    }

    /// The app that opens a URL or file for `caller`: the app that invoked the current action
    /// first, then the app that last focused `pane` (so a CLI command like `thurm open` in a
    /// remote pane routes to the remote viewer even when a local app is also connected), then any
    /// app currently showing `pane`, else [`Self::ui_client`].
    pub(super) fn open_ui_client(
        &self,
        caller: &Client,
        invocation: Option<u64>,
        pane: Option<PaneId>,
    ) -> Option<Arc<Client>> {
        if let Some(origin) = self.ext_origin_ui_client(caller, invocation) {
            return Some(origin);
        }
        let clients = self.ui_clients();
        if let Some(p) = pane {
            let last = self.focus.lock().last_client(p);
            if let Some(id) = last
                && let Some(c) = clients.iter().find(|c| c.id == id)
            {
                return Some(c.clone());
            }
            if let Some(target) = clients
                .iter()
                .filter(|c| c.active_panes.lock().focused == Some(p))
                .min_by_key(|c| (Self::ui_client_rank(c), c.id))
                .cloned()
            {
                return Some(target);
            }
        }
        let focused = self.focus.lock().focused_clients();
        Self::pick_ui_client(clients, &focused)
    }

    fn is_desktop_ui_client(c: &Client) -> bool {
        !c.gone.load(Ordering::Relaxed)
            && !c.mobile.load(Ordering::Relaxed)
            && !c.share_pending.load(Ordering::Relaxed)
            && !c.share_authenticated.load(Ordering::Relaxed)
            && (c.ui.load(Ordering::Relaxed)
                || c.passive_ui.load(Ordering::Relaxed)
                || c.ext_ui.load(Ordering::Relaxed)
                || c.remote_ext_ui.load(Ordering::Relaxed))
    }

    fn is_open_app_ui_client(c: &Client) -> bool {
        Self::is_desktop_ui_client(c)
            && (c.ext_ui.load(Ordering::Relaxed) || c.remote_ext_ui.load(Ordering::Relaxed))
            && c.ext_open_app.load(Ordering::Relaxed)
    }

    /// Selects the pane's intended non-mobile desktop UI client (including older desktops without
    /// extension UI support), then verifies it supports [`thurm_proto::CAP_EXT_OPEN_APP`]. Never
    /// routes to mobile clients or redirects an older desktop's pane to a different Mac.
    pub(super) fn open_app_ui_client(
        &self,
        pane: Option<PaneId>,
        app_name: &str,
    ) -> Result<Arc<Client>, String> {
        let desktops: Vec<Arc<Client>> = self
            .clients
            .lock()
            .values()
            .filter(|c| Self::is_desktop_ui_client(c))
            .cloned()
            .collect();
        let selected = if let Some(p) = pane {
            let last = self.focus.lock().last_client(p);
            last.and_then(|id| desktops.iter().find(|c| c.id == id).cloned())
                .or_else(|| {
                    desktops
                        .iter()
                        .filter(|c| c.active_panes.lock().focused == Some(p))
                        .min_by_key(|c| (Self::ui_client_rank(c), c.id))
                        .cloned()
                })
                .or_else(|| {
                    let focused = self.focus.lock().focused_clients();
                    Self::pick_ui_client(desktops, &focused)
                })
        } else {
            let focused = self.focus.lock().focused_clients();
            Self::pick_ui_client(desktops, &focused)
        };
        match selected {
            Some(c) if Self::is_open_app_ui_client(&c) => Ok(c),
            Some(_) => Err(format!(
                "the connected Thurm app does not support opening paths in {app_name} (update Thurm)"
            )),
            None => Err(format!(
                "no connected Thurm desktop app supports opening paths in {app_name} (update Thurm)"
            )),
        }
    }

    fn is_browser_ui_client(c: &Client) -> bool {
        !c.gone.load(Ordering::Relaxed)
            && !c.mobile.load(Ordering::Relaxed)
            && c.browser.load(Ordering::Relaxed)
            && (c.ext_ui.load(Ordering::Relaxed) || c.remote_ext_ui.load(Ordering::Relaxed))
    }

    /// The trusted desktop UI app that carries out `browser.*` extension requests.
    /// Never routes to mobile clients or clients without [`thurm_proto::CAP_BROWSER`].
    pub(super) fn browser_ui_client(
        &self,
        caller: &Client,
        invocation: Option<u64>,
        pane: Option<PaneId>,
    ) -> Option<Arc<Client>> {
        match self.resolve_origin_ui(caller, invocation) {
            OriginUi::Target(origin) if Self::is_browser_ui_client(&origin) => return Some(origin),
            OriginUi::Unsupported => return None,
            _ => {}
        }
        let clients: Vec<Arc<Client>> = self
            .clients
            .lock()
            .values()
            .filter(|c| Self::is_browser_ui_client(c))
            .cloned()
            .collect();
        if let Some(p) = pane {
            let last = self.focus.lock().last_client(p);
            if let Some(id) = last
                && let Some(c) = clients.iter().find(|c| c.id == id)
            {
                return Some(c.clone());
            }
            if let Some(target) = clients
                .iter()
                .filter(|c| c.active_panes.lock().focused == Some(p))
                .min_by_key(|c| (Self::ui_client_rank(c), c.id))
                .cloned()
            {
                return Some(target);
            }
        }
        let focused = self.focus.lock().focused_clients();
        Self::pick_ui_client(clients, &focused)
    }

    fn ask_browser(
        &self,
        caller: &Client,
        invocation: Option<u64>,
        pane: Option<PaneId>,
        timeout: Duration,
        make: impl FnOnce(u64) -> ext::UiRequest,
    ) -> Result<Value, String> {
        let app = self
            .browser_ui_client(caller, invocation, pane)
            .ok_or("no Thurm window with browser support is open (update Thurm)")?;
        let answer = self.ask_with_timeout(&app, caller, false, timeout, make)?;
        if answer.is_null() {
            return Err(
                "the connected Thurm app does not support browser preview (update Thurm)".into(),
            );
        }
        Ok(answer)
    }

    /// Validates `raw` and converts a host file path (no URI scheme, or any non-`file://` path
    /// when `app` is set) into a percent-encoded `file://` URL, resolving relative paths against
    /// `pane`'s working directory.
    fn normalize_open_target(
        &self,
        raw: &str,
        pane: Option<PaneId>,
        app: Option<&str>,
    ) -> Result<String, String> {
        let cwd = pane
            .and_then(|pid| self.pane(pid))
            .and_then(|p| p.state.lock().info.cwd.clone())
            .filter(|c| !c.is_empty());
        normalize_open_target_with(raw, cwd.as_deref(), app)
    }

    /// Sends `make(id)` to `app` and waits for its answer.
    fn ask(
        &self,
        app: &Arc<Client>,
        caller: &Client,
        is_forward: bool,
        make: impl FnOnce(u64) -> ext::UiRequest,
    ) -> Result<Value, String> {
        self.ask_with_timeout(app, caller, is_forward, REPLY_TIMEOUT, make)
    }

    /// Sends `make(id)` to `app` and waits up to `timeout` for its answer.
    fn ask_with_timeout(
        &self,
        app: &Arc<Client>,
        caller: &Client,
        is_forward: bool,
        timeout: Duration,
        make: impl FnOnce(u64) -> ext::UiRequest,
    ) -> Result<Value, String> {
        // Nothing is asked for a caller that went: the app would act for no one.
        if caller.gone.load(Ordering::SeqCst) {
            return Err("the caller went away".into());
        }
        let (id, rx) = self.ext_question(app.id, 0, is_forward, None);
        if app.gone.load(Ordering::SeqCst) {
            self.ext.pending.lock().remove(&id);
            return Err("the app went away".into());
        }
        send_ext(app, notice::UI_REQUEST, &json!(make(id)));
        match self.ext_wait_with_timeout(id, &rx, "the app", caller, timeout) {
            Ok(v) => Ok(v),
            Err((e, needs_cancel)) => {
                if needs_cancel {
                    send_ext(app, notice::UI_CANCEL, &json!({ "id": id }));
                }
                Err(e)
            }
        }
    }
}

/// Whether the peer on `stream` is positively verified as this daemon's own app bundle
/// executable via `LOCAL_PEERPID` + `proc_pidpath`. Never falls back to `THURM_TRUST_UI_CLIENTS=1`.
pub fn peer_is_verified_bundle_app(stream: &std::os::unix::net::UnixStream) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let Some(app) = bundle_app() else {
            return false;
        };
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        let got = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if got != 0 {
            return false;
        }
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if n <= 0 {
            return false;
        }
        let peer = std::path::PathBuf::from(String::from_utf8_lossy(&buf[..n as usize]).as_ref());
        canonical_paths_match(&peer, &app)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = stream;
        false
    }
}

/// Whether the peer on `stream` is the app this daemon belongs to. A daemon that runs from an
/// app bundle (`Thurm.app/Contents/Helpers/Thurm Daemon.app/Contents/MacOS/thurmd`) takes only
/// that bundle's own executable,
/// by the peer's pid: another program of the same user cannot pose as the app to read what
/// plugins ask. A daemon outside a bundle (a development build, Linux) cannot tell the app
/// apart, and takes none (see [`unverified_ui_allowed`]).
pub fn peer_is_our_app(stream: &std::os::unix::net::UnixStream) -> bool {
    if peer_is_verified_bundle_app(stream) {
        return true;
    }
    !verifies_its_app() && unverified_ui_allowed()
}

/// Whether `peer` and `app` canonicalize to the same existing filesystem entry (never
/// treating two missing paths as matching).
#[cfg(any(target_os = "macos", test))]
fn canonical_paths_match(peer: &std::path::Path, app: &std::path::Path) -> bool {
    matches!(
        (peer.canonicalize(), app.canonicalize()),
        (Ok(a), Ok(b)) if a == b
    )
}

/// The app executable of the bundle this daemon runs from
/// (`Thurm.app/Contents/Helpers/Thurm Daemon.app/Contents/MacOS/thurmd` or legacy
/// `Thurm.app/Contents/Helpers/thurmd` → `Contents/MacOS/Thurm`); `None` outside a bundle.
#[cfg(target_os = "macos")]
fn bundle_app() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    crate::bundle::bundle_app(&exe)
}

/// Whether this daemon can tell its own app from other clients ([`peer_is_our_app`]): it runs
/// from an app bundle. A remote host's daemon cannot.
pub fn verifies_its_app() -> bool {
    #[cfg(target_os = "macos")]
    {
        bundle_app().is_some()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Whether a desktop UI whose app cannot be identified (a daemon outside an app bundle: a
/// development build, the tests) may still be asked what plugins ask: only when whoever
/// started the daemon said so, with `THURM_TRUST_UI_CLIENTS=1`. Otherwise no client is.
pub(crate) fn unverified_ui_allowed() -> bool {
    std::env::var_os("THURM_TRUST_UI_CLIENTS").is_some_and(|v| v == "1")
}

/// Sends a notice of the extension API to `client`.
pub(super) fn send_ext(client: &Client, name: &str, payload: &Value) {
    client.send(ServerMessage::Event(Event::Ext {
        name: name.to_owned(),
        payload: payload.to_string(),
    }));
}

/// Where `panes.open` floats its pane: at `frame`, or in `cells` counted from `target`. A place
/// over a `target` that is not a live pane is refused, before any pane is made.
fn float_place(
    open: &ext::OpenPane,
    target: Option<PaneId>,
    live: impl Fn(PaneId) -> bool,
) -> Result<Option<thurm_proto::FloatPlace>, String> {
    use thurm_proto::FloatPlace;
    if (open.frame.is_some() || open.cells.is_some())
        && let Some(t) = target.filter(|&t| !live(t))
    {
        return Err(format!("target {t}: no such pane"));
    }
    match (open.frame, open.cells) {
        (None, None) => Ok(None),
        (Some(_), Some(_)) => Err("give frame or cells, not both".into()),
        (Some([x, y, w, h]), None) => {
            if [x, y, w, h].iter().any(|f| !(0.0..=1.0).contains(f)) || w == 0.0 || h == 0.0 {
                return Err(
                    "frame: fractions go from 0 to 1, and the width and height can't be 0".into(),
                );
            }
            Ok(Some(FloatPlace::Fraction([x, y, w, h])))
        }
        (None, Some(c)) => {
            if c.cols < 2 || c.rows == 0 {
                return Err("cells: at least 2 columns by 1 row".into());
            }
            let anchor = target.ok_or("cells count from a pane: give target")?;
            Ok(Some(FloatPlace::Cells {
                anchor,
                col: c.col,
                row: c.row,
                cols: c.cols,
                rows: c.rows,
            }))
        }
    }
}

fn validate_browser_selector(selector: &str) -> Result<(), String> {
    if selector.is_empty() || selector.len() > 4096 {
        return Err("browser selector must be 1..=4096 bytes".into());
    }
    if selector
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("browser selector must not contain control characters".into());
    }
    Ok(())
}

/// Whether `scheme` is a valid RFC 3986 URI scheme (`ALPHA *(ALPHA / DIGIT / "+" / "-" / ".")`).
fn is_valid_uri_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Whether `s` begins with a valid RFC 3986 URI scheme (`ALPHA *(ALPHA / DIGIT / "+" / "-" / ".") ":"`).
fn has_uri_scheme(s: &str) -> bool {
    s.split_once(':')
        .is_some_and(|(scheme, _)| is_valid_uri_scheme(scheme))
}

/// Validates and normalizes `ext::Open::app`.
fn normalize_open_app(raw: Option<String>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        thurm_proto::ZED_TOOL => Ok(Some(normalized)),
        _ => Err(format!("unsupported open app {raw:?}")),
    }
}

/// Normalizes an absolute path, dropping `.` segments and resolving symlinks before
/// collapsing `..` so symlinked directories follow POSIX parent semantics.
fn resolve_host_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::Normal(seg) => out.push(seg),
            Component::ParentDir => {
                if let Ok(canon) = std::fs::canonicalize(&out) {
                    out = canon;
                }
                if out.parent().is_some() {
                    out.pop();
                }
            }
            Component::Prefix(p) => out.push(p.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// Formats an absolute Unix path as a `file://` URL with RFC 3986 percent-encoding.
fn percent_encode_file_path(path: &Path) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = path.as_os_str().as_bytes();
    let mut out = String::with_capacity(7 + bytes.len());
    out.push_str("file://");
    for &b in bytes {
        if b == b'/' || b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn decode_file_url_path(path_rest: &str) -> Result<String, String> {
    let raw_bytes = path_rest.as_bytes();
    let mut decoded = Vec::with_capacity(1 + raw_bytes.len());
    decoded.push(b'/');
    let mut i = 0;
    while i < raw_bytes.len() {
        if raw_bytes[i] == b'%' {
            if i + 2 >= raw_bytes.len() {
                return Err("file:// URL has an incomplete percent-escape".into());
            }
            let hex = std::str::from_utf8(&raw_bytes[i + 1..i + 3])
                .map_err(|_| "file:// URL has an invalid percent-escape".to_owned())?;
            let val = u8::from_str_radix(hex, 16)
                .map_err(|_| "file:// URL has an invalid percent-escape".to_owned())?;
            if val < 0x20 || val == 0x7F {
                return Err("file:// path must not contain control bytes".into());
            }
            decoded.push(val);
            i += 3;
        } else {
            if raw_bytes[i] < 0x20 || raw_bytes[i] == 0x7F {
                return Err("file:// path must not contain control bytes".into());
            }
            decoded.push(raw_bytes[i]);
            i += 1;
        }
    }
    let path =
        String::from_utf8(decoded).map_err(|_| "file:// path is not valid UTF-8".to_owned())?;
    if path
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("file:// path must not contain control characters".into());
    }
    Ok(path)
}

/// Whether `path` ends with a trailing numeric `:line` or `:line:col` suffix in its final segment,
/// which Zed's `zed://` URL parser interprets as an editor position rather than a literal filename.
fn has_trailing_numeric_colon(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let Some((_, tail)) = name.rsplit_once(':') else {
        return false;
    };
    is_digits(tail)
}

fn normalize_open_target_with(
    raw: &str,
    cwd: Option<&str>,
    app: Option<&str>,
) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err("missing target to open".into());
    }
    if raw.len() > MAX_OPEN_TARGET_BYTES {
        return Err(format!(
            "target exceeds maximum length of {MAX_OPEN_TARGET_BYTES} bytes"
        ));
    }
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("target must not contain control characters".into());
    }
    if let Some(app_name) = app {
        if let Some((scheme, after)) = raw.split_once("://")
            && is_valid_uri_scheme(scheme)
        {
            if !scheme.eq_ignore_ascii_case("file") {
                return Err(format!(
                    "app \"{app_name}\" only accepts file or directory paths"
                ));
            }
            let (authority, path_rest) = after
                .split_once('/')
                .ok_or_else(|| format!("app \"{app_name}\" requires an absolute file:// path"))?;
            if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
                return Err(format!(
                    "app \"{app_name}\" only accepts local file:// paths"
                ));
            }
            if path_rest.contains('?') || path_rest.contains('#') {
                return Err(format!(
                    "app \"{app_name}\" file:// URL must not contain query or fragment components"
                ));
            }
            let decoded = decode_file_url_path(path_rest)?;
            let clean = resolve_host_path(Path::new(&decoded));
            if clean.exists() && has_trailing_numeric_colon(&clean) {
                return Err(format!(
                    "cannot open literal path {:?} in {app_name}: trailing numeric `:line` suffix is ambiguous in zed:// URLs",
                    clean.display()
                ));
            }
            let url = percent_encode_file_path(&clean);
            if url.len() > MAX_OPEN_TARGET_BYTES {
                return Err(format!(
                    "encoded target exceeds maximum length of {MAX_OPEN_TARGET_BYTES} bytes"
                ));
            }
            return Ok(url);
        }
    } else if has_uri_scheme(raw) {
        return Ok(raw.to_owned());
    }
    let expanded = thurm_config::expand_home(raw);
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        let base = cwd.ok_or_else(|| {
            format!("relative path {raw:?} needs a pane with a known working directory")
        })?;
        let base_path = Path::new(base);
        if !base_path.is_absolute() {
            return Err(format!("pane working directory {base:?} is not absolute"));
        }
        base_path.join(expanded)
    };
    let clean = resolve_host_path(&abs);
    if !clean.is_absolute() {
        return Err(format!("cannot resolve {raw:?} to an absolute path"));
    }
    if let Some(app_name) = app
        && clean.exists()
        && has_trailing_numeric_colon(&clean)
    {
        return Err(format!(
            "cannot open literal path {:?} in {app_name}: trailing numeric `:line` suffix is ambiguous in zed:// URLs",
            clean.display()
        ));
    }
    let url = percent_encode_file_path(&clean);
    if url.len() > MAX_OPEN_TARGET_BYTES {
        return Err(format!(
            "encoded target exceeds maximum length of {MAX_OPEN_TARGET_BYTES} bytes"
        ));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(frame: Option<[f64; 4]>, cells: Option<ext::FloatCells>) -> ext::OpenPane {
        ext::OpenPane {
            frame,
            cells,
            ..Default::default()
        }
    }

    fn float_place_in(
        open: &ext::OpenPane,
        target: Option<PaneId>,
    ) -> Result<Option<thurm_proto::FloatPlace>, String> {
        float_place(open, target, |_| true)
    }

    #[test]
    fn float_place_takes_a_frame_or_cells() {
        use thurm_proto::FloatPlace;
        assert_eq!(float_place_in(&open(None, None), Some(3)), Ok(None));
        assert_eq!(
            float_place_in(&open(Some([0.1, 0.2, 0.5, 0.4]), None), None),
            Ok(Some(FloatPlace::Fraction([0.1, 0.2, 0.5, 0.4])))
        );
        let cells = ext::FloatCells {
            col: -2,
            row: 1,
            cols: 40,
            rows: 10,
        };
        assert_eq!(
            float_place_in(&open(None, Some(cells)), Some(3)),
            Ok(Some(FloatPlace::Cells {
                anchor: 3,
                col: -2,
                row: 1,
                cols: 40,
                rows: 10
            }))
        );
    }

    #[test]
    fn float_place_refuses_what_the_app_cannot_place() {
        let cells = ext::FloatCells {
            cols: 40,
            rows: 10,
            ..Default::default()
        };
        assert!(float_place_in(&open(Some([0.0, 0.0, 1.0, 1.0]), Some(cells)), Some(1)).is_err());
        assert!(float_place_in(&open(Some([0.0, 0.0, 1.5, 1.0]), None), None).is_err());
        assert!(float_place_in(&open(Some([0.0, 0.0, 0.0, 1.0]), None), None).is_err());
        assert!(float_place_in(&open(Some([f64::NAN, 0.0, 0.5, 0.5]), None), None).is_err());
        assert!(float_place_in(&open(None, Some(cells)), None).is_err());
        let narrow = ext::FloatCells {
            cols: 1,
            rows: 10,
            ..Default::default()
        };
        assert!(float_place_in(&open(None, Some(narrow)), Some(1)).is_err());
        let gone = |p| p != 7;
        assert!(float_place(&open(None, Some(cells)), Some(7), gone).is_err());
        assert!(float_place(&open(Some([0.0, 0.0, 0.5, 0.5]), None), Some(7), gone).is_err());
        assert_eq!(float_place(&open(None, None), Some(7), gone), Ok(None));
    }

    #[test]
    fn canonical_paths_match_never_treats_missing_paths_as_equal() {
        let base = std::env::temp_dir().join(format!("thurm-ext-canon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let missing_a = base.join("missing-a");
        let missing_b = base.join("missing-b");
        assert!(!canonical_paths_match(&missing_a, &missing_a));
        assert!(!canonical_paths_match(&missing_a, &missing_b));

        let real_a = base.join("app");
        let real_b = base.join("other");
        std::fs::write(&real_a, b"a").unwrap();
        std::fs::write(&real_b, b"b").unwrap();
        assert!(!canonical_paths_match(&missing_a, &real_a));
        assert!(!canonical_paths_match(&real_a, &real_b));
        assert!(canonical_paths_match(&real_a, &real_a));

        let link_a = base.join("app-link");
        std::os::unix::fs::symlink(&real_a, &link_a).unwrap();
        assert!(canonical_paths_match(&link_a, &real_a));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_target_normalization_validates_urls_and_paths() {
        assert_eq!(
            normalize_open_target_with("https://example.com/a?b=1#c", None, None).unwrap(),
            "https://example.com/a?b=1#c"
        );
        assert_eq!(
            normalize_open_target_with("http://localhost:5173/app", None, None).unwrap(),
            "http://localhost:5173/app"
        );
        assert_eq!(
            normalize_open_target_with("mailto:user@example.com", None, None).unwrap(),
            "mailto:user@example.com"
        );
        assert_eq!(
            normalize_open_target_with("/tmp/a b#1%2.pdf", None, None).unwrap(),
            "file:///tmp/a%20b%231%252.pdf"
        );
        assert_eq!(
            normalize_open_target_with("src/../README.md", Some("/work/repo"), None).unwrap(),
            "file:///work/repo/README.md"
        );
        assert_eq!(
            normalize_open_target_with("src/main.rs:42", Some("/work/repo"), None).unwrap(),
            "file:///work/repo/src/main.rs%3A42"
        );
        assert!(normalize_open_target_with("", None, None).is_err());
        assert!(normalize_open_target_with("   ", None, None).is_err());
        assert!(normalize_open_target_with("https://a\nb", None, None).is_err());
        assert!(normalize_open_target_with("https://a\u{2028}b", None, None).is_err());
        assert!(
            normalize_open_target_with(&"a".repeat(MAX_OPEN_TARGET_BYTES + 1), None, None).is_err()
        );
        assert!(normalize_open_target_with("notes.md", None, None).is_err());
    }

    #[test]
    fn open_target_normalization_for_app_zed_accepts_paths_and_rejects_other_schemes() {
        assert_eq!(
            normalize_open_app(Some("  ZED ".into())).unwrap(),
            Some("zed".into())
        );
        assert_eq!(normalize_open_app(None).unwrap(), None);
        assert!(normalize_open_app(Some("bogus".into())).is_err());
        assert!(normalize_open_app(Some("".into())).is_err());

        assert_eq!(
            normalize_open_target_with(".", Some("/work/repo"), Some("zed")).unwrap(),
            "file:///work/repo"
        );
        assert_eq!(
            normalize_open_target_with("src/../lib.rs", Some("/work/repo"), Some("zed")).unwrap(),
            "file:///work/repo/lib.rs"
        );
        // Bare `main.rs:42:10` looks like an RFC 3986 scheme without `app`, but with `app = Some("zed")`
        // it must resolve as a relative filesystem path.
        assert_eq!(
            normalize_open_target_with("main.rs:42:10", Some("/work/repo"), Some("zed")).unwrap(),
            "file:///work/repo/main.rs%3A42%3A10"
        );
        assert_eq!(
            normalize_open_target_with("file:///abs/path", None, Some("zed")).unwrap(),
            "file:///abs/path"
        );
        assert_eq!(
            normalize_open_target_with("FILE://localhost/abs/path", None, Some("zed")).unwrap(),
            "file:///abs/path"
        );
        assert_eq!(
            normalize_open_target_with("file:///work/sub/../main.rs%3A42%3A10", None, Some("zed"))
                .unwrap(),
            "file:///work/main.rs%3A42%3A10"
        );
        // Dot and parent traversal segments in `file://` URLs are lexically normalized and
        // re-encoded so no `.` or `..` segments survive downstream.
        for traversal in [
            "file:///../attacker@evil.com/work",
            "file:///%2e%2e/attacker@evil.com/work",
            "file:///..%2Fattacker@evil.com/work",
            "file:///a/../../attacker@evil.com/work",
        ] {
            let normalized = normalize_open_target_with(traversal, None, Some("zed")).unwrap();
            assert_eq!(
                normalized, "file:///attacker%40evil.com/work",
                "expected normalized path for {traversal}"
            );
        }
        assert_eq!(
            normalize_open_target_with("file:///./work", None, Some("zed")).unwrap(),
            "file:///work"
        );
        for bad_file_url in [
            "file:///tmp/%00evil",
            "file:///tmp/%FF",
            "file:///tmp/%2",
            "file:///tmp/a?q=1",
            "file:///tmp/a#frag",
        ] {
            assert!(
                normalize_open_target_with(bad_file_url, None, Some("zed")).is_err(),
                "expected error for {bad_file_url:?}"
            );
        }
        assert_eq!(
            normalize_open_target_with("/work/a b#1?2.rs:9", None, Some("zed")).unwrap(),
            "file:///work/a%20b%231%3F2.rs%3A9"
        );
        for bad in [
            "https://example.com/a",
            "http://localhost:5173",
            "ssh://devbox/work",
            "zed://ssh/devbox/work",
            "smb://server/share",
        ] {
            let err = normalize_open_target_with(bad, Some("/work/repo"), Some("zed")).unwrap_err();
            assert_eq!(
                err, "app \"zed\" only accepts file or directory paths",
                "{bad}: {err}"
            );
        }

        // Existing literal file named `:42` (empty head before `:`) is still ambiguous in zed://
        // URLs and must be rejected for both raw paths and file:// URLs.
        let dir = std::env::temp_dir().join(format!("thurm-open-colon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bare_pos = dir.join(":42");
        std::fs::write(&bare_pos, b"hi").unwrap();
        let raw_err =
            normalize_open_target_with(bare_pos.to_str().unwrap(), None, Some("zed")).unwrap_err();
        assert!(raw_err.contains("ambiguous in zed:// URLs"), "{raw_err}");
        let file_url = format!("file://{}/%3A42", dir.to_str().unwrap());
        let url_err = normalize_open_target_with(&file_url, None, Some("zed")).unwrap_err();
        assert!(url_err.contains("ambiguous in zed:// URLs"), "{url_err}");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(normalize_open_target_with("file://otherhost/etc/passwd", None, Some("zed")).is_err());
        assert!(normalize_open_target_with("file://localhost", None, Some("zed")).is_err());
        assert!(normalize_open_target_with("main.rs:42", None, Some("zed")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn open_target_normalization_resolves_symlinks_before_parent_dir() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("thurm-ext-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let work = base.join("work");
        let projects = base.join("projects");
        let repo = projects.join("repo");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(projects.join("README"), b"hello").unwrap();
        symlink(&repo, work.join("link")).unwrap();

        let base_str = base.to_str().unwrap();
        let canon_projects = std::fs::canonicalize(&projects).unwrap();
        assert_eq!(
            normalize_open_target_with("work/link/../README", Some(base_str), Some("zed")).unwrap(),
            percent_encode_file_path(&canon_projects.join("README"))
        );
        assert_eq!(
            normalize_open_target_with("work/link/../newfile.rs", Some(base_str), Some("zed"))
                .unwrap(),
            percent_encode_file_path(&canon_projects.join("newfile.rs"))
        );
        assert_eq!(
            normalize_open_target_with("work/link/../README:42", Some(base_str), Some("zed"))
                .unwrap(),
            percent_encode_file_path(&canon_projects.join("README:42"))
        );
        let file_url = format!("file://{base_str}/work/link/../README");
        assert_eq!(
            normalize_open_target_with(&file_url, None, Some("zed")).unwrap(),
            percent_encode_file_path(&canon_projects.join("README"))
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn over_tailnet_enforces_acp_authorization_boundary() {
        let plain = Client::new_with_queue(1, crate::daemon::ClientSendQueue::new());
        plain.remote_ext_ui.store(false, Ordering::Relaxed);
        plain.mobile_ext_ui.store(false, Ordering::Relaxed);
        assert!(over_tailnet(&plain, method::ACP_AGENTS));
        assert!(!over_tailnet(&plain, method::ACP_STATE));
        for m in [
            method::ACP_START,
            method::ACP_STEER,
            method::ACP_PERMISSION,
            method::ACP_REWIND,
            method::ACP_FORK,
            method::ACP_CANCEL,
            method::ACP_CLOSE,
        ] {
            assert!(!over_tailnet(&plain, m), "plain remote client must not call {m}");
        }

        let authorized = Client::new_with_queue(2, crate::daemon::ClientSendQueue::new());
        authorized.remote_ext_ui.store(true, Ordering::Relaxed);
        assert!(over_tailnet(&authorized, method::ACP_AGENTS));
        assert!(over_tailnet(&authorized, method::ACP_STEER));
        assert!(over_tailnet(&authorized, method::ACP_PERMISSION));
        assert!(over_tailnet(&authorized, method::ACP_CANCEL));
        for m in [
            method::ACP_START,
            method::ACP_REWIND,
            method::ACP_FORK,
            method::ACP_CLOSE,
        ] {
            assert!(!over_tailnet(&authorized, m), "local-only {m} must never be allowed over tailnet");
        }
    }

    #[test]
    fn ext_call_fails_closed_for_acp_auth_and_broadcast_excludes_share() {
        let base = std::env::temp_dir().join(format!("thurm-acp-auth-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let sock = base.join("daemon.sock");
        let daemon = crate::daemon::Daemon::new(
            thurm_config::Config::default(),
            sock,
            base.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let uid = unsafe { libc::getuid() };

        let make_local = |id: u64| {
            let c = Arc::new(Client::new_with_queue(id, crate::daemon::ClientSendQueue::new()));
            *c.principal.lock() = Some(thurm_proto::Principal {
                kind: thurm_proto::PrincipalKind::Peer,
                uid: Some(uid),
                ..thurm_proto::Principal::default()
            });
            c
        };

        // None principal fails closed for ALL mutating ACP methods with authorization errors
        // (payloads are valid so a bypassed auth check cannot pass by failing deserialization).
        let acp_cases = [
            (
                method::ACP_START,
                json!({ "agent": "claude", "pane": 1 }),
                "acp.start is local-only",
            ),
            (
                method::ACP_STEER,
                json!({ "pane": 1, "text": "hello" }),
                "acp.steer is not permitted for this client",
            ),
            (
                method::ACP_PERMISSION,
                json!({ "pane": 1, "prompt_id": 1, "cancelled": true }),
                "acp.permission is not permitted for this client",
            ),
            (
                method::ACP_REWIND,
                json!({ "pane": 1, "message_id": "m1" }),
                "acp.rewind is local-only",
            ),
            (
                method::ACP_FORK,
                json!({ "pane": 1 }),
                "acp.fork is local-only",
            ),
            (
                method::ACP_CANCEL,
                json!({ "pane": 1 }),
                "acp.cancel is not permitted for this client",
            ),
            (
                method::ACP_CLOSE,
                json!({ "pane": 1 }),
                "acp.close is local-only",
            ),
        ];
        let none_principal =
            Arc::new(Client::new_with_queue(10, crate::daemon::ClientSendQueue::new()));
        for (m, payload, expected_err) in &acp_cases {
            let err = daemon
                .ext_call(&none_principal, m, payload.clone())
                .expect_err(&format!("None principal must be rejected on {m}"));
            assert_eq!(err, *expected_err, "unexpected error on {m} for None principal");
        }

        // Share client fails closed on all mutating ACP methods even with local principal.
        let share = make_local(11);
        share.share_authenticated.store(true, Ordering::Release);
        for (m, payload, expected_err) in &acp_cases {
            let err = daemon
                .ext_call(&share, m, payload.clone())
                .expect_err(&format!("Share client must be rejected on {m}"));
            assert_eq!(err, *expected_err, "unexpected error on {m} for Share client");
        }

        // passive_ui fails closed on both manage and control methods.
        let passive = make_local(12);
        passive.passive_ui.store(true, Ordering::Relaxed);
        assert!(!client_can_manage_acp(&passive));
        assert!(!client_can_control_acp(&passive));

        // mobile_ext_ui and remote_ext_ui cannot manage, only control when remote.
        let local_mobile_ext = make_local(13);
        local_mobile_ext.mobile_ext_ui.store(true, Ordering::Relaxed);
        assert!(!client_can_manage_acp(&local_mobile_ext));

        let local_remote_ext = make_local(14);
        local_remote_ext.remote_ext_ui.store(true, Ordering::Relaxed);
        assert!(!client_can_manage_acp(&local_remote_ext));

        let remote_ui = Arc::new(Client::new_with_queue(15, crate::daemon::ClientSendQueue::new()));
        *remote_ui.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::Tailscale,
            ..thurm_proto::Principal::default()
        });
        remote_ui.remote_ext_ui.store(true, Ordering::Relaxed);
        assert!(!client_can_manage_acp(&remote_ui));
        assert!(client_can_control_acp(&remote_ui));

        let remote_mobile_ui =
            Arc::new(Client::new_with_queue(16, crate::daemon::ClientSendQueue::new()));
        *remote_mobile_ui.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::Tailscale,
            ..thurm_proto::Principal::default()
        });
        remote_mobile_ui.mobile_ext_ui.store(true, Ordering::Relaxed);
        assert!(!client_can_manage_acp(&remote_mobile_ui));
        assert!(client_can_control_acp(&remote_mobile_ui));

        // Verified plain local peer can manage and control.
        let local_ok = make_local(17);
        assert!(client_can_manage_acp(&local_ok));
        assert!(client_can_control_acp(&local_ok));

        // broadcast_acp_notice delivers to eligible UI/ext clients and excludes Share guests
        // and unverified remote ext clients without trusted UI capability.
        let ui_client = make_local(20);
        ui_client.ext_ui.store(true, Ordering::Relaxed);
        let unverified_remote =
            Arc::new(Client::new_with_queue(23, crate::daemon::ClientSendQueue::new()));
        unverified_remote.ext_ui.store(true, Ordering::Relaxed);
        let share_client =
            Arc::new(Client::new_with_queue(21, crate::daemon::ClientSendQueue::new()));
        share_client.ext_ui.store(true, Ordering::Relaxed);
        share_client.share_authenticated.store(true, Ordering::Release);
        let plain_client =
            Arc::new(Client::new_with_queue(22, crate::daemon::ClientSendQueue::new()));
        {
            let mut clients = daemon.clients.lock();
            clients.insert(ui_client.id, Arc::clone(&ui_client));
            clients.insert(unverified_remote.id, Arc::clone(&unverified_remote));
            clients.insert(share_client.id, Arc::clone(&share_client));
            clients.insert(plain_client.id, Arc::clone(&plain_client));
        }
        daemon.broadcast_acp_notice(&ext::AcpStateNotice {
            pane: 9,
            agent: "claude".into(),
            ..Default::default()
        });
        let ui_msgs = ui_client.queue.close();
        assert!(ui_msgs.iter().any(|m| matches!(
            m.msg,
            crate::daemon::ServerMessage::Event(Event::Ext { ref name, .. })
                if name == notice::ACP_STATE_CHANGED
        )));
        assert!(
            unverified_remote.queue.close().is_empty(),
            "Unverified remote client without remote_ext_ui/mobile_ext_ui must not receive acp.state_changed"
        );
        assert!(
            share_client.queue.close().is_empty(),
            "Share guest must never receive acp.state_changed"
        );
        assert!(
            plain_client.queue.close().is_empty(),
            "Plain non-ext client must not receive acp.state_changed"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn over_tailnet_and_ext_call_enforce_blocks_authorization_boundary() {
        let base =
            std::env::temp_dir().join(format!("thurm-blocks-auth-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let sock = base.join("daemon.sock");
        let daemon = crate::daemon::Daemon::new(
            thurm_config::Config::default(),
            sock,
            base.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let uid = unsafe { libc::getuid() };

        let make_tailnet = |id: u64| {
            let c = Arc::new(Client::new_with_queue(
                id,
                crate::daemon::ClientSendQueue::new(),
            ));
            *c.principal.lock() = Some(thurm_proto::Principal {
                kind: thurm_proto::PrincipalKind::Tailscale,
                display: "alice@example.com".into(),
                ..thurm_proto::Principal::default()
            });
            c
        };

        let plain_tailnet = make_tailnet(1);
        assert!(over_tailnet(&plain_tailnet, method::BLOCKS_TYPES));
        assert!(over_tailnet(&plain_tailnet, method::BLOCKS_LIST));
        for m in [
            method::BLOCKS_OPEN,
            method::BLOCKS_CLOSE,
            method::BLOCKS_EVENT,
            method::BLOCKS_KEY,
            method::BLOCKS_DEFINE,
            method::BLOCKS_UNDEFINE,
            method::BLOCKS_RENDER,
            method::BLOCKS_STATE_SAVE,
            method::BLOCKS_READY,
            method::BLOCKS_INIT_FAILED,
            method::BLOCKS_INPUT_ACK,
        ] {
            assert!(
                !over_tailnet(&plain_tailnet, m),
                "plain tailnet client must not call {m}"
            );
        }

        let mobile_tailnet = make_tailnet(2);
        mobile_tailnet.mobile_ext_ui.store(true, Ordering::Relaxed);
        let remote_tailnet = make_tailnet(3);
        remote_tailnet.remote_ext_ui.store(true, Ordering::Relaxed);
        for authorized in [&mobile_tailnet, &remote_tailnet] {
            for m in [
                method::BLOCKS_TYPES,
                method::BLOCKS_LIST,
                method::BLOCKS_OPEN,
                method::BLOCKS_CLOSE,
                method::BLOCKS_EVENT,
                method::BLOCKS_KEY,
            ] {
                assert!(
                    over_tailnet(authorized, m),
                    "authorized tailnet client must be allowed to call {m}"
                );
            }
            for m in [
                method::BLOCKS_DEFINE,
                method::BLOCKS_UNDEFINE,
                method::BLOCKS_RENDER,
                method::BLOCKS_STATE_SAVE,
                method::BLOCKS_READY,
                method::BLOCKS_INIT_FAILED,
                method::BLOCKS_INPUT_ACK,
            ] {
                assert!(
                    !over_tailnet(authorized, m),
                    "local/plugin-only {m} must never be allowed over tailnet"
                );
            }
        }

        // Spoofed/misconfigured remote client with ext_ui=true but without remote_ext_ui/mobile_ext_ui
        // must fail closed on interactive block methods.
        let remote_ext_ui_only = make_tailnet(4);
        remote_ext_ui_only.ext_ui.store(true, Ordering::Relaxed);
        for m in [
            method::BLOCKS_OPEN,
            method::BLOCKS_CLOSE,
            method::BLOCKS_EVENT,
            method::BLOCKS_KEY,
        ] {
            assert!(
                !over_tailnet(&remote_ext_ui_only, m),
                "remote client with only ext_ui must not call {m}"
            );
            assert!(!client_can_interact_with_blocks(&remote_ext_ui_only));
        }

        // Share clients (both pending and authenticated) are strictly rejected from all block
        // read and interactive methods even when carrying mobile_ext_ui / ext_ui / local principal.
        let share_remote = make_tailnet(5);
        share_remote.mobile_ext_ui.store(true, Ordering::Relaxed);
        share_remote.ext_ui.store(true, Ordering::Relaxed);
        share_remote.share_authenticated.store(true, Ordering::Release);
        let share_pending = make_tailnet(6);
        share_pending.remote_ext_ui.store(true, Ordering::Relaxed);
        share_pending.share_pending.store(true, Ordering::Release);
        let share_local = Arc::new(Client::new_with_queue(
            7,
            crate::daemon::ClientSendQueue::new(),
        ));
        *share_local.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::Peer,
            uid: Some(uid),
            ..thurm_proto::Principal::default()
        });
        share_local.ext_ui.store(true, Ordering::Relaxed);
        share_local.share_authenticated.store(true, Ordering::Release);

        for share in [&share_remote, &share_pending] {
            for m in [
                method::BLOCKS_TYPES,
                method::BLOCKS_LIST,
                method::BLOCKS_OPEN,
                method::BLOCKS_CLOSE,
                method::BLOCKS_EVENT,
                method::BLOCKS_KEY,
            ] {
                assert!(
                    !over_tailnet(share, m),
                    "share client must not pass over_tailnet for {m}"
                );
            }
        }

        let interactive_cases = [
            (method::BLOCKS_OPEN, json!({ "kind": "overview", "id": "blk-1" })),
            (
                method::BLOCKS_EVENT,
                json!({ "id": "blk-1", "kind": "button", "control_id": "go" }),
            ),
            (method::BLOCKS_KEY, json!({ "id": "blk-1", "key": "j" })),
            (method::BLOCKS_CLOSE, json!({ "id": "blk-1" })),
        ];

        for share in [&share_remote, &share_pending] {
            for m in [method::BLOCKS_TYPES, method::BLOCKS_LIST] {
                let err = daemon
                    .ext_call(share, m, json!({}))
                    .expect_err(&format!("remote share client must be rejected on {m}"));
                assert_eq!(
                    err,
                    format!("{m} is for this machine's own clients, not over the tailnet or WireGuard")
                );
            }
            for (m, payload) in &interactive_cases {
                let err = daemon
                    .ext_call(share, m, payload.clone())
                    .expect_err(&format!("remote share client must be rejected on {m}"));
                assert_eq!(
                    err,
                    format!("{m} is for this machine's own clients, not over the tailnet or WireGuard")
                );
            }
        }
        for m in [method::BLOCKS_TYPES, method::BLOCKS_LIST] {
            let err = daemon
                .ext_call(&share_local, m, json!({}))
                .expect_err(&format!("local share client must be rejected on {m}"));
            assert_eq!(err, "not allowed for share clients");
        }
        for (m, payload) in &interactive_cases {
            let err = daemon
                .ext_call(&share_local, m, payload.clone())
                .expect_err(&format!("local share client must be rejected on {m}"));
            assert_eq!(err, format!("{m} is not permitted for this client"));
        }

        // Verify recipient selection predicate directly excludes pending/authenticated Share
        // clients even when carrying otherwise eligible UI flags.
        assert!(!client_receives_blocks_notice(&share_remote));
        assert!(!client_receives_blocks_notice(&share_pending));
        assert!(!client_receives_blocks_notice(&share_local));
        assert!(client_receives_blocks_notice(&mobile_tailnet));

        // Plain tailnet client without mobile_ext_ui/remote_ext_ui is rejected on interactive calls.
        for (m, payload) in &interactive_cases {
            let err = daemon
                .ext_call(&plain_tailnet, m, payload.clone())
                .expect_err(&format!("plain tailnet must be rejected on {m}"));
            assert!(
                err.contains("tailnet") || err.contains("machine"),
                "unexpected error on {m}: {err}"
            );
        }

        // Unverified local non-plugin client (principal = None) fails closed.
        let none_principal = Arc::new(Client::new_with_queue(
            8,
            crate::daemon::ClientSendQueue::new(),
        ));
        none_principal.ext_ui.store(true, Ordering::Relaxed);
        for (m, payload) in &interactive_cases {
            let err = daemon
                .ext_call(&none_principal, m, payload.clone())
                .expect_err(&format!("None principal must be rejected on {m}"));
            assert_eq!(err, format!("{m} is not permitted for this client"));
        }

        let make_local = |id: u64| {
            let c = Arc::new(Client::new_with_queue(
                id,
                crate::daemon::ClientSendQueue::new(),
            ));
            *c.principal.lock() = Some(thurm_proto::Principal {
                kind: thurm_proto::PrincipalKind::Peer,
                uid: Some(uid),
                ..thurm_proto::Principal::default()
            });
            c
        };

        // Local plain passive_ui (without remote_ext_ui/mobile_ext_ui) fails closed.
        let local_passive = make_local(9);
        local_passive.passive_ui.store(true, Ordering::Relaxed);
        assert!(!client_can_interact_with_blocks(&local_passive));
        for (m, payload) in &interactive_cases {
            let err = daemon
                .ext_call(&local_passive, m, payload.clone())
                .expect_err(&format!("local passive_ui must be rejected on {m}"));
            assert_eq!(err, format!("{m} is not permitted for this client"));
        }

        // Local non-promptable mobile/web client (without mobile_ext_ui/remote_ext_ui) fails closed.
        let local_mobile_plain = make_local(10);
        local_mobile_plain.mobile.store(true, Ordering::Relaxed);
        assert!(!client_can_interact_with_blocks(&local_mobile_plain));
        for (m, payload) in &interactive_cases {
            let err = daemon
                .ext_call(&local_mobile_plain, m, payload.clone())
                .expect_err(&format!("plain local mobile must be rejected on {m}"));
            assert_eq!(err, format!("{m} is not permitted for this client"));
        }

        // Verified local peer (regular Mac/CLI) is allowed.
        let local_regular = make_local(11);
        assert!(client_can_interact_with_blocks(&local_regular));

        // SSH-tunneled remote desktop Mac (Peer + passive_ui + remote_ext_ui) is allowed.
        let ssh_remote_mac = make_local(12);
        ssh_remote_mac.passive_ui.store(true, Ordering::Relaxed);
        ssh_remote_mac.remote_ext_ui.store(true, Ordering::Relaxed);
        assert!(client_can_interact_with_blocks(&ssh_remote_mac));

        // SSH-paired iOS (Peer + mobile + mobile_ext_ui) is allowed.
        let ssh_ios = make_local(13);
        ssh_ios.mobile.store(true, Ordering::Relaxed);
        ssh_ios.mobile_ext_ui.store(true, Ordering::Relaxed);
        assert!(client_can_interact_with_blocks(&ssh_ios));

        // Full end-to-end interactive flow: in-process plugin defines a block type; authorized
        // tailnet mobile_ext_ui client opens (with placement hint), sends event, sends key, and
        // closes it; a second desktop UI receives neutral metadata without open/placement hints;
        // share client does not receive broadcast block notices; remote close does not purge
        // saved-only blocks.
        let plugin = Arc::new(Client::new_with_queue(
            20,
            crate::daemon::ClientSendQueue::new(),
        ));
        *plugin.plugin.lock() = Some("demo".into());
        plugin.ext.store(true, Ordering::Relaxed);
        let desktop_ui = make_local(21);
        desktop_ui.ext_ui.store(true, Ordering::Relaxed);
        {
            let mut clients = daemon.clients.lock();
            clients.insert(plugin.id, Arc::clone(&plugin));
            clients.insert(desktop_ui.id, Arc::clone(&desktop_ui));
            clients.insert(mobile_tailnet.id, Arc::clone(&mobile_tailnet));
            clients.insert(share_remote.id, Arc::clone(&share_remote));
        }

        daemon
            .ext_call(
                &plugin,
                method::BLOCKS_DEFINE,
                json!({ "id": "overview", "title": "Overview" }),
            )
            .unwrap();

        let opened = daemon
            .ext_call(
                &mobile_tailnet,
                method::BLOCKS_OPEN,
                json!({ "kind": "overview", "id": "blk-1", "split": "right", "background": true }),
            )
            .unwrap();
        assert_eq!(opened["id"], "blk-1");

        daemon
            .ext_call(
                &mobile_tailnet,
                method::BLOCKS_EVENT,
                json!({ "id": "blk-1", "kind": "button", "control_id": "go" }),
            )
            .unwrap();
        daemon
            .ext_call(
                &mobile_tailnet,
                method::BLOCKS_KEY,
                json!({ "id": "blk-1", "key": "j" }),
            )
            .unwrap();
        let closed = daemon
            .ext_call(&mobile_tailnet, method::BLOCKS_CLOSE, json!({ "id": "blk-1" }))
            .unwrap();
        assert_eq!(closed["closed"], true);

        let plugin_msgs = plugin.queue.close();
        for expected in [
            notice::BLOCK_INVOKE_INIT,
            notice::BLOCK_INVOKE_EVENT,
            notice::BLOCK_INVOKE_KEY,
            notice::BLOCK_INVOKE_CLOSE,
        ] {
            assert!(
                plugin_msgs.iter().any(|m| matches!(
                    m.msg,
                    crate::daemon::ServerMessage::Event(Event::Ext { ref name, .. })
                        if name == expected
                )),
                "plugin did not receive {expected}"
            );
        }
        let desktop_msgs = desktop_ui.queue.close();
        let desktop_upd = desktop_msgs
            .iter()
            .find_map(|m| match &m.msg {
                crate::daemon::ServerMessage::Event(Event::Ext { name, payload })
                    if name == notice::BLOCK_UPDATED =>
                {
                    let v: Value = serde_json::from_str(payload).unwrap();
                    (v["id"] == "blk-1").then_some(v)
                }
                _ => None,
            })
            .expect("desktop UI must receive neutral block_updated");
        assert!(
            desktop_upd.get("open").is_none()
                && desktop_upd.get("split").is_none()
                && desktop_upd.get("background").is_none(),
            "desktop UI must not receive placement hints from remote open: {desktop_upd}"
        );
        let mobile_msgs = mobile_tailnet.queue.close();
        let mobile_upd = mobile_msgs
            .iter()
            .find_map(|m| match &m.msg {
                crate::daemon::ServerMessage::Event(Event::Ext { name, payload })
                    if name == notice::BLOCK_UPDATED =>
                {
                    let v: Value = serde_json::from_str(payload).unwrap();
                    (v["id"] == "blk-1").then_some(v)
                }
                _ => None,
            })
            .expect("initiating mobile client must receive block_updated");
        assert_eq!(mobile_upd["open"], true);
        assert_eq!(mobile_upd["split"], "right");
        assert_eq!(mobile_upd["background"], true);
        assert!(
            share_remote.queue.close().is_empty(),
            "share client must never receive block notices"
        );

        // Saved-only block must survive an ordinary remote close.
        let plugin2 = Arc::new(Client::new_with_queue(
            22,
            crate::daemon::ClientSendQueue::new(),
        ));
        *plugin2.plugin.lock() = Some("demo".into());
        plugin2.ext.store(true, Ordering::Relaxed);
        daemon.clients.lock().insert(plugin2.id, Arc::clone(&plugin2));
        daemon
            .ext_call(
                &plugin2,
                method::BLOCKS_DEFINE,
                json!({ "id": "saved_view", "title": "Saved View" }),
            )
            .unwrap();
        daemon
            .ext_call(
                &plugin2,
                method::BLOCKS_OPEN,
                json!({ "kind": "saved_view", "id": "blk-saved" }),
            )
            .unwrap();
        daemon
            .ext_call(
                &plugin2,
                method::BLOCKS_STATE_SAVE,
                json!({ "id": "blk-saved", "state": { "n": 42 } }),
            )
            .unwrap();
        // Disconnect plugin2 so blk-saved becomes saved-only (not live).
        let _ = daemon.ext.blocks.lock().client_gone(plugin2.id);
        daemon.clients.lock().remove(&plugin2.id);

        // Remote close of a saved-only block returns closed: false and preserves snapshot.
        let remote_close_saved = daemon
            .ext_call(
                &mobile_tailnet,
                method::BLOCKS_CLOSE,
                json!({ "id": "blk-saved" }),
            )
            .unwrap();
        assert_eq!(remote_close_saved["closed"], false);

        // Re-defining the block type restores blk-saved with its saved state intact.
        let plugin3 = Arc::new(Client::new_with_queue(
            23,
            crate::daemon::ClientSendQueue::new(),
        ));
        *plugin3.plugin.lock() = Some("demo".into());
        plugin3.ext.store(true, Ordering::Relaxed);
        daemon.clients.lock().insert(plugin3.id, Arc::clone(&plugin3));
        daemon
            .ext_call(
                &plugin3,
                method::BLOCKS_DEFINE,
                json!({ "id": "saved_view", "title": "Saved View" }),
            )
            .unwrap();
        let plugin3_msgs = plugin3.queue.close();
        let restored_init = plugin3_msgs
            .iter()
            .find_map(|m| match &m.msg {
                crate::daemon::ServerMessage::Event(Event::Ext { name, payload })
                    if name == notice::BLOCK_INVOKE_INIT =>
                {
                    let v: Value = serde_json::from_str(payload).unwrap();
                    (v["id"] == "blk-saved").then_some(v)
                }
                _ => None,
            })
            .expect("saved-only block must still restore after remote close");
        assert_eq!(restored_init["saved"], json!({ "n": 42 }));

        let _ = std::fs::remove_dir_all(&base);
    }
}
